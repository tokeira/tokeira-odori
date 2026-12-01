//! The API-backed tier through the runner: `AnthropicProvider` against a
//! local fake of the Messages API, with the bridge attached and the run-loop
//! workflow, the tool activity and the embedded engine all real. No key and
//! no spend; the fake answers from what each request carries.

use std::sync::{Arc, Mutex};

use anyhow::Result;
use odori_agents::{Agent, AgentRegistry, Providers, RunnerError, Tool};
use odori_embedded_harness::start_engine;
use odori_engine::{ConnectTarget, OdoriRuntime};
use odori_mcp_bridge::BridgeConfig;
use odori_providers::{AnthropicConfig, AnthropicProvider};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

/// A fake Messages API. A request whose last message carries a tool result
/// gets a text answer quoting it; any other request gets a call to the first
/// tool the request declares. Every request body is recorded.
#[derive(Debug, Clone, Default)]
struct FakeMessagesApi {
    requests: Arc<Mutex<Vec<Value>>>,
    /// Answer every request with a tool call, as a model that never settles.
    never_settles: bool,
}

impl FakeMessagesApi {
    async fn start(&self) -> Result<String> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}", listener.local_addr()?);
        let api = self.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(api.clone().serve(stream));
            }
        });
        Ok(url)
    }

    async fn serve(self, mut stream: TcpStream) {
        while let Some(body) = read_body(&mut stream).await {
            self.requests.lock().expect("lock").push(body.clone());
            let frames = answer(&body, self.never_settles);
            let mut sse = String::new();
            for frame in frames {
                let kind = frame["type"].as_str().unwrap_or_default().to_owned();
                sse.push_str(&format!("event: {kind}\ndata: {frame}\n\n"));
            }
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\
                 content-length: {}\r\n\r\n{sse}",
                sse.len()
            );
            if stream.write_all(response.as_bytes()).await.is_err() {
                return;
            }
        }
    }

    fn requests(&self) -> Vec<Value> {
        self.requests.lock().expect("lock").clone()
    }
}

/// The SSE frames answering one request.
fn answer(body: &Value, never_settles: bool) -> Vec<Value> {
    let last = body["messages"]
        .as_array()
        .and_then(|messages| messages.last())
        .cloned()
        .unwrap_or_default();
    let tool_result = last["content"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|block| block["type"] == "tool_result")
        .map(|block| block["content"].as_str().unwrap_or_default().to_owned())
        .filter(|_| !never_settles);
    let start = json!({"type": "message_start",
                       "message": {"usage": {"input_tokens": 20, "output_tokens": 1}}});
    let stop = json!({"type": "message_stop"});
    match tool_result {
        Some(result) => vec![
            start,
            json!({"type": "content_block_start", "index": 0,
                   "content_block": {"type": "text", "text": ""}}),
            json!({"type": "content_block_delta", "index": 0,
                   "delta": {"type": "text_delta", "text": format!("reported: {result}")}}),
            json!({"type": "content_block_stop", "index": 0}),
            json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"},
                   "usage": {"output_tokens": 4}}),
            stop,
        ],
        None => {
            let requests_so_far = body["messages"].as_array().map_or(0, Vec::len);
            vec![
                start,
                json!({"type": "content_block_start", "index": 0,
                       "content_block": {"type": "tool_use",
                                         "id": format!("toolu_{requests_so_far}"),
                                         "name": body["tools"][0]["name"], "input": {}}}),
                json!({"type": "content_block_delta", "index": 0,
                       "delta": {"type": "input_json_delta",
                                 "partial_json": "{\"target\":\"prod\"}"}}),
                json!({"type": "content_block_stop", "index": 0}),
                json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"},
                       "usage": {"output_tokens": 3}}),
                stop,
            ]
        }
    }
}

/// Read one HTTP request and return its JSON body; `None` once the client
/// closes the connection.
async fn read_body(stream: &mut TcpStream) -> Option<Value> {
    let mut raw = Vec::new();
    let mut buf = [0_u8; 4096];
    let header_end = loop {
        if let Some(position) = raw.windows(4).position(|window| window == b"\r\n\r\n") {
            break position + 4;
        }
        let read = stream.read(&mut buf).await.ok()?;
        if read == 0 {
            return None;
        }
        raw.extend_from_slice(&buf[..read]);
    };
    let head = String::from_utf8_lossy(&raw[..header_end]).to_lowercase();
    let length: usize = head
        .lines()
        .find_map(|line| line.strip_prefix("content-length:"))
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(0);
    let mut body = raw[header_end..].to_vec();
    while body.len() < length {
        let read = stream.read(&mut buf).await.ok()?;
        if read == 0 {
            return None;
        }
        body.extend_from_slice(&buf[..read]);
    }
    serde_json::from_slice(&body).ok()
}

/// An agent with one framework tool, as a registry.
fn ops_registry() -> AgentRegistry {
    let mut registry = AgentRegistry::new();
    registry.register(Agent::new("ops", "operate").with_tool(Tool::new(
        "deploy",
        "Deploy the target",
        json!({"type": "object", "properties": {"target": {"type": "string"}}}),
        |_context, args| async move {
            let target = args["target"].as_str().unwrap_or("nothing").to_owned();
            Ok(json!(format!("deployed {target}")))
        },
    )));
    registry
}

/// A runtime on its own engine, with the bridge attached and the Anthropic
/// provider pointed at `base_url`.
async fn start_api_runtime(
    task_queue: &str,
    config: AnthropicConfig,
) -> Result<(
    odori_engine::Engine,
    OdoriRuntime,
    [std::net::TcpListener; 2],
)> {
    let (engine, grpc_guard, nexus_guard) = start_engine().await?;
    let runtime = OdoriRuntime::builder(task_queue)
        .connect(ConnectTarget::service_override(engine.service_override()))
        .agents(ops_registry())
        .providers(Providers::new(Arc::new(AnthropicProvider::with_config(
            config,
        ))))
        .bridge(BridgeConfig::default())
        .start()
        .await?;
    Ok((engine, runtime, [grpc_guard, nexus_guard]))
}

/// Each test runs in its own process under nextest, and sets the key before
/// any runtime thread exists, which is what makes the env mutation sound.
#[allow(unsafe_code)]
fn with_test_key(test: impl std::future::Future<Output = Result<()>>) -> Result<()> {
    // SAFETY: no other thread exists yet (see above), so nothing can read
    // the environment concurrently.
    unsafe { std::env::set_var("ANTHROPIC_API_KEY", "odori-test-key") };
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(test)
}

/// With the bridge attached, the turn activity adds the bridge's tool names
/// to `allowed_native_tools`; the API provider accepts them and runs the tool
/// through the bridge.
#[test]
fn an_api_agent_with_tools_runs_through_the_runner() -> Result<()> {
    with_test_key(async {
        let api = FakeMessagesApi::default();
        let url = api.start().await?;
        let (engine, runtime, _guards) = start_api_runtime(
            "tq-api-runner",
            AnthropicConfig::default().with_base_url(url),
        )
        .await?;

        let text: String = runtime
            .runner()
            .run("ops", "deploy prod", "run-api-runner-1")
            .await?;
        assert_eq!(text, "reported: deployed prod");

        let requests = api.requests();
        assert_eq!(requests.len(), 2, "one tool call, then the answer");
        assert_eq!(requests[0]["tools"][0]["name"], "deploy");

        runtime.shutdown().await?;
        engine.shutdown().await?;
        Ok(())
    })
}

/// A model still calling tools at the provider's loop limit ends the run
/// with a non-retryable `LoopLimit`: the requests are paid for once, not once
/// per attempt, and the caller gets the reason and the spend.
#[test]
fn the_loop_limit_ends_the_run_once_with_its_reason_and_spend() -> Result<()> {
    with_test_key(async {
        let api = FakeMessagesApi {
            never_settles: true,
            ..FakeMessagesApi::default()
        };
        let url = api.start().await?;
        let mut config = AnthropicConfig::default().with_base_url(url);
        config.max_loop_iterations = 2;
        let (engine, runtime, _guards) = start_api_runtime("tq-api-loop-limit", config).await?;

        // The runner's default three attempts: the limit must not use them.
        let error = runtime
            .runner()
            .run::<String>("ops", "deploy prod", "run-api-loop-limit-1")
            .await
            .expect_err("the model never settles");
        let RunnerError::TurnFailed {
            turn,
            error_type,
            message,
            usage,
        } = &error
        else {
            panic!("the loop limit surfaces as TurnFailed: {error:?}");
        };
        assert_eq!(*turn, 0);
        assert_eq!(error_type, "odori::turn::loop_limit");
        assert!(message.contains("after 2 model requests"), "{message}");
        assert_eq!(api.requests().len(), 2, "one attempt, two requests");
        assert_eq!((usage.input_tokens, usage.output_tokens), (40, 6));

        runtime.shutdown().await?;
        engine.shutdown().await?;
        Ok(())
    })
}

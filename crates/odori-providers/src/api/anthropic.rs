//! The Anthropic Messages API provider (`api-anthropic`): the secondary
//! tier for operators without a subscription seat.
//!
//! One turn = the internal completion-and-tool loop run to quiescence
//! (see the `api` module docs for the tier's shape and v0 posture).
//! Streaming SSE events become heartbeats; `tool_use` stop reasons
//! dispatch through the bridge; typed outputs use the Messages API's
//! native `output_config.format` JSON-Schema mechanism; an effort level is
//! adaptive thinking at the matching `output_config.effort`. Requests are
//! marked for prompt caching unless [`AnthropicConfig::prompt_caching`] is
//! off. Conversations are continuity-within-process: sessions live in the
//! provider's memory, keyed by generated ids.

use async_trait::async_trait;
use odori_agents::provider::{
    Effort, Provider, SessionDirective, TurnError, TurnEvent, TurnEventSink, TurnOutcome,
    TurnRequest, TurnUsage,
};
use serde_json::{Value, json};

use super::{
    BridgeTools, MAX_HTTP_ATTEMPTS, SessionStore, api_key, backoff_delay, header_limit_status,
    is_transient, read_sse, retry_after_hint, wait_out,
};

/// Configuration for [`AnthropicProvider`].
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct AnthropicConfig {
    /// Model id (default: `claude-opus-5`, the current general default per
    /// the Claude API reference; `claude-fable-5` is available for the
    /// most demanding work at a higher price and different API behaviour).
    pub model: String,
    /// `max_tokens` per model request.
    pub max_tokens: u32,
    /// Provider-level default thinking budget (`thinking.budget_tokens`),
    /// applied to turns whose agent sets no [`Effort`]. For models that
    /// predate adaptive thinking and still take a budget; current models
    /// refuse one. An agent-level effort always wins.
    pub thinking_budget: Option<u32>,
    /// API origin, overridable for tests and gateways.
    pub base_url: String,
    /// Ceiling on model requests in one turn's completion-and-tool loop.
    /// A turn still calling tools at the ceiling fails with the
    /// non-retryable [`TurnError::LoopLimit`].
    pub max_loop_iterations: u32,
    /// Mark each request for prompt caching (default on): one breakpoint on
    /// the system prompt, which caches the tools and the instructions
    /// together, and the request-level automatic breakpoint, which follows
    /// the growing tool loop. Both use the API's default five-minute cache.
    pub prompt_caching: bool,
}

impl Default for AnthropicConfig {
    fn default() -> Self {
        Self {
            model: "claude-opus-5".to_owned(),
            max_tokens: 16_000,
            thinking_budget: None,
            base_url: "https://api.anthropic.com".to_owned(),
            max_loop_iterations: 16,
            prompt_caching: true,
        }
    }
}

impl AnthropicConfig {
    /// Select the model.
    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = model.into();
        self
    }

    /// Override the API origin (tests, gateways).
    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }

    /// Raise or lower the per-request `max_tokens` ceiling. A thinking
    /// budget set with [`Self::with_thinking_budget`] must fit strictly
    /// below it.
    pub fn with_max_tokens(mut self, max_tokens: u32) -> Self {
        self.max_tokens = max_tokens;
        self
    }

    /// Set a default thinking budget (`thinking.budget_tokens`) for turns
    /// whose agent sets no effort. Only for models that predate adaptive
    /// thinking, such as Claude Haiku 4.5: current models refuse a budget
    /// with a 400, and take an [`Effort`] instead. Agent-level effort always
    /// overrides it. Validated on use: at least 1024 (the API's minimum)
    /// and strictly below `max_tokens`.
    pub fn with_thinking_budget(mut self, budget: u32) -> Self {
        self.thinking_budget = Some(budget);
        self
    }

    /// Turn prompt caching on (the default) or off. Turn it off for a
    /// gateway or platform that rejects the request-level `cache_control`
    /// field, or to stop paying cache-write prices for prompts that are
    /// never sent twice.
    pub fn with_prompt_caching(mut self, prompt_caching: bool) -> Self {
        self.prompt_caching = prompt_caching;
        self
    }
}

/// What one turn asks of the Messages API's thinking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Thinking {
    /// Send no thinking setting: the model's own default.
    ModelDefault,
    /// `thinking: {type: "disabled"}`.
    Disabled,
    /// `thinking: {type: "adaptive"}` with `output_config.effort` at this
    /// level.
    Adaptive(&'static str),
    /// `thinking: {type: "enabled", budget_tokens}`, for models that predate
    /// adaptive thinking.
    Budget(u32),
}

/// Map the neutral effort ladder onto the Messages API: adaptive thinking
/// at the `output_config.effort` level of the same name. `None` asks for
/// thinking disabled, which some models refuse with a 400 (Claude Opus 5.5
/// always thinks). The API has no minimal level, so `Minimal` fails typed
/// before the first request rather than being raised to `low`.
fn anthropic_thinking(effort: Effort) -> Result<Thinking, TurnError> {
    match effort {
        Effort::None => Ok(Thinking::Disabled),
        Effort::Minimal => Err(TurnError::Config {
            message: "effort minimal has no Anthropic Messages API level (the API's levels are \
                      low, medium, high, xhigh and max); choose low, or set no effort for the \
                      model's default"
                .to_owned(),
        }),
        Effort::Low | Effort::Medium | Effort::High | Effort::XHigh | Effort::Max => {
            Ok(Thinking::Adaptive(effort.as_str()))
        }
    }
}

/// Validate the raw provider-default thinking budget on use: the API's
/// 1024 floor and the strictly-below-`max_tokens` ceiling.
fn validated_thinking_budget(budget: u32, max_tokens: u32) -> Result<u32, TurnError> {
    if budget < 1024 {
        return Err(TurnError::Config {
            message: format!(
                "AnthropicConfig::thinking_budget is {budget}, below the Messages API's \
                 1024-token minimum"
            ),
        });
    }
    if budget >= max_tokens {
        return Err(TurnError::Config {
            message: format!(
                "AnthropicConfig::thinking_budget ({budget}) must stay strictly below \
                 max_tokens ({max_tokens}); raise AnthropicConfig::with_max_tokens or \
                 lower the budget"
            ),
        });
    }
    Ok(budget)
}

/// The provider.
#[derive(Debug, Default)]
pub struct AnthropicProvider {
    config: AnthropicConfig,
    sessions: SessionStore,
    http: reqwest::Client,
}

impl AnthropicProvider {
    /// A provider with default configuration.
    pub fn new() -> Self {
        Self::default()
    }

    /// A provider with explicit configuration.
    pub fn with_config(config: AnthropicConfig) -> Self {
        Self {
            config,
            ..Self::default()
        }
    }
}

/// What one streamed Messages exchange produced.
#[derive(Debug, Default)]
struct Exchange {
    content: Vec<Value>,
    stop_reason: Option<String>,
    input_tokens: u64,
    output_tokens: u64,
    cached_input_tokens: u64,
    cache_creation_input_tokens: u64,
}

#[async_trait]
impl Provider for AnthropicProvider {
    fn name(&self) -> &str {
        "anthropic-api"
    }

    async fn execute_turn(
        &self,
        request: TurnRequest,
        events: TurnEventSink,
    ) -> Result<TurnOutcome, TurnError> {
        let key = api_key("ANTHROPIC_API_KEY", "Anthropic Messages API")?;
        let bridge = BridgeTools::resolve(&request.tooling)?;
        let tools = match &bridge {
            Some(bridge) => bridge.list().await?,
            None => Vec::new(),
        };
        let caching = self.config.prompt_caching;
        let instructions = &request.directives.instructions;
        let mut tool_defs: Vec<Value> = tools
            .iter()
            .map(|tool| {
                json!({
                    "name": tool.name,
                    "description": tool.description,
                    "input_schema": tool.schema,
                })
            })
            .collect();
        // The fixed prefix (tools, then system) gets its own breakpoint, so
        // every request of the loop, and the next turn, can read it. It sits
        // on the system prompt, or on the last tool when there is none.
        let system = (!instructions.is_empty()).then(|| {
            if caching {
                json!([{"type": "text", "text": instructions,
                        "cache_control": {"type": "ephemeral"}}])
            } else {
                json!(instructions)
            }
        });
        if caching
            && system.is_none()
            && let Some(last) = tool_defs.last_mut()
        {
            last["cache_control"] = json!({"type": "ephemeral"});
        }

        // Session semantics (v0: in-process continuity; module docs).
        let (session_id, mut messages) = match &request.session {
            SessionDirective::Start => (format!("anthropic-{}", uuid::Uuid::new_v4()), Vec::new()),
            SessionDirective::Resume { session_id } => {
                (session_id.clone(), self.sessions.resume(session_id)?)
            }
            SessionDirective::ResumeForked { session_id } => (
                format!("anthropic-{}", uuid::Uuid::new_v4()),
                self.sessions.resume(session_id)?,
            ),
        };
        messages.push(json!({"role": "user", "content": request.input}));

        // Effort validates before the first request leaves the process.
        // Precedence mirrors model selection: the provider-level default
        // applies only when the agent sets no effort of its own.
        let thinking = match request.directives.effort {
            Some(effort) => anthropic_thinking(effort)?,
            None => match self.config.thinking_budget {
                Some(budget) => {
                    Thinking::Budget(validated_thinking_budget(budget, self.config.max_tokens)?)
                }
                None => Thinking::ModelDefault,
            },
        };

        let mut total_input = 0_u64;
        let mut total_output = 0_u64;
        let mut total_cached_input = 0_u64;
        let mut total_cache_creation = 0_u64;
        let started = std::time::Instant::now();
        let final_text = 'turn: {
            for _iteration in 0..self.config.max_loop_iterations {
                let mut body = json!({
                    "model": request.directives.model.as_deref().unwrap_or(&self.config.model),
                    "max_tokens": self.config.max_tokens,
                    "stream": true,
                    "messages": messages,
                });
                if let Some(system) = &system {
                    body["system"] = system.clone();
                }
                if !tool_defs.is_empty() {
                    body["tools"] = json!(tool_defs);
                }
                // The request-level breakpoint lands on the last cacheable
                // block and moves forward as the loop appends tool results.
                if caching {
                    body["cache_control"] = json!({"type": "ephemeral"});
                }
                let mut output_config = serde_json::Map::new();
                if let Some(schema) = &request.directives.output_schema {
                    output_config.insert(
                        "format".to_owned(),
                        json!({"type": "json_schema", "schema": schema}),
                    );
                }
                match thinking {
                    Thinking::ModelDefault => {}
                    Thinking::Disabled => body["thinking"] = json!({"type": "disabled"}),
                    Thinking::Adaptive(effort) => {
                        body["thinking"] = json!({"type": "adaptive"});
                        output_config.insert("effort".to_owned(), json!(effort));
                    }
                    Thinking::Budget(budget) => {
                        body["thinking"] = json!({"type": "enabled", "budget_tokens": budget});
                    }
                }
                if !output_config.is_empty() {
                    body["output_config"] = Value::Object(output_config);
                }

                let exchange = self.stream_once(&key, &body, &events).await?;
                total_input += exchange.input_tokens;
                total_output += exchange.output_tokens;
                total_cached_input += exchange.cached_input_tokens;
                total_cache_creation += exchange.cache_creation_input_tokens;
                let mut usage = TurnUsage::default();
                usage.input_tokens = Some(total_input);
                usage.output_tokens = Some(total_output);
                usage.cached_input_tokens = Some(total_cached_input);
                usage.cache_creation_input_tokens = Some(total_cache_creation);
                usage.duration = Some(started.elapsed());
                events.report_usage(usage);
                messages.push(json!({"role": "assistant", "content": exchange.content}));

                let tool_calls: Vec<(String, String, Value)> = exchange
                    .content
                    .iter()
                    .filter(|block| block["type"] == "tool_use")
                    .map(|block| {
                        (
                            block["id"].as_str().unwrap_or_default().to_owned(),
                            block["name"].as_str().unwrap_or_default().to_owned(),
                            block["input"].clone(),
                        )
                    })
                    .collect();

                if exchange.stop_reason.as_deref() == Some("tool_use") && !tool_calls.is_empty() {
                    let Some(bridge) = &bridge else {
                        break 'turn Err(TurnError::Tooling {
                            message: "the model requested a tool but no bridge is attached"
                                .to_owned(),
                        });
                    };
                    let mut results = Vec::new();
                    for (call_id, name, input) in tool_calls {
                        events.emit(TurnEvent::ToolUse { name: name.clone() });
                        let result = bridge.call(&name, &call_id, &input).await?;
                        results.push(json!({
                            "type": "tool_result",
                            "tool_use_id": call_id,
                            "content": result.text,
                            "is_error": result.is_error,
                        }));
                    }
                    messages.push(json!({"role": "user", "content": results}));
                    continue;
                }

                // Quiescence: concatenate the final message's text blocks.
                let text = exchange
                    .content
                    .iter()
                    .filter(|block| block["type"] == "text")
                    .filter_map(|block| block["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("");
                break 'turn Ok(text);
            }
            Err(TurnError::LoopLimit {
                iterations: self.config.max_loop_iterations,
            })
        }?;

        self.sessions.save(&session_id, messages);
        let mut outcome = TurnOutcome::new(session_id, final_text);
        outcome.usage.input_tokens = Some(total_input);
        outcome.usage.output_tokens = Some(total_output);
        outcome.usage.cached_input_tokens = Some(total_cached_input);
        outcome.usage.cache_creation_input_tokens = Some(total_cache_creation);
        outcome.usage.duration = Some(started.elapsed());
        Ok(outcome)
    }
}

impl AnthropicProvider {
    /// One streamed Messages request, with transient-class retries that
    /// honor `retry-after`.
    async fn stream_once(
        &self,
        key: &str,
        body: &Value,
        events: &TurnEventSink,
    ) -> Result<Exchange, TurnError> {
        let mut attempt = 0;
        let response = loop {
            events.emit(TurnEvent::Liveness);
            let sent = self
                .http
                .post(format!("{}/v1/messages", self.config.base_url))
                .header("x-api-key", key)
                .header("anthropic-version", "2023-06-01")
                .json(body)
                .send()
                .await;
            match sent {
                Ok(response) if response.status().is_success() => break response,
                Ok(response) => {
                    let status = response.status();
                    let hint = retry_after_hint(response.headers());
                    let detail = response.text().await.unwrap_or_default();
                    if is_transient(status) && attempt + 1 < MAX_HTTP_ATTEMPTS {
                        wait_out(events, backoff_delay(attempt, hint)).await;
                        attempt += 1;
                        continue;
                    }
                    return Err(classify_status(status, &detail));
                }
                Err(error) => {
                    if attempt + 1 < MAX_HTTP_ATTEMPTS {
                        wait_out(events, backoff_delay(attempt, None)).await;
                        attempt += 1;
                        continue;
                    }
                    return Err(TurnError::Api {
                        message: format!("request failed after retries: {error}"),
                    });
                }
            }
        };

        let limit = header_limit_status(
            response.headers(),
            "anthropic-ratelimit-requests-remaining",
            "anthropic-ratelimit-tokens-remaining",
        );
        if !limit.is_empty() {
            events.emit(TurnEvent::LimitObserved { limit });
        }

        let mut exchange = Exchange::default();
        // Streaming assembly: text deltas append to text blocks; tool_use
        // blocks accumulate partial JSON until their stop.
        let mut partial_json: Vec<(usize, String)> = Vec::new();
        read_sse(response, |frame| {
            let Ok(data) = serde_json::from_str::<Value>(&frame.data) else {
                return;
            };
            match data["type"].as_str().unwrap_or("") {
                "message_start" => {
                    let usage_field = |name: &str| {
                        data.pointer(&format!("/message/usage/{name}"))
                            .and_then(Value::as_u64)
                            .unwrap_or(0)
                    };
                    exchange.input_tokens += usage_field("input_tokens");
                    exchange.cached_input_tokens += usage_field("cache_read_input_tokens");
                    exchange.cache_creation_input_tokens +=
                        usage_field("cache_creation_input_tokens");
                }
                "content_block_start" => {
                    let index = data["index"].as_u64().unwrap_or(0) as usize;
                    let block = data["content_block"].clone();
                    while exchange.content.len() <= index {
                        exchange.content.push(json!(null));
                    }
                    if block["type"] == "tool_use" {
                        partial_json.push((index, String::new()));
                    }
                    exchange.content[index] = block;
                }
                "content_block_delta" => {
                    let index = data["index"].as_u64().unwrap_or(0) as usize;
                    match data.pointer("/delta/type").and_then(Value::as_str) {
                        Some("text_delta") => {
                            if let Some(text) = data.pointer("/delta/text").and_then(Value::as_str)
                                && let Some(block) = exchange.content.get_mut(index)
                                && let Some(existing) = block["text"].as_str()
                            {
                                block["text"] = json!(format!("{existing}{text}"));
                            }
                        }
                        Some("input_json_delta") => {
                            if let Some(fragment) =
                                data.pointer("/delta/partial_json").and_then(Value::as_str)
                                && let Some((_, accumulated)) = partial_json
                                    .iter_mut()
                                    .find(|(block_index, _)| *block_index == index)
                            {
                                accumulated.push_str(fragment);
                            }
                        }
                        // Extended-thinking blocks must survive assembly
                        // verbatim: the tool loop echoes assistant content
                        // back, and the API rejects a thinking block whose
                        // text or signature was dropped.
                        Some("thinking_delta") => {
                            if let Some(fragment) =
                                data.pointer("/delta/thinking").and_then(Value::as_str)
                                && let Some(block) = exchange.content.get_mut(index)
                            {
                                let existing = block["thinking"].as_str().unwrap_or_default();
                                block["thinking"] = json!(format!("{existing}{fragment}"));
                            }
                        }
                        Some("signature_delta") => {
                            if let Some(fragment) =
                                data.pointer("/delta/signature").and_then(Value::as_str)
                                && let Some(block) = exchange.content.get_mut(index)
                            {
                                let existing = block["signature"].as_str().unwrap_or_default();
                                block["signature"] = json!(format!("{existing}{fragment}"));
                            }
                        }
                        _ => {}
                    }
                }
                "content_block_stop" => {
                    let index = data["index"].as_u64().unwrap_or(0) as usize;
                    if let Some(position) = partial_json
                        .iter()
                        .position(|(block_index, _)| *block_index == index)
                    {
                        let (_, accumulated) = partial_json.remove(position);
                        if let Some(block) = exchange.content.get_mut(index) {
                            block["input"] =
                                serde_json::from_str(&accumulated).unwrap_or_else(|_| json!({}));
                        }
                    }
                }
                "message_delta" => {
                    if let Some(reason) = data.pointer("/delta/stop_reason").and_then(Value::as_str)
                    {
                        exchange.stop_reason = Some(reason.to_owned());
                    }
                    exchange.output_tokens += data
                        .pointer("/usage/output_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                }
                _ => {}
            }
            events.emit(TurnEvent::Liveness);
        })
        .await?;
        exchange.content.retain(|block| !block.is_null());
        Ok(exchange)
    }
}

/// Map a terminal HTTP status onto the taxonomy.
fn classify_status(status: reqwest::StatusCode, detail: &str) -> TurnError {
    let head: String = detail.chars().take(300).collect();
    match status.as_u16() {
        401 | 403 => TurnError::Config {
            message: format!(
                "the Anthropic API rejected the credentials ({status}): check that \
                 ANTHROPIC_API_KEY is set to a valid key for this workspace. {head}"
            ),
        },
        400 | 404 | 422 => TurnError::Config {
            message: format!("the Anthropic API rejected the request ({status}): {head}"),
        },
        _ => TurnError::Api {
            message: format!("Anthropic API failure ({status}) after retries: {head}"),
        },
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn effort_maps_to_adaptive_levels_and_minimal_fails_typed() {
        assert_eq!(
            anthropic_thinking(Effort::None).expect("explicit none maps"),
            Thinking::Disabled
        );
        for (level, api_level) in [
            (Effort::Low, "low"),
            (Effort::Medium, "medium"),
            (Effort::High, "high"),
            (Effort::XHigh, "xhigh"),
            (Effort::Max, "max"),
        ] {
            assert_eq!(
                anthropic_thinking(level).expect("a level the API has"),
                Thinking::Adaptive(api_level)
            );
        }
        match anthropic_thinking(Effort::Minimal) {
            Err(TurnError::Config { message }) => {
                assert!(
                    message.contains("minimal") && message.contains("low"),
                    "{message}"
                );
            }
            other => panic!("expected a typed configuration error, got {other:?}"),
        }
    }

    #[test]
    fn raw_thinking_budgets_validate_floor_and_ceiling() {
        assert_eq!(
            validated_thinking_budget(50_000, 64_000).expect("in range"),
            50_000
        );
        match validated_thinking_budget(512, 16_000) {
            Err(TurnError::Config { message }) => assert!(message.contains("1024")),
            other => panic!("expected a floor error, got {other:?}"),
        }
        match validated_thinking_budget(16_000, 16_000) {
            Err(TurnError::Config { message }) => assert!(message.contains("with_max_tokens")),
            other => panic!("expected a ceiling error, got {other:?}"),
        }
    }

    #[test]
    fn backoff_honors_retry_after_and_caps() {
        assert_eq!(
            backoff_delay(0, Some(Duration::from_secs(7))),
            Duration::from_secs(7)
        );
        assert_eq!(
            backoff_delay(0, Some(Duration::from_secs(600))),
            Duration::from_secs(30),
            "hints are capped"
        );
        assert!(backoff_delay(3, None) >= Duration::from_secs(1));
    }
}

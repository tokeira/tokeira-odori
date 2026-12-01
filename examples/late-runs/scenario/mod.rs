//! The late-runs scenario: an agent reads what late workflow runs committed
//! and writes a typed brief in which every figure comes from a tool answer.
//!
//! One embedded engine and one Odori runtime run the cases one at a time.
//! Each case is a set of facts held in memory: runs, the transitions they
//! committed, worker polls, deploys, and how long each workflow type is
//! expected to take. The agent reaches the facts only through tools; each
//! call runs as a durable activity and records its answer as evidence under
//! an id derived from the tool and its arguments.
//!
//! A brief is checked twice before it is read:
//! - Layer A, an output guardrail, checks its structure. Above all, the
//!   model may not type a figure: every number, time, version or id is a
//!   placeholder `{evidence_id.value_name}`.
//! - Layer B checks every placeholder against the evidence this run's tools
//!   recorded and that each step's evidence speaks about its workflow type,
//!   then replaces each placeholder with the value it names.
//!
//! Investigations are strictly sequential. That is what lets the bench tie
//! a run's evidence and recorded turns to it: the runner returns only the
//! typed output, while tools and the provider see the workflow run id, so
//! the bench drains the desk and the recorder after each run and nothing
//! else can have written to them.

pub mod agents;
pub mod cases;
pub mod facts;
pub mod grounding;
pub mod model;
pub mod provider;
pub mod tools;

use std::{
    net::TcpListener,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context as _, Result, ensure};
use odori::{
    ConnectTarget, EmbeddedEngineConfig, EmbeddedStorageConfig, Engine, Json, OdoriRuntime,
    Providers, RunConfig, RunnerError, TokeiraConfig,
    agents::{
        RunUsage,
        provider::{Provider, TurnUsage},
    },
    mcp_bridge::BridgeConfig,
};
use serde::Serialize;

use self::{
    cases::{CASE_IDS, Case, Score, score},
    facts::MemoryStore,
    grounding::{GroundedBrief, ground},
    model::Brief,
    provider::{Recorder, ScriptedProvider, TurnCapture},
    tools::{Desk, ToolLimits},
};

/// Who writes the briefs.
#[derive(Debug, Clone)]
pub enum Driver {
    /// The fixed investigation routine: no model, no key, no spend.
    Scripted,
    /// A real provider, already configured with its model and limits.
    Live(Arc<dyn Provider>),
}

impl Driver {
    /// A live model reads, thinks and calls tools for tens of seconds; the
    /// scripted routine needs only the engine's round trips.
    fn turn_timeout(&self) -> Duration {
        match self {
            Driver::Scripted => Duration::from_secs(120),
            Driver::Live(_) => Duration::from_secs(600),
        }
    }
}

/// How one investigation ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The brief passed both layers and reads with every value substituted.
    Grounded,
    /// The brief passed Layer A but cites something the run never read, or
    /// evidence that says nothing about the step's workflow type.
    LayerBFailed,
    /// The structure guardrail (Layer A) refused the brief.
    GuardrailBlocked,
    /// The final text did not parse as a brief.
    Unparsable,
    /// The model was still calling tools when the provider's limit on model
    /// requests ran out.
    LoopCeiling,
    /// The turn failed for another reason.
    TurnFailed,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::Grounded => "grounded",
            Outcome::LayerBFailed => "layer_b_failed",
            Outcome::GuardrailBlocked => "guardrail_blocked",
            Outcome::Unparsable => "unparsable",
            Outcome::LoopCeiling => "loop_ceiling",
            Outcome::TurnFailed => "turn_failed",
        }
    }

    fn meaning(self) -> &'static str {
        match self {
            Outcome::Grounded => "every figure came from a tool answer",
            Outcome::LayerBFailed => "the brief cites evidence this run did not read",
            Outcome::GuardrailBlocked => "the guardrail refused the brief",
            Outcome::Unparsable => "the final text was not a brief",
            Outcome::LoopCeiling => "the model was still calling tools at the request limit",
            Outcome::TurnFailed => "the turn failed",
        }
    }
}

/// Token counts for one investigation, summed over its turns.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Tokens {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
}

/// What one investigation produced.
#[derive(Debug, Clone)]
pub struct Investigation {
    pub case: u8,
    pub outcome: Outcome,
    /// The guardrail's reason, the parse error, the turn error, or Layer B's
    /// problems.
    pub detail: Option<String>,
    pub brief: Option<Brief>,
    pub grounded: Option<GroundedBrief>,
    /// Scored from the brief's typed fields whenever a brief parsed.
    pub score: Option<Score>,
    pub calls_answered: u32,
    pub calls_refused: u32,
    /// `None` when the provider reported no usage.
    pub tokens: Option<Tokens>,
}

impl Investigation {
    /// Grounded, and right about its case.
    pub fn passed(&self) -> bool {
        self.outcome == Outcome::Grounded && self.score.is_some_and(|score| score.correct)
    }
}

/// Every investigation one run made, in case order.
#[derive(Debug)]
pub struct LateRunsReport {
    pub investigations: Vec<Investigation>,
}

fn tokens(captures: &[TurnCapture]) -> Option<Tokens> {
    let mut total = Tokens::default();
    for capture in captures {
        let usage: &TurnUsage = capture.usage.as_ref()?;
        total.input += usage.input_tokens?;
        total.output += usage.output_tokens?;
        total.cache_read += usage.cached_input_tokens.unwrap_or_default();
        total.cache_write += usage.cache_creation_input_tokens.unwrap_or_default();
    }
    Some(total)
}

impl From<&RunUsage> for Tokens {
    fn from(usage: &RunUsage) -> Self {
        Self {
            input: usage.input_tokens,
            output: usage.output_tokens,
            cache_read: usage.cached_input_tokens,
            cache_write: usage.cache_creation_input_tokens,
        }
    }
}

/// The error class of a turn whose model was still calling tools at the
/// provider's loop limit (`TurnError::LoopLimit`).
const LOOP_LIMIT: &str = "odori::turn::loop_limit";

/// Layer B for one case: the cited records checked against the case's own
/// facts, which say which task queues each workflow type's runs used.
fn layer_b(
    case: &Case,
    brief: &Brief,
    records: &std::collections::BTreeMap<String, tools::EvidenceRecord>,
) -> Result<GroundedBrief, Vec<String>> {
    ground(brief, records, &cases::facts(case.id).queues_by_type())
}

struct Bench {
    desk: Arc<Desk>,
    captures: Arc<Mutex<Vec<TurnCapture>>>,
    config: RunConfig,
    runtime: OdoriRuntime,
    engine: Engine,
    // Held so no other process takes the engine's ports while it runs.
    _ports: (TcpListener, TcpListener),
}

async fn start_engine(
    storage: EmbeddedStorageConfig,
) -> Result<(Engine, (TcpListener, TcpListener))> {
    let grpc = TcpListener::bind("127.0.0.1:0")?;
    let nexus = TcpListener::bind("127.0.0.1:0")?;
    let mut config = TokeiraConfig::default();
    config.infrastructure.network.grpc_addr = grpc.local_addr()?.to_string();
    config.policy.nexus_completion.http_addr = nexus.local_addr()?.to_string();
    let engine = Engine::start_with_embedded_config(EmbeddedEngineConfig {
        server: config,
        storage,
        ..EmbeddedEngineConfig::default()
    })
    .await?;
    Ok((engine, (grpc, nexus)))
}

impl Bench {
    async fn start(driver: Driver, storage: EmbeddedStorageConfig) -> Result<Self> {
        let desk = Arc::new(Desk::new(ToolLimits::default()));
        let captures = Arc::new(Mutex::new(Vec::new()));
        let turn_timeout = driver.turn_timeout();
        let inner: Arc<dyn Provider> = match driver {
            Driver::Scripted => Arc::new(ScriptedProvider),
            Driver::Live(provider) => provider,
        };
        let recorder = Arc::new(Recorder {
            inner,
            captures: captures.clone(),
        });
        let (engine, ports) = start_engine(storage)
            .await
            .context("starting the embedded engine")?;
        let runtime = OdoriRuntime::builder("example-late-runs")
            .connect(ConnectTarget::service_override(engine.service_override()))
            .agents(agents::registry(desk.clone(), Recorder::NAME))
            .providers(Providers::new(recorder))
            .bridge(BridgeConfig::default())
            .start()
            .await
            .context("starting the Odori runtime")?;
        Ok(Self {
            desk,
            captures,
            config: agents::run_config(turn_timeout),
            runtime,
            engine,
            _ports: ports,
        })
    }

    /// Investigate one case. A runner client error is a bench failure and
    /// returns `Err`; everything the agent did returns an [`Investigation`].
    async fn investigate(&self, case: &Case, workflow_id: &str) -> Result<Investigation> {
        self.desk
            .set_store(Arc::new(MemoryStore::new(&cases::facts(case.id))));
        self.desk.drain();
        self.captures.lock().expect("capture lock").clear();
        let result = self
            .runtime
            .runner()
            .run_with_config::<Json<Brief>>(
                agents::AGENT,
                agents::PROMPT,
                workflow_id,
                self.config.clone(),
            )
            .await;
        let captures: Vec<TurnCapture> = self
            .captures
            .lock()
            .expect("capture lock")
            .drain(..)
            .collect();
        let mut gathered = self.desk.drain();
        let gathered = match captures.first() {
            Some(capture) => gathered.remove(&capture.run_id).unwrap_or_default(),
            None if gathered.len() == 1 => gathered.into_values().next().unwrap_or_default(),
            None => tools::Gathered::default(),
        };
        let last_text = captures
            .iter()
            .rev()
            .find_map(|capture| capture.text.as_deref());
        let mut spent = tokens(&captures);
        let (outcome, detail, brief, grounded) = match result {
            Ok(Json(brief)) => match layer_b(case, &brief, &gathered.records) {
                Ok(grounded) => (Outcome::Grounded, None, Some(brief), Some(grounded)),
                Err(problems) => (
                    Outcome::LayerBFailed,
                    Some(problems.join("; ")),
                    Some(brief),
                    None,
                ),
            },
            // The runner reports the guardrail's reason only; the brief it
            // refused is the last text the recorder saw.
            Err(RunnerError::GuardrailBlocked { reason, .. }) => (
                Outcome::GuardrailBlocked,
                Some(reason),
                last_text.and_then(|text| serde_json::from_str::<Brief>(text).ok()),
                None,
            ),
            Err(RunnerError::Output(error)) => {
                (Outcome::Unparsable, Some(error.to_string()), None, None)
            }
            // A failed turn returns no outcome for the recorder to read; the
            // runner reports its reason and what it spent.
            Err(RunnerError::TurnFailed {
                error_type,
                message,
                usage,
                ..
            }) => {
                spent = Some(Tokens::from(&usage));
                let outcome = if error_type == LOOP_LIMIT {
                    Outcome::LoopCeiling
                } else {
                    Outcome::TurnFailed
                };
                (outcome, Some(message), None, None)
            }
            Err(error @ RunnerError::BudgetExceeded { .. }) => {
                (Outcome::TurnFailed, Some(error.to_string()), None, None)
            }
            Err(error) => return Err(error).context("the runner could not run the investigation"),
        };
        let score = brief
            .as_ref()
            .map(|brief| score(case, brief, &gathered.records));
        Ok(Investigation {
            case: case.id,
            outcome,
            detail,
            brief,
            grounded,
            score,
            calls_answered: gathered.answered,
            calls_refused: gathered.refused,
            tokens: spent,
        })
    }

    async fn shutdown(self) -> Result<()> {
        self.runtime.shutdown().await?;
        self.engine.shutdown().await?;
        Ok(())
    }
}

/// Run the three cases with the scripted investigator over an in-memory
/// engine.
pub async fn run_late_runs(print: bool) -> Result<LateRunsReport> {
    run_late_runs_with(
        print,
        Driver::Scripted,
        EmbeddedStorageConfig::InMemory,
        &CASE_IDS,
    )
    .await
}

/// Run `case_ids` in order with `driver` over the given engine storage. The
/// engine and runtime are shut down whether or not every case ran.
pub async fn run_late_runs_with(
    print: bool,
    driver: Driver,
    storage: EmbeddedStorageConfig,
    case_ids: &[u8],
) -> Result<LateRunsReport> {
    let cases = case_ids
        .iter()
        .map(|&id| cases::case(id).with_context(|| format!("there is no case {id}")))
        .collect::<Result<Vec<_>>>()?;
    // Persistent storage keeps finished runs, so each invocation gets its
    // own workflow ids, and the position keeps a repeated case apart.
    let started = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("the clock is before 1970")?
        .as_secs();
    let bench = Bench::start(driver, storage).await?;
    let mut investigations = Vec::new();
    let mut failure = None;
    for (index, case) in cases.iter().enumerate() {
        let workflow_id = format!("late-runs-{started}-{}-case-{}", index + 1, case.id);
        match bench.investigate(case, &workflow_id).await {
            Ok(investigation) => {
                if print {
                    narrate(case, &investigation);
                }
                investigations.push(investigation);
            }
            Err(error) => {
                failure = Some(error);
                break;
            }
        }
    }
    bench.shutdown().await?;
    match failure {
        Some(error) => Err(error),
        None => Ok(LateRunsReport { investigations }),
    }
}

/// The scripted run's contract: every case it investigated is grounded and
/// right about its case, with no tool call refused.
pub fn verify_late_runs(report: &LateRunsReport) -> Result<()> {
    ensure!(
        !report.investigations.is_empty(),
        "no case was investigated"
    );
    for investigation in &report.investigations {
        ensure!(
            investigation.passed(),
            "case {}: {} ({}), score {:?}",
            investigation.case,
            investigation.outcome.as_str(),
            investigation.detail.as_deref().unwrap_or("no detail"),
            investigation.score
        );
        ensure!(
            investigation.calls_refused == 0,
            "case {}: {} tool calls refused",
            investigation.case,
            investigation.calls_refused
        );
    }
    Ok(())
}

/// A serde-named enum's wire name, which is also the word a brief uses.
fn wire_name(value: impl Serialize) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default()
}

fn narrate(case: &Case, investigation: &Investigation) {
    println!();
    println!("CASE {}: {}", case.id, case.title);
    println!(
        "  {}: {} ({} tool calls answered, {} refused)",
        investigation.outcome.as_str().to_uppercase(),
        investigation.outcome.meaning(),
        investigation.calls_answered,
        investigation.calls_refused
    );
    if let Some(grounded) = &investigation.grounded {
        println!("  {}", grounded.headline);
        for (index, step) in grounded.steps.iter().enumerate() {
            println!(
                "  {}. [{} | {} | {}] {}",
                index + 1,
                step.workflow_type,
                step.whose_time.owner(),
                wire_name(step.basis),
                step.text
            );
        }
        if let Some(next_step) = &grounded.next_step {
            println!("  next: {next_step}");
        }
    }
    if let Some(brief) = &investigation.brief
        && !brief.not_checked.is_empty()
    {
        let names: Vec<String> = brief
            .not_checked
            .iter()
            .map(|&check| wire_name(check))
            .collect();
        println!("  not checked: {}", names.join(", "));
    }
    if let Some(detail) = &investigation.detail {
        println!("  why: {detail}");
    }
    if let Some(score) = &investigation.score {
        println!(
            "  {}",
            if score.correct {
                "right about the case"
            } else {
                "wrong about the case"
            }
        );
    }
    if let Some(tokens) = &investigation.tokens {
        println!(
            "  tokens: {} in, {} out, {} read from cache, {} written to cache",
            tokens.input, tokens.output, tokens.cache_read, tokens.cache_write
        );
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::VecDeque,
        sync::{
            Arc, Mutex,
            atomic::{AtomicU32, Ordering},
        },
    };

    use async_trait::async_trait;
    use odori::{
        EmbeddedStorageConfig,
        agents::provider::{
            Provider, TurnError, TurnEventSink, TurnOutcome, TurnRequest, TurnUsage,
        },
    };
    use serde_json::json;

    use super::{Driver, Outcome, run_late_runs_with};

    /// Returns one canned final text per turn and calls no tools.
    #[derive(Debug)]
    struct Canned(Mutex<VecDeque<String>>);

    #[async_trait]
    impl Provider for Canned {
        fn name(&self) -> &str {
            "canned"
        }

        async fn execute_turn(
            &self,
            _request: TurnRequest,
            _events: TurnEventSink,
        ) -> Result<TurnOutcome, TurnError> {
            let text = self
                .0
                .lock()
                .expect("canned lock")
                .pop_front()
                .expect("a canned text per turn");
            let mut outcome = TurnOutcome::new("canned", text);
            let mut usage = TurnUsage::default();
            usage.input_tokens = Some(10);
            usage.output_tokens = Some(5);
            outcome.usage = usage;
            Ok(outcome)
        }
    }

    fn brief(sentence: &str, evidence: &str) -> String {
        json!({
            "verdict": "late",
            "headline": "OrderFulfilment runs are late.",
            "steps": [{
                "workflow_type": "OrderFulfilment",
                "whose_time": "a_retry_to_start",
                "sentence": sentence,
                "evidence": [evidence],
                "basis": "measured",
                "visual": "none",
            }],
            "not_checked": [],
            "next_step": null,
        })
        .to_string()
    }

    /// Each way a brief can fail lands in its own outcome, and the recorder
    /// keeps what the runner alone would lose.
    #[tokio::test(flavor = "multi_thread")]
    async fn each_failure_lands_in_its_own_outcome() {
        let texts = [
            brief("Retries rose to 42 an hour.", "e0a1b2c"),
            brief("Retries rose to {e0a1b2c.r1_after} an hour.", "e0a1b2c"),
            "not a brief".to_owned(),
        ];
        let canned = Arc::new(Canned(Mutex::new(texts.into_iter().collect())));
        let report = run_late_runs_with(
            false,
            Driver::Live(canned),
            EmbeddedStorageConfig::InMemory,
            &[1, 1, 1],
        )
        .await
        .expect("the run completes");
        let [blocked, ungrounded, unparsable] = report.investigations.as_slice() else {
            panic!("three investigations, not {}", report.investigations.len());
        };

        assert_eq!(blocked.outcome, Outcome::GuardrailBlocked);
        assert!(
            blocked
                .detail
                .as_deref()
                .is_some_and(|reason| reason.contains("rule 1")),
            "{:?}",
            blocked.detail
        );
        assert!(
            blocked.brief.is_some(),
            "the recorder keeps the blocked brief"
        );
        assert!(blocked.tokens.is_some(), "and what it cost");

        assert_eq!(ungrounded.outcome, Outcome::LayerBFailed);
        assert!(
            ungrounded
                .detail
                .as_deref()
                .is_some_and(|problems| problems.contains("unknown evidence e0a1b2c")),
            "{:?}",
            ungrounded.detail
        );

        assert_eq!(unparsable.outcome, Outcome::Unparsable);
        assert!(unparsable.brief.is_none());
        assert!(!blocked.passed() && !ungrounded.passed() && !unparsable.passed());
    }

    /// Reports some spend, then fails as a model still calling tools at the
    /// loop limit would. Counts its calls.
    #[derive(Debug, Default)]
    struct Runaway(AtomicU32);

    #[async_trait]
    impl Provider for Runaway {
        fn name(&self) -> &str {
            "runaway"
        }

        async fn execute_turn(
            &self,
            _request: TurnRequest,
            events: TurnEventSink,
        ) -> Result<TurnOutcome, TurnError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            let mut usage = TurnUsage::default();
            usage.input_tokens = Some(300);
            usage.output_tokens = Some(40);
            events.report_usage(usage);
            Err(TurnError::LoopLimit { iterations: 8 })
        }
    }

    /// A turn that hits the loop limit is attempted once, lands in its own
    /// outcome with the provider's reason, and still reports its tokens.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_loop_limit_is_billed_once_and_reported() {
        let runaway = Arc::new(Runaway::default());
        let report = run_late_runs_with(
            false,
            Driver::Live(runaway.clone()),
            EmbeddedStorageConfig::InMemory,
            &[1],
        )
        .await
        .expect("the run completes");
        let [investigation] = report.investigations.as_slice() else {
            panic!("one investigation, not {}", report.investigations.len());
        };
        assert_eq!(investigation.outcome, Outcome::LoopCeiling);
        assert!(
            investigation
                .detail
                .as_deref()
                .is_some_and(|reason| reason.contains("after 8 model requests")),
            "{:?}",
            investigation.detail
        );
        assert_eq!(runaway.0.load(Ordering::SeqCst), 1, "no retry");
        assert_eq!(
            investigation
                .tokens
                .map(|tokens| (tokens.input, tokens.output)),
            Some((300, 40))
        );
    }
}

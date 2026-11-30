//! The investigation bench: one embedded engine and one Odori runtime, and
//! the cases run through them one at a time.
//!
//! Everything under `scenario` is about the agent and the facts. It knows
//! the facts only through [`facts::FactStore`] and never names how a store
//! keeps them, so the same scenario runs over the in-memory store and the
//! SQL store (a test holds this module to that).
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
    collections::BTreeMap,
    net::TcpListener,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result};
use odori::{
    ConnectTarget, EmbeddedEngineConfig, EmbeddedStorageConfig, Engine, Json, OdoriRuntime,
    Providers, RunConfig, RunnerError, TokeiraConfig,
    agents::provider::{Provider, TurnUsage},
    mcp_bridge::BridgeConfig,
};
use serde::{Deserialize, Serialize};

use self::{
    cases::{Case, Score, score},
    facts::{FactStore, StoreKind},
    grounding::{GroundedBrief, ground},
    model::Brief,
    provider::{Recorder, ScriptedProvider, TurnCapture},
    tools::{Desk, EvidenceRecord, ToolLimits},
};

/// Who writes the brief.
#[derive(Debug, Clone)]
pub enum Driver {
    /// The fixed investigation routine: no model, no key, no spend.
    Scripted,
    /// A real provider and the model it is told to use.
    Live {
        provider: Arc<dyn Provider>,
        model: String,
    },
}

/// How one investigation ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// The brief passed both layers and reads with every value substituted.
    Grounded,
    /// The brief passed the guardrail but cites something the run never
    /// read.
    LayerBFailed,
    /// The structure guardrail (Layer A) blocked the brief.
    GuardrailBlocked,
    /// The final text did not parse as a brief.
    Unparsable,
    /// The provider hit its loop ceiling before the model stopped calling
    /// tools.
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
}

/// Token counts for one investigation, summed over its turns.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tokens {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
}

/// Everything one investigation produced, for the ledger.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Investigation {
    pub case: u8,
    pub store: String,
    /// The workflow run id, when a turn reported one.
    pub run_id: Option<String>,
    pub outcome: Outcome,
    /// The guardrail's reason, the parse error, the turn error, or Layer B's
    /// problems.
    pub detail: Option<String>,
    /// The final text when it did not parse as a brief.
    pub raw_text: Option<String>,
    pub brief: Option<Brief>,
    pub grounded: Option<GroundedBrief>,
    /// Scored from the brief's typed fields whenever a brief parsed; only a
    /// grounded brief counts as correct in the report.
    pub score: Option<Score>,
    pub records: BTreeMap<String, EvidenceRecord>,
    pub calls_answered: u32,
    pub calls_refused: u32,
    pub turns: usize,
    /// Each failed turn's error as the provider reported it.
    pub turn_errors: Vec<String>,
    /// `None` when any turn failed: a failed turn reports no usage, so the
    /// ledger charges that run its cost bound.
    pub tokens: Option<Tokens>,
    pub wall_seconds: f64,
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

/// Odori's Anthropic provider reports running past its loop ceiling with
/// this phrase in the turn error, which reaches the runner as run failure
/// text.
const LOOP_CEILING: &str = "without quiescing";

pub struct Bench {
    kind: StoreKind,
    desk: Arc<Desk>,
    captures: Arc<Mutex<Vec<TurnCapture>>>,
    config: RunConfig,
    runtime: OdoriRuntime,
    engine: Engine,
    // Held so no other process takes the engine's ports while it runs.
    _ports: (TcpListener, TcpListener),
}

impl std::fmt::Debug for Bench {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Bench")
            .field("kind", &self.kind)
            .field("desk", &self.desk)
            .finish_non_exhaustive()
    }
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
    pub async fn start(
        kind: StoreKind,
        driver: Driver,
        storage: EmbeddedStorageConfig,
        limits: ToolLimits,
        turn_timeout: Duration,
    ) -> Result<Self> {
        let desk = Arc::new(Desk::new(limits));
        let captures = Arc::new(Mutex::new(Vec::new()));
        let (inner, model): (Arc<dyn Provider>, Option<String>) = match driver {
            Driver::Scripted => (Arc::new(ScriptedProvider { kind }), None),
            Driver::Live { provider, model } => (provider, Some(model)),
        };
        let recorder = Arc::new(Recorder {
            inner,
            captures: captures.clone(),
        });
        let (engine, ports) = start_engine(storage)
            .await
            .context("starting the embedded engine")?;
        let runtime = OdoriRuntime::builder("brief-agent-spike")
            .connect(ConnectTarget::service_override(engine.service_override()))
            .agents(agents::registry(
                desk.clone(),
                kind,
                Recorder::NAME,
                model.as_deref(),
            ))
            .providers(Providers::new(recorder))
            .bridge(BridgeConfig::default())
            .start()
            .await
            .context("starting the Odori runtime")?;
        Ok(Self {
            kind,
            desk,
            captures,
            config: agents::run_config(turn_timeout),
            runtime,
            engine,
            _ports: ports,
        })
    }

    /// Investigate one case over `store`. A runner client error is a bench
    /// failure and returns `Err`; everything the agent did returns an
    /// [`Investigation`].
    pub async fn investigate(
        &self,
        case: &Case,
        store: Arc<dyn FactStore>,
        workflow_id: &str,
    ) -> Result<Investigation> {
        anyhow::ensure!(
            store.kind() == self.kind,
            "the bench was started for the {} store, not {}",
            self.kind.as_str(),
            store.kind().as_str()
        );
        self.desk.set_store(store);
        self.desk.drain();
        self.captures.lock().expect("capture lock").clear();
        let started = Instant::now();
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
        let wall_seconds = started.elapsed().as_secs_f64();
        let captures: Vec<TurnCapture> = self
            .captures
            .lock()
            .expect("capture lock")
            .drain(..)
            .collect();
        let run_id = captures.first().map(|capture| capture.run_id.clone());
        let mut gathered = self.desk.drain();
        let gathered = match &run_id {
            Some(run_id) => gathered.remove(run_id).unwrap_or_default(),
            None if gathered.len() == 1 => gathered.into_values().next().unwrap_or_default(),
            None => tools::Gathered::default(),
        };
        let last_text = captures
            .iter()
            .rev()
            .find_map(|capture| capture.text.clone());
        let parsed = |text: &Option<String>| {
            text.as_deref()
                .and_then(|text| serde_json::from_str::<Brief>(text).ok())
        };
        let (outcome, detail, brief, grounded) = match result {
            Ok(Json(brief)) => match ground(&brief, &gathered.records) {
                Ok(grounded) => (Outcome::Grounded, None, Some(brief), Some(grounded)),
                Err(problems) => (
                    Outcome::LayerBFailed,
                    Some(problems.join("; ")),
                    Some(brief),
                    None,
                ),
            },
            Err(RunnerError::GuardrailBlocked { reason, .. }) => (
                Outcome::GuardrailBlocked,
                Some(reason),
                parsed(&last_text),
                None,
            ),
            Err(RunnerError::Output(error)) => {
                (Outcome::Unparsable, Some(error.to_string()), None, None)
            }
            Err(RunnerError::Run { message }) if message.contains(LOOP_CEILING) => {
                (Outcome::LoopCeiling, Some(message), None, None)
            }
            Err(RunnerError::Run { message }) => (Outcome::TurnFailed, Some(message), None, None),
            Err(error @ RunnerError::BudgetExceeded { .. }) => {
                (Outcome::TurnFailed, Some(error.to_string()), None, None)
            }
            Err(error) => return Err(error).context("the runner could not run the investigation"),
        };
        let raw_text = match outcome {
            Outcome::Unparsable => last_text,
            _ => None,
        };
        let score = brief
            .as_ref()
            .map(|brief| score(case, brief, &gathered.records));
        Ok(Investigation {
            case: case.id,
            store: self.kind.as_str().to_owned(),
            run_id,
            outcome,
            detail,
            raw_text,
            brief,
            grounded,
            score,
            records: gathered.records,
            calls_answered: gathered.answered,
            calls_refused: gathered.refused,
            turns: captures.len(),
            turn_errors: captures
                .iter()
                .filter_map(|capture| capture.error.clone())
                .collect(),
            tokens: tokens(&captures),
            wall_seconds,
        })
    }

    pub async fn shutdown(self) -> Result<()> {
        self.runtime.shutdown().await?;
        self.engine.shutdown().await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    /// The scenario reaches the facts only through `FactStore`: no module
    /// under it uses the SQL engine's crates. Agent-facing text may still
    /// name the SQL dialect, which the model needs to write queries.
    #[test]
    fn nothing_under_scenario_uses_the_sql_engine() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/scenario");
        for entry in std::fs::read_dir(&root).expect("scenario directory") {
            let path = entry.expect("directory entry").path();
            let text = std::fs::read_to_string(&path).expect("scenario source");
            for name in ["datafusion", "arrow", "parquet"] {
                for used in [format!("{name}::"), format!("use {name}")] {
                    assert!(!text.contains(&used), "{} uses {used}", path.display());
                }
            }
        }
    }
}

//! The brief-agent spike: can an agent on Odori write a grounded brief
//! about late workflow runs, from facts it reads through four tools, and
//! what does that cost?
//!
//! `facts` writes each case's facts to Parquet. `run` and `sweep`
//! investigate cases, over the DataFusion store unless `--store` says
//! otherwise, and append every investigation to a JSON ledger. They run
//! the scripted investigator (no model, no key, no spend) unless `--live`
//! is given: offline is the default, so spend is never an accident.
//! `report` reads a ledger back as Markdown, rescoring every brief.
//! `regrade` applies the current Layer B and outcome rules to a stored
//! ledger and writes the result beside it, leaving the original untouched.
//!
//! Live runs read `ANTHROPIC_API_KEY` from the operator's environment,
//! through Odori's provider only: this binary checks that the variable is
//! set and never reads its value. A live run is refused before it starts
//! when its cost bound breaks the per-run ceiling or would take the
//! ledger past the total ceiling.

mod datafusion_store;
mod ledger;
mod scenario;

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context as _, Result, bail};
use clap::{Args, Parser, Subcommand, ValueEnum};
use odori::providers::{AnthropicConfig, AnthropicProvider};
use odori_dev_support::StorageArgs;

use crate::{
    datafusion_store::SqlStore,
    ledger::{Ceilings, Ledger, Limits, Prices, admit, report},
    scenario::{
        Bench, Driver, agents,
        cases::{CASE_IDS, case, facts},
        facts::{FactStore, MemoryStore, StoreKind},
        provider::WithoutNativeTools,
        regrade,
        tools::ToolLimits,
    },
};

#[derive(Debug, Parser)]
#[command(about = "Brief-agent spike: grounded briefs about late workflow runs")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Write every case's facts as Parquet and show what a reader sees.
    Facts {
        #[arg(long, default_value = "target/brief-agent/facts")]
        dir: PathBuf,
    },
    /// Investigate one case.
    Run {
        #[arg(long)]
        case: u8,
        #[arg(long, value_enum, default_value_t = Store::Datafusion)]
        store: Store,
        #[command(flatten)]
        common: Common,
    },
    /// Investigate many cases over one or both stores.
    Sweep {
        /// Cases to run, in order.
        #[arg(long, value_delimiter = ',', default_values_t = CASE_IDS)]
        cases: Vec<u8>,
        /// One store, or several separated by commas.
        #[arg(long = "store", value_enum, value_delimiter = ',', default_values_t = [Store::Datafusion])]
        stores: Vec<Store>,
        /// How many times to run each case.
        #[arg(long, default_value_t = 1)]
        repeat: u32,
        #[command(flatten)]
        common: Common,
    },
    /// Read a ledger back as Markdown.
    Report {
        #[arg(long, default_value = "target/brief-agent/ledger.json")]
        ledger: PathBuf,
    },
    /// Apply the current Layer B and outcome rules to a stored ledger,
    /// without running anything, and write the result to a new ledger.
    Regrade {
        #[arg(long, default_value = "target/brief-agent/ledger.json")]
        ledger: PathBuf,
        /// Where the regraded ledger goes; never the ledger it reads.
        #[arg(long)]
        out: PathBuf,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Store {
    /// Named questions over facts in process memory.
    Memory,
    /// Named questions and free SQL over Parquet.
    Datafusion,
}

impl Store {
    fn kind(self) -> StoreKind {
        match self {
            Store::Memory => StoreKind::Memory,
            Store::Datafusion => StoreKind::Sql,
        }
    }
}

#[derive(Debug, Clone, Args)]
struct Common {
    /// Call a real model. Without it the scripted investigator runs.
    #[arg(long)]
    live: bool,
    /// Run the scripted investigator. This is the default; the flag only
    /// states it.
    #[arg(long, conflicts_with = "live")]
    offline: bool,
    /// The model id for a live run.
    #[arg(long, required_if_eq("live", "true"))]
    model: Option<String>,
    /// US dollars per million input tokens, for the model being run.
    #[arg(long, required_if_eq("live", "true"))]
    input_price: Option<f64>,
    /// US dollars per million output tokens.
    #[arg(long, required_if_eq("live", "true"))]
    output_price: Option<f64>,
    /// US dollars per million tokens written to the prompt cache.
    #[arg(long, required_if_eq("live", "true"))]
    cache_write_price: Option<f64>,
    /// US dollars per million tokens read from the prompt cache.
    #[arg(long, required_if_eq("live", "true"))]
    cache_read_price: Option<f64>,
    /// `max_tokens` per model request.
    #[arg(long, default_value_t = 8192)]
    max_tokens: u32,
    /// Model requests per investigation: the provider's loop ceiling.
    #[arg(long, default_value_t = 6)]
    loop_iterations: u32,
    /// Tool calls that get an answer; later calls are refused.
    #[arg(long, default_value_t = ToolLimits::default().calls_per_run)]
    calls_per_run: u32,
    /// Ceiling on one tool answer, in bytes.
    #[arg(long, default_value_t = ToolLimits::default().result_bytes)]
    result_bytes: usize,
    /// Most one live run may cost, in US dollars.
    #[arg(long, default_value_t = Ceilings::default().per_run)]
    per_run_ceiling: f64,
    /// Most the ledger may charge across all live runs, in US dollars.
    #[arg(long, default_value_t = Ceilings::default().total)]
    total_ceiling: f64,
    #[arg(long, default_value_t = 600)]
    turn_timeout_seconds: u64,
    /// Defaults to `target/brief-agent/ledger.json` for live runs and
    /// `ledger-scripted.json` beside it for scripted ones.
    #[arg(long)]
    ledger: Option<PathBuf>,
    #[arg(long, default_value = "target/brief-agent/facts")]
    facts_dir: PathBuf,
    #[command(flatten)]
    storage: StorageArgs,
}

impl Common {
    fn ledger_path(&self) -> PathBuf {
        self.ledger.clone().unwrap_or_else(|| {
            PathBuf::from(if self.live {
                "target/brief-agent/ledger.json"
            } else {
                "target/brief-agent/ledger-scripted.json"
            })
        })
    }

    fn tool_limits(&self) -> ToolLimits {
        ToolLimits {
            calls_per_run: self.calls_per_run,
            result_bytes: self.result_bytes,
            ..ToolLimits::default()
        }
    }

    fn limits(&self, kind: StoreKind) -> Limits {
        Limits {
            loop_iterations: u64::from(self.loop_iterations),
            max_tokens: u64::from(self.max_tokens),
            tools: self.tool_limits(),
            request_bytes: agents::request_bytes(kind) as u64,
            overhead_bytes: Limits::OVERHEAD_BYTES,
            wrapper_bytes: Limits::WRAPPER_BYTES,
            calls_per_exchange: Limits::CALLS_PER_EXCHANGE,
        }
    }

    fn prices(&self) -> Prices {
        match (
            self.input_price,
            self.output_price,
            self.cache_write_price,
            self.cache_read_price,
        ) {
            (Some(input), Some(output), Some(cache_write), Some(cache_read)) => Prices {
                input,
                output,
                cache_write,
                cache_read,
            },
            _ => Prices::FREE,
        }
    }

    fn model_label(&self) -> String {
        self.model
            .clone()
            .filter(|_| self.live)
            .unwrap_or_else(|| "scripted".to_owned())
    }

    fn driver(&self) -> Result<Driver> {
        if !self.live {
            return Ok(Driver::Scripted);
        }
        // Presence only: the value is read by Odori's provider when a turn
        // runs, and never by this binary.
        if std::env::var_os("ANTHROPIC_API_KEY").is_none() {
            bail!(
                "ANTHROPIC_API_KEY is not set; a live run takes the key from the operator's \
                 environment"
            );
        }
        let model = self.model.clone().context("--live needs --model")?;
        let mut config = AnthropicConfig::default()
            .with_model(model.clone())
            .with_max_tokens(self.max_tokens);
        config.max_loop_iterations = self.loop_iterations;
        Ok(Driver::Live {
            provider: Arc::new(WithoutNativeTools {
                inner: Arc::new(AnthropicProvider::with_config(config)),
            }),
            model,
        })
    }
}

async fn open_store(kind: StoreKind, id: u8, facts_dir: &Path) -> Result<Arc<dyn FactStore>> {
    let facts = facts(id);
    Ok(match kind {
        StoreKind::Memory => Arc::new(MemoryStore::new(&facts)),
        StoreKind::Sql => {
            let dir = facts_dir.join(format!("case-{id}"));
            datafusion_store::write(&facts, &dir)?;
            Arc::new(SqlStore::open(&dir, facts.watermark).await?)
        }
    })
}

#[allow(clippy::print_stdout, reason = "the facts command prints its summary")]
async fn write_facts(dir: &Path) -> Result<()> {
    for id in CASE_IDS {
        let store = open_store(StoreKind::Sql, id, dir).await?;
        let title = case(id).map_or("", |case| case.title);
        println!(
            "case {id} ({title}): watermark {}, visible rows {:?}",
            scenario::facts::format_time(store.watermark()),
            store.row_counts().await?
        );
    }
    println!("Parquet written under {}", dir.display());
    Ok(())
}

#[allow(clippy::print_stdout, reason = "a sweep prints one line per run")]
async fn sweep(cases: &[u8], stores: &[Store], repeat: u32, common: &Common) -> Result<()> {
    let ledger_path = common.ledger_path();
    let mut ledger = Ledger::load(&ledger_path)?;
    let prices = common.prices();
    let ceilings = Ceilings {
        per_run: common.per_run_ceiling,
        total: common.total_ceiling,
    };
    let model = common.model_label();
    let started = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("the clock is before 1970")?
        .as_secs();
    for store in stores {
        let kind = store.kind();
        let limits = common.limits(kind);
        if common.live {
            println!(
                "{model} over the {} store: each run is bounded at ${:.2} ({} request bytes)",
                kind.as_str(),
                limits.bound(&prices),
                limits.request_bytes
            );
        }
        let bench = Bench::start(
            kind,
            common.driver()?,
            common.storage.resolve()?,
            common.tool_limits(),
            Duration::from_secs(common.turn_timeout_seconds),
        )
        .await?;
        for round in 1..=repeat {
            for &id in cases {
                let case = case(id).with_context(|| format!("there is no case {id}"))?;
                if common.live
                    && let Err(refusal) = admit(&ledger, &prices, &limits, &ceilings)
                {
                    println!("refused: {refusal}");
                    bench.shutdown().await?;
                    return Ok(());
                }
                let store_handle = open_store(kind, id, &common.facts_dir).await?;
                let workflow_id = format!("brief-{started}-{}-case-{id}-{round}", kind.as_str());
                let investigation = bench.investigate(&case, store_handle, &workflow_id).await?;
                let row = ledger.record(&model, investigation, &prices, &limits);
                println!(
                    "{model} {} case {id} round {round}: {} ({} calls{}) cost {} bound ${:.4}",
                    kind.as_str(),
                    row.investigation.outcome.as_str(),
                    row.investigation.calls_answered,
                    if row.investigation.calls_refused > 0 {
                        format!(", {} refused", row.investigation.calls_refused)
                    } else {
                        String::new()
                    },
                    row.cost_usd
                        .map_or("unknown".to_owned(), |cost| format!("${cost:.4}")),
                    row.bound_usd,
                );
                ledger.save(&ledger_path)?;
            }
        }
        bench.shutdown().await?;
    }
    println!(
        "ledger {}: ${:.4} charged over {} runs",
        ledger_path.display(),
        ledger.charged(),
        ledger.rows.len()
    );
    Ok(())
}

#[allow(clippy::print_stdout, reason = "the report is the command's output")]
fn print_report(path: &Path) -> Result<()> {
    println!("{}", report(&Ledger::load(path)?));
    Ok(())
}

/// Regrading changes outcomes after the runs were seen, so the original
/// ledger stays as it was and the regraded one is written separately: the
/// report can then show both.
fn regrade_ledger(path: &Path, out: &Path) -> Result<()> {
    anyhow::ensure!(
        path != out,
        "regrade writes a new ledger; --out must differ from --ledger"
    );
    anyhow::ensure!(path.exists(), "no ledger at {}", path.display());
    let mut ledger = Ledger::load(path)?;
    for row in &mut ledger.rows {
        regrade(&mut row.investigation)?;
    }
    ledger.save(out)?;
    print_report(out)
}

#[tokio::main]
async fn main() -> Result<()> {
    match Cli::parse().command {
        Command::Facts { dir } => write_facts(&dir).await,
        Command::Run {
            case,
            store,
            common,
        } => sweep(&[case], &[store], 1, &common).await,
        Command::Sweep {
            cases,
            stores,
            repeat,
            common,
        } => sweep(&cases, &stores, repeat, &common).await,
        Command::Report { ledger } => print_report(&ledger),
        Command::Regrade { ledger, out } => regrade_ledger(&ledger, &out),
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::VecDeque, sync::Mutex};

    use async_trait::async_trait;
    use odori::{
        EmbeddedStorageConfig,
        agents::provider::{
            Provider, TurnError, TurnEventSink, TurnOutcome, TurnRequest, TurnUsage,
        },
    };
    use serde_json::json;

    use super::*;
    use crate::scenario::{Investigation, Outcome};

    fn facts_dir(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target/brief-agent-tests")
            .join(format!("{name}-{}", std::process::id()))
    }

    async fn bench(kind: StoreKind, driver: Driver) -> Bench {
        Bench::start(
            kind,
            driver,
            EmbeddedStorageConfig::InMemory,
            ToolLimits::default(),
            Duration::from_secs(120),
        )
        .await
        .expect("bench started")
    }

    async fn investigate(bench: &Bench, kind: StoreKind, id: u8, dir: &Path) -> Investigation {
        let case = case(id).expect("case");
        let store = open_store(kind, id, dir).await.expect("store");
        bench
            .investigate(&case, store, &format!("test-{}-{id}", kind.as_str()))
            .await
            .expect("investigation ran")
    }

    /// Through the engine, the bridge and both grounding layers, the fixed
    /// routine writes a correct brief for every case over both stores.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_scripted_investigator_grounds_every_case_over_both_stores() {
        let dir = facts_dir("scripted");
        for kind in [StoreKind::Memory, StoreKind::Sql] {
            let bench = bench(kind, Driver::Scripted).await;
            for id in CASE_IDS {
                let investigation = investigate(&bench, kind, id, &dir).await;
                assert_eq!(
                    investigation.outcome,
                    Outcome::Grounded,
                    "{kind:?} case {id}: {:?}",
                    investigation.detail
                );
                let score = investigation.score.expect("a grounded brief is scored");
                assert!(score.correct, "{kind:?} case {id}: {score:?}");
                assert!(investigation.run_id.is_some());
                assert_eq!(investigation.calls_refused, 0);
                assert!(investigation.tokens.is_some());
                let grounded = investigation.grounded.expect("grounded brief");
                for step in &grounded.steps {
                    assert!(!step.text.contains('{'), "{}", step.text);
                }
            }
            bench.shutdown().await.expect("bench shut down");
        }
    }

    /// Records the tooling each turn arrives with.
    #[derive(Debug, Default)]
    struct Inspector(Mutex<Vec<(Option<Vec<String>>, usize)>>);

    #[async_trait]
    impl Provider for Inspector {
        fn name(&self) -> &str {
            "inspector"
        }

        async fn execute_turn(
            &self,
            request: TurnRequest,
            _events: TurnEventSink,
        ) -> Result<TurnOutcome, TurnError> {
            self.0.lock().expect("inspector lock").push((
                request.tooling.allowed_native_tools.clone(),
                request.tooling.mcp_servers.len(),
            ));
            Ok(TurnOutcome::new("inspector", "not a brief"))
        }
    }

    /// Through the runner and the bridge, the bridge's tool names reach an
    /// unwrapped provider as native tools (the Odori defect), and the
    /// wrapper removes them while the bridge stays attached.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_wrapper_removes_the_bridge_names_api_providers_refuse() {
        let dir = facts_dir("native-tools");
        let inspector = Arc::new(Inspector::default());
        let wrapped: Arc<dyn Provider> = Arc::new(WithoutNativeTools {
            inner: inspector.clone(),
        });
        for (provider, is_wrapped) in [
            (inspector.clone() as Arc<dyn Provider>, false),
            (wrapped, true),
        ] {
            let bench = bench(
                StoreKind::Memory,
                Driver::Live {
                    provider,
                    model: "inspector".to_owned(),
                },
            )
            .await;
            investigate(&bench, StoreKind::Memory, 1, &dir).await;
            bench.shutdown().await.expect("bench shut down");
            let (allowed, servers) = inspector
                .0
                .lock()
                .expect("inspector lock")
                .pop()
                .expect("one turn");
            assert_eq!(servers, 1, "the bridge is attached");
            if is_wrapped {
                assert_eq!(allowed, None);
            } else {
                assert!(
                    allowed.as_ref().is_some_and(|names| !names.is_empty()
                        && names.iter().all(|name| name.starts_with("mcp__"))),
                    "{allowed:?}"
                );
            }
        }
    }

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
        let bench = bench(
            StoreKind::Memory,
            Driver::Live {
                provider: canned,
                model: "canned".to_owned(),
            },
        )
        .await;
        let dir = facts_dir("canned");

        let blocked = investigate(&bench, StoreKind::Memory, 1, &dir).await;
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

        let ungrounded = investigate(&bench, StoreKind::Memory, 1, &dir).await;
        assert_eq!(ungrounded.outcome, Outcome::LayerBFailed);
        assert!(
            ungrounded
                .detail
                .as_deref()
                .is_some_and(|problems| problems.contains("unknown evidence e0a1b2c")),
            "{:?}",
            ungrounded.detail
        );

        let unparsable = investigate(&bench, StoreKind::Memory, 1, &dir).await;
        assert_eq!(unparsable.outcome, Outcome::Unparsable);
        assert_eq!(unparsable.raw_text.as_deref(), Some("not a brief"));

        bench.shutdown().await.expect("bench shut down");
    }
}

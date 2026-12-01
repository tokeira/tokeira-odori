// The run's narration is the example.
#![allow(clippy::print_stdout)]

use std::sync::Arc;

use anyhow::{Result, bail};
use clap::Parser;
use odori::providers::{AnthropicConfig, AnthropicProvider};
use odori_dev_support::StorageArgs;
use odori_examples::late_runs::{
    self as scenario, Driver, cases::CASE_IDS, provider::WithoutNativeTools,
};

/// Investigate late workflow runs and write a grounded brief for each case.
#[derive(Debug, Parser)]
#[command(name = "late-runs")]
struct Cli {
    /// Write the briefs with Claude through the Anthropic Messages API
    /// instead of the scripted investigator. The provider reads
    /// ANTHROPIC_API_KEY from the environment; every case spends API credit.
    #[arg(long)]
    live: bool,
    /// The model for a live run. Without it, Odori's Anthropic provider uses
    /// its default model.
    #[arg(long, requires = "live")]
    model: Option<String>,
    /// A case to investigate; repeat for more. Without it, all three run.
    #[arg(long = "case", value_parser = clap::value_parser!(u8).range(1..=3))]
    cases: Vec<u8>,
    #[command(flatten)]
    storage: StorageArgs,
}

/// Model requests one investigation may make. The scripted investigator
/// needs six tool calls at most; a model sometimes takes a few more.
const LOOP_ITERATIONS: u32 = 8;
/// `max_tokens` per model request: a brief is far shorter.
const MAX_TOKENS: u32 = 8192;

fn live_driver(model: Option<String>) -> Result<Driver> {
    // Presence only: the provider reads the value when a turn runs, and this
    // binary never does.
    if std::env::var_os("ANTHROPIC_API_KEY").is_none() {
        bail!(
            "--live needs ANTHROPIC_API_KEY in the environment: Odori's Anthropic provider reads \
             it when a turn runs"
        );
    }
    let mut config = AnthropicConfig::default().with_max_tokens(MAX_TOKENS);
    if let Some(model) = model {
        config = config.with_model(model);
    }
    config.max_loop_iterations = LOOP_ITERATIONS;
    Ok(Driver::Live(Arc::new(WithoutNativeTools {
        inner: Arc::new(AnthropicProvider::with_config(config)),
    })))
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let storage = cli.storage.resolve()?;
    let cases = if cli.cases.is_empty() {
        CASE_IDS.to_vec()
    } else {
        cli.cases
    };
    if !cli.live {
        let report = scenario::run_late_runs_with(true, Driver::Scripted, storage, &cases).await?;
        scenario::verify_late_runs(&report)?;
        println!();
        println!(
            "GREEN: {} briefs grounded and right about their case",
            report.investigations.len()
        );
        return Ok(());
    }
    let report =
        scenario::run_late_runs_with(true, live_driver(cli.model)?, storage, &cases).await?;
    let passed = report
        .investigations
        .iter()
        .filter(|investigation| investigation.passed())
        .count();
    // A brief the checks refused is the example working, not failing: the
    // run reports it and exits cleanly.
    println!();
    println!(
        "LIVE: {passed} of {} briefs grounded and right about their case",
        report.investigations.len()
    );
    Ok(())
}

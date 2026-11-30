//! The brief-writing agent: its instructions, typed output schema, output
//! guardrail and run configuration.
//!
//! The investigation is one turn: with `interactive` off the run completes
//! after its first turn, and that turn holds the provider's whole
//! model-and-tool loop. `RunBudget`'s caps are checked between turns, so
//! they never act here. The limits that do act are the provider's loop
//! ceiling and per-request `max_tokens`, and `turn_max_attempts`, which is
//! set to one: running past the loop ceiling is a retryable
//! `TurnError::Api`, and three attempts would bill a runaway investigation
//! three times.
//!
//! No `Effort` is set. Odori's Anthropic provider maps an effort to a
//! `budget_tokens` thinking budget, which current models reject with a 400.
//! Without one, no thinking setting is sent and each model uses its default.

use std::{sync::Arc, time::Duration};

use odori::{Agent, AgentRegistry, RunConfig};

use super::{
    facts::StoreKind,
    grounding::StructureGuardrail,
    model::brief_schema,
    tools::{Desk, tools},
};

pub const AGENT: &str = "brief-writer";

/// The same prompt for every case: nothing in it hints at the answer.
pub const PROMPT: &str = "Write the brief about late workflow runs in namespace shop, \
     working only from what the tools return.";

const COMMON: &str = "\
You investigate late workflow runs for the people who operate them, and write a brief: \
what is late, where, whose time it is, and why. Work only from what the tools return. \
The facts are complete up to the watermark and nothing after it exists.

How to investigate:
1. Call describe_tables first.
2. Find the workflow types with late runs. A run is late when its elapsed time (to its close, \
or to the watermark while open) exceeds its type's complete_within_seconds in expectations. \
A type with no expectation cannot be late; do not report it.
3. For each late type, call run_timeline on one of its longest late runs. Its value `largest` \
is whose time it is. Never work whose time it is out yourself.
4. Call deploys for the facts' period. If the deploys table has no rows, deploy capture is \
not running: put deploys in not_checked and do not attribute anything to a deploy.
5. If run_timeline's largest is unknown, worker poll telemetry for that task queue is \
missing: whose_time is unknown, and put worker_polls in not_checked.
6. If nothing is late, the verdict is nothing_late and there are no steps. Do not invent a \
problem.
7. Waits on timers and signals are waiting by design. If they make runs late, say the \
expectation may be wrong.

How to write the brief:
- One step per finding about one workflow type. Never blend two workflow types into one step.
- Never type a number, time, duration, version, run id or any identifier containing a digit. \
Put every figure and identifier in as a placeholder {evidence_id.value_name} naming a value a \
tool returned, for example: Retries rose from {e1a2b3c.r1_before} to {e1a2b3c.r1_after}.
- A step's evidence lists every evidence id its sentence cites. A measured step reports one \
measurement and cites exactly one evidence id. A step that links two pieces of evidence, such \
as a deploy and a rise in retries, is inferred.
- Placeholders in the headline or next_step must name evidence that a step cites.
- whose_time is the largest value from run_timeline for that workflow type.
- Write plainly, from the run's point of view.";

const MEMORY: &str = "\
The query tool answers named questions; late_runs_by_type and late_runs_of_type find late \
runs, and retries_around compares activity failures before and after a time.";

const SQL: &str = "\
The query tool runs one read-only SQL SELECT (DataFusion dialect). Time columns are UTC \
timestamps; to_unixtime(column) gives seconds, and the watermark from describe_tables can be \
written as a literal. Retries are facts with kind activity_failed.";

pub fn instructions(kind: StoreKind) -> String {
    let store = match kind {
        StoreKind::Memory => MEMORY,
        StoreKind::Sql => SQL,
    };
    format!("{COMMON}\n\n{store}")
}

/// The agent, with its tools bound to the desk, its typed output schema and
/// its Layer A guardrail. `model` is set only for live runs: the spike never
/// relies on a provider's default model.
pub fn agent(desk: Arc<Desk>, kind: StoreKind, provider: &str, model: Option<&str>) -> Agent {
    let mut agent = Agent::new(AGENT, instructions(kind))
        .with_provider(provider)
        .with_output_schema(brief_schema())
        .with_output_guardrail(StructureGuardrail);
    for tool in tools(desk, kind) {
        agent = agent.with_tool(tool);
    }
    if let Some(model) = model {
        agent = agent.with_model(model);
    }
    agent
}

pub fn registry(
    desk: Arc<Desk>,
    kind: StoreKind,
    provider: &str,
    model: Option<&str>,
) -> AgentRegistry {
    let mut registry = AgentRegistry::new();
    registry.register(agent(desk, kind, provider, model));
    registry
}

/// One non-interactive turn, one attempt.
pub fn run_config(turn_timeout: Duration) -> RunConfig {
    RunConfig::default()
        .with_interactive(false)
        .with_turn_max_attempts(1)
        .with_turn_timeout(turn_timeout)
}

/// Bytes every model request carries before any conversation: the system
/// instructions, the prompt, the tool definitions and the output schema.
/// The cost bound counts them, at no fewer than one byte per token.
pub fn request_bytes(kind: StoreKind) -> usize {
    let desk = Arc::new(Desk::new(super::tools::ToolLimits::default()));
    let tools: usize = tools(desk, kind)
        .iter()
        .map(|tool| {
            tool.name().len() + tool.description().len() + tool.input_schema().to_string().len()
        })
        .sum();
    instructions(kind).len() + PROMPT.len() + tools + brief_schema().to_string().len()
}

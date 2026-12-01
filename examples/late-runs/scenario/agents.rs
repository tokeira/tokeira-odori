//! The brief-writing agent: its instructions, typed output schema, output
//! guardrail and run configuration.
//!
//! The investigation is one turn: with `interactive` off the run completes
//! after its first turn, and that turn holds the provider's whole
//! model-and-tool loop. `RunBudget`'s caps are checked between turns, so
//! they never act here. The limits that do act are the provider's loop
//! ceiling and per-request `max_tokens`. A model still calling tools at the
//! ceiling fails the turn with `TurnError::LoopLimit`, which Odori does not
//! retry, so a runaway investigation is billed once. Other failures, such as
//! an overloaded API, get the runner's default three attempts.
//!
//! The effort is `Medium`, which the Anthropic provider sends as adaptive
//! thinking at `output_config.effort = "medium"`: Claude Opus 5.5's own
//! default, stated so a run does not change when the model's default does.

use std::{sync::Arc, time::Duration};

use odori::{Agent, AgentRegistry, Effort, RunConfig};

use super::{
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

pub fn instructions() -> String {
    format!("{COMMON}\n\n{MEMORY}")
}

/// The agent, with its tools bound to the desk, its typed output schema and
/// its Layer A guardrail. It names no model: the provider's configuration
/// chooses one.
pub fn agent(desk: Arc<Desk>, provider: &str) -> Agent {
    let mut agent = Agent::new(AGENT, instructions())
        .with_provider(provider)
        .with_effort(Effort::Medium)
        .with_output_schema(brief_schema())
        .with_output_guardrail(StructureGuardrail);
    for tool in tools(desk) {
        agent = agent.with_tool(tool);
    }
    agent
}

pub fn registry(desk: Arc<Desk>, provider: &str) -> AgentRegistry {
    let mut registry = AgentRegistry::new();
    registry.register(agent(desk, provider));
    registry
}

/// One non-interactive turn.
pub fn run_config(turn_timeout: Duration) -> RunConfig {
    RunConfig::default()
        .with_interactive(false)
        .with_turn_timeout(turn_timeout)
}

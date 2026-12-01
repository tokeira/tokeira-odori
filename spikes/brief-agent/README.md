# Spike: an agent that writes a grounded brief about late workflow runs

Can an agent on Odori read the facts about late workflow runs through a few
read-only tools and write a brief an operator can act on: what is late,
where, whose time it is, and why? Can every figure in that brief be traced
to a tool result, and what does one investigation cost?

Built and run offline on **2026-11-30** against Odori `0aeffe5` (0.4.0),
Tokeira engine **0.8.0**, Rust 1.99.1. The offline findings below come from
building the spike and running it with the scripted investigator. **No live
model has been run yet.** Findings that need a model are marked *pending
live runs*. The operator runs them, or a session runs them only with the
operator's go-ahead.

## What it does

Eight generated cases, each one morning of facts in namespace `shop` up to a
watermark at 10:00 UTC. Each case hides one answer: retries after an
application deploy (1), work waiting to start while workers poll (2), no
worker polling (3), runs waiting on timers and signals by design (4),
nothing late (5), late runs with no deploy capture (6), two workflow types
late for different reasons (7), and no poll telemetry for the late queue
(8).

The agent has four tools: `describe_tables`, `query`, `run_timeline` and
`deploys`. Each answer carries an `evidence_id` and a flat map of named
values. The brief cites values as `{evidence_id.value_name}` and never
types a figure or an identifier. Two layers check it:

- **Layer A**, an Odori output guardrail, checks structure: no typed
  digits, citations only from a step's own evidence, one citation for a
  measured step, and a verdict that agrees with the steps.
- **Layer B** runs after the run ends. Every cited id must exist for this
  run, every value name must be in its record, and each step must cite a
  record that supports its workflow type. A record supports a type when
  it names that type or one of the type's task queues, as a value or as a
  string literal in the SQL it answers, or when it is a record of deploys.
  Polls are keyed by task queue and deploys by service, and nothing in the
  facts maps a service to a workflow type. Values are then substituted.

`query` comes in two forms. Over the **memory** store it answers six named
questions. Over the **DataFusion** store it also runs one read-only SQL
`SELECT`. The case's facts are written to Parquet, and the agent's context
holds only views cut at the watermark, so no statement can see past it.
Both stores give identical answers to every named question in every case
(a test holds this).

## Running it

Offline is the default. It needs no key and spends nothing:

```bash
cargo run --locked -- facts                       # write Parquet, show row counts
cargo run --locked -- run --case 1                # DataFusion store
cargo run --locked -- run --case 1 --store memory
cargo run --locked -- sweep --store memory,datafusion
cargo run --locked -- report --ledger target/brief-agent/ledger-scripted.json
```

Live runs take the key from `ANTHROPIC_API_KEY` in the operator's own
environment. The binary checks that the variable is set and never reads
it. Odori's provider reads it when a turn runs. Prices are US dollars per
million tokens for the model being run. Nothing in the source sets a price
or a model:

```bash
cargo run --locked -- sweep --live --repeat 5 --model M \
  --input-price X --output-price Y --cache-write-price W --cache-read-price R
cargo run --locked -- sweep --live --store memory --model M \
  --input-price X --output-price Y --cache-write-price W --cache-read-price R
cargo run --locked -- report
```

Every investigation is appended to `target/brief-agent/ledger.json`, or
`ledger-scripted.json` when offline. The ledger file is rewritten after
each run, so a crash keeps every finished row. `report` rescores every
brief from its typed fields.

`regrade` applies the current Layer B and outcome rules to a stored
ledger without running anything. It writes a new ledger and leaves the one
it reads untouched, so a report can show both:

```bash
cargo run --locked -- regrade --ledger target/brief-agent/ledger.json \
  --out target/brief-agent/ledger-regraded.json
```

### Spend controls

The investigation is one Odori turn, which holds the provider's whole
model-and-tool loop. `RunBudget`'s caps are checked between turns, so they
never act here, and the API tier reports no dollar cost. The limits that
do act are set by the spike:

| Limit | Default | Why |
| --- | --- | --- |
| `--loop-iterations` | 6 | model requests per investigation |
| `--max-tokens` | 8192 | output per request, thinking included |
| `--calls-per-run` | 12 | tool calls answered; later calls get a short refusal |
| `--result-bytes` | 6000 | ceiling on one tool answer |
| turn attempts | 1 | so a runaway investigation is billed once, not three times |
| `--per-run-ceiling` | $2 | a run whose cost bound exceeds this never starts |
| `--total-ceiling` | $150 | a run that could take the ledger past this never starts |

The cost bound is computed before each run from these limits and the
request size, with tokens bounded by bytes. It is printed when a live sweep
starts. At list prices on 2026-11-30, the defaults bound one run at
**$1.65 on Claude Sonnet 5.5** and **$3.31 on Claude Opus 5.5**. Opus
therefore needs `--per-run-ceiling 3.5`, or a smaller `--max-tokens` or
`--loop-iterations`. One term of the bound is an assumption, not a limit
(finding 7). Every ledger row records whether the run stayed inside the
bound.

## Offline acceptance

Each item is held by a test (`cargo test --locked`, 42 tests):

- [x] The generator is deterministic, and two writes give byte-identical
  Parquet files.
- [x] Each case's facts contain its intended answer, including the
  whose-time split computed from facts and polls.
- [x] The memory and DataFusion stores answer every named question alike,
  in every case.
- [x] Layer A: one passing brief, and a blocked brief for each of its four
  rules.
- [x] Layer B: unknown id, unknown value name, a workflow type missing from
  the cited records, a type named only in a query's filter, poll records
  matched by task queue, deploy records for any type, and a successful
  substitution.
- [x] `regrade` applies the current rules to stored runs: a Layer B
  failure is checked again, and a failed turn whose errors show the loop
  ceiling becomes a loop-ceiling outcome.
- [x] `query` refuses DDL, DML, session statements and multiple
  statements. Neither store shows facts, polls or deploys after the
  watermark.
- [x] `run_timeline` attribution sums to the run's elapsed time in every
  case, with an open run measured to the watermark.
- [x] The cost bound refuses a run over the per-run ceiling, and one that
  could pass the total.
- [x] `report` scores from typed fields only.
- [x] Each case, over each store, runs end to end through the embedded
  engine and the bridge, with tools executing as activities. The scripted
  investigator grounds a correct brief in all 16 runs.
- [x] A blocked brief, a brief citing evidence the run never read, and
  unparsable text each land in their own outcome.
- [x] Nothing under `scenario/` uses a crate the Odori workspace lacks.
  DataFusion stays in `datafusion_store.rs`.

The scripted investigator is a fixed investigation routine. It makes real
tool calls through the bridge and writes a brief from the answers. The
brief planned recorded calls and a recorded answer instead. A routine
exercises the same path, and it keeps working when a tool's answer changes.

## Findings

### 1. A guardrail block ends the run, and the caller loses the text and the cost

`RunnerError::GuardrailBlocked` carries the guardrail's name and reason.
The blocked text and the turn's usage are not returned. The spike wraps
its provider in a recorder that keeps each turn's text and usage, so a
blocked brief is still in the ledger with what it cost.

*Pending live runs:* how often a block throws away an otherwise good
investigation, and what that costs. Those numbers decide whether a
correction turn is worth adding to Odori. Such a turn would feed the
guardrail's reason back to the model once.

### 2. Evidence does not survive a restart

`TurnRecord` holds a turn's input and final text. It does not hold the tool
calls made inside the turn. The spike keeps its evidence records in process
memory, keyed by the workflow run id from `ToolContext`. After a worker
restart, the bridge replays tool results from history without running the
handlers, so the records would be missing and Layer B would reject every
citation.

The tool answer already carries everything Layer B needs: the
`evidence_id` and the values. Durable evidence therefore needs one of two
things. Odori could expose a turn's tool calls and results with the run, or
each tool could write its record to durable storage keyed by run id and
evidence id. A brief written and checked in one process does not need this.
A brief that is audited later, or checked again after a restart, does.

### 3. Cost per investigation

*Pending live runs.* The bound is $1.65 per run on Sonnet 5.5 and $3.31 on
Opus 5.5. That covers the worst case: every request at full size and every
response at `max_tokens`. The proposal's estimate was about $0.50. The
ledger gives the median and the worst per case.

### 4. Prompt and schema

The instructions state the rules cases 5, 6 and 8 test. If nothing is
late, there are no steps. An empty deploys table goes in `not_checked`. A
whose-time of `unknown` means poll telemetry is missing. The schema is
sent as `output_config.format`, so the final text is constrained to it. A
brief can only fail to parse when it is cut off or refused.

*Pending live runs:* whether these instructions are all the model needed.

### 5. The two waiting lists

The commit-level list (what a fact can say a run waits for) has no value
for "a workflow task to finish". The generator counts workflow-task
processing as waiting for work to start, so `run_timeline` gives it to
whoever owns the start: `work_to_be_handed_out` or `a_worker_to_pick_up`.
The time is short here, but a slow workflow task would be blamed on the
queue. The commit-level list needs that value, or the split needs a rule
for it.

*Pending live runs:* which values the model confuses or wants.

### 6. Named questions against SQL

Over the memory store, the named questions were enough for the scripted
investigator in all eight cases, and it used three of the six. Over
DataFusion it writes SQL for the same steps. A column named `at` parses
without quoting.

*Pending live runs:* whether a model does as well with named questions as
with SQL, and which questions it wants that are not there.

### 7. What Odori lacked

The spike was not allowed to add these to Odori, so each was worked around:

- **An API-backed agent with tools cannot run through the runner.** The
  runner adds the bridge's tool names (`mcp__odori__<tool>`) to each turn's
  `allowed_native_tools` for every provider
  (`crates/odori-agents/src/run.rs`). The API providers refuse any
  non-empty list with `TurnError::Config`
  (`crates/odori-providers/src/api/mod.rs`). The first live run failed this
  way before any request was sent. The spike wraps the Anthropic provider
  in `WithoutNativeTools`, which clears the list. The provider still
  reaches the tools through `mcp_servers`. A test drives a turn through the
  runner and the bridge and checks both halves: the names arrive unwrapped,
  and the wrapper removes them.
- **The loop ceiling is retryable.** Running past `max_loop_iterations`
  fails the turn with `TurnError::Api`, which retries. A retry repeats the
  same runaway and bills it again. The spike sets one turn attempt. Running
  past the ceiling should be non-retryable.
- **No cap on tool calls per model response.** A response may ask for any
  number of tool calls, so no limit bounds the bytes those answers add. The
  cost bound assumes at most four calls per response. Each ledger row says
  whether a run stayed inside that assumption and under the bound.
- **`Effort` cannot be used with current models.** The provider maps an
  effort level to a `budget_tokens` thinking budget, which current Claude
  models reject with a 400. The spike sets no effort, so no thinking
  setting is sent and each model uses its default.
- **A truncated or refused response ends the turn as finished.** The
  provider continues only on a `tool_use` stop. A `max_tokens` or `refusal`
  stop is treated as the model having finished, and its partial text is
  returned. The run then shows a parse failure rather than the truncation.
- **A failed turn's spend is invisible to the caller.** The provider
  reports usage after each request, and Odori keeps it in heartbeat
  details. The runner's error carries none of it, so the ledger charges a
  failed run its full bound.
- **The caller does not learn the run id.** The runner returns only the
  typed output, while tools and the provider see the workflow run id. The
  spike runs investigations one at a time and matches them through the
  recorder.
- `ToolContext` is non-exhaustive and has no constructor, so a tool test
  builds one from JSON.

### 8. Poll telemetry

The whose-time split for work waiting to start has only polls as its
evidence. A minute with poll requests means the work was not handed out. A
minute with zero requests means no worker was polling. A missing minute
means unknown. That join needs the waiting fact to carry its task queue:
without it, the queue would have to come from somewhere outside the facts.
The spike lets a step citing `run_timeline` be `measured`. The split is
computed from stored rows, but for waiting to start it reads absence and
presence of polls, which is closer to an inference.

*Pending live runs:* whether the split holds up when a model reads it.

## Layout

```text
src/main.rs               command line, live provider, end-to-end tests
src/ledger.rs             prices, ceilings, cost bound, ledger, report
src/datafusion_store.rs   Parquet files and the SQL store
src/scenario/             everything about the agent and the facts:
  model.rs                the brief's typed shape and JSON Schema
  facts.rs                tables, questions, the store trait, the memory store, timelines
  cases.rs                the eight cases, their generator and scoring
  tools.rs                the four tools and the evidence records
  grounding.rs            Layer A guardrail and Layer B
  agents.rs               instructions, agent, run configuration
  provider.rs             the scripted investigator and the recorder
  mod.rs                  the bench: one engine, investigations one at a time
```

The crate is excluded from the Odori workspace and carries its own
`Cargo.lock`. That lock was seeded from the workspace's, so shared crates
keep Odori's versions. The one exception is `libc`, which DataFusion
requires at 0.2.191.

Odori's `cargo deny` passes, because the spike is outside the workspace.
Run from the spike's own manifest, the license check fails on one crate:
`tiny-keccak` (CC0-1.0), which Arrow pulls in through `ahash` and
`const-random`. If DataFusion ever enters the workspace, for example when
this spike becomes an example, that needs a license exception or another
store.

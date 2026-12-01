# Spike: an agent that writes a grounded brief about late workflow runs

Can an agent on Odori read the facts about late workflow runs through a few
read-only tools and write a brief an operator can act on: what is late,
where, whose time it is, and why? Can every figure in that brief be traced
to a tool result, and what does one investigation cost?

Built on **2026-11-30** against Odori `0aeffe5` (0.4.0), Tokeira engine
**0.8.0**, Rust 1.99.1. Run live on **2026-12-01** on Claude Opus 5.5
(`claude-opus-5-5`): 40 runs over the DataFusion store (eight cases, five
rounds each) and 8 over the memory store, after three single-case smoke
runs. *Live results* gives the numbers. The findings draw on both the build
and the runs.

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

The runs on 2026-12-01 used `--model claude-opus-5-5 --input-price 4
--output-price 20 --cache-write-price 5 --cache-read-price 0.20
--per-run-ceiling 3.5 --turn-timeout-seconds 1200`, with every other limit
at its default.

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
bound. Every live run did, and the dearest cost $0.18, eighteen times under
the Opus bound (finding 3).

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

## Live results

Claude Opus 5.5, 2026-12-01. *Passed* means grounded through both layers
and correct. *Right on content* means the brief's typed fields scored
correct, whatever the checks said. The pass mark was 34 of 40 over
DataFusion.

| Store | Runs | Passed | Right on content | Median cost | Worst cost |
| --- | --- | --- | --- | --- | --- |
| DataFusion, as run | 40 | 26 | 39 | $0.123 | $0.183 |
| DataFusion, regraded | 40 | **36** | 39 | $0.123 | $0.183 |
| Memory | 8 | 7 | 7 | $0.138 | $0.174 |

Passed per case:

| Case | DataFusion as run | DataFusion regraded | Memory |
| --- | --- | --- | --- |
| 1 retries after a deploy | 5 | 5 | 1 |
| 2 waiting while workers poll | 2 | 5 | 1 |
| 3 no worker polling | 0 | 4 | 0 |
| 4 timers and signals | 4 | 5 | 1 |
| 5 nothing late | 4 | 4 | 1 |
| 6 no deploy capture | 4 | 4 | 1 |
| 7 two types, two reasons | 4 | 4 | 1 |
| 8 no poll telemetry | 3 | 5 | 1 |

**Why there are two DataFusion rows.** Layer B, as first written, required
a step's workflow type to appear in a record the step cites. In the first
sweep it rejected 10 steps that were correct. Each cited only deploy
records or only poll records, and those carry a service or a task queue,
never a workflow type. After that sweep the rule was changed (finding 9),
and `regrade` checked the 40 stored briefs again without calling the
model. Both ledgers are kept. The memory sweep ran under the changed rule.

**What failed after regrading** (5 of 48 runs):

- Loop ceiling, twice, both case 3, one per store. Case 3 needed more than
  six model requests.
- Layer B, once: in case 6 the next step cited `r12_attempt`, a value the
  record did not hold.
- Layer A rule 2, twice, in cases 5 and 7: the headline cited evidence no
  step cited.

**Spend.** The 46 runs that reported usage cost $6.04. The two loop-ceiling
runs reported none, so the ledger charges each its bound ($3.29 and $3.31)
and shows $12.63. Before the sweep, two smoke runs cost $0.15 each. The
first smoke run failed before sending any request (finding 7). The smoke
runs are charged in a separate smoke ledger. The Console's total is the check on
these figures.

## Findings

### 1. A guardrail block ends the run, and the caller loses the text and the cost

`RunnerError::GuardrailBlocked` carries the guardrail's name and reason.
The blocked text and the turn's usage are not returned. The spike wraps
its provider in a recorder that keeps each turn's text and usage, so a
blocked brief is still in the ledger with what it cost.

Live, a block ended 2 of 48 runs. Both briefs were right on content, and
the two runs cost $0.08 and $0.17. Both reasons named an easy fix: the
headline cited evidence no step cited. A correction turn would feed the
reason back to the model once, for about one more request. It would
probably have saved both. At 2 in 48, a correction turn costs about the
same as a rerun. It earns its place when blocks are more common, or when a
run costs more than this one.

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

On Opus 5.5 one investigation cost $0.123 at the median over DataFusion
and $0.138 over memory. The dearest cost $0.183. That is a quarter of the
proposal's estimate of about $0.50. A typical run made 6 tool calls (at
most 10) and took 18 seconds. It read about 24,000 input tokens and wrote
about 1,500 output tokens.

Input is 76% of the cost, and none of it was cached. Odori's Anthropic
provider sets no `cache_control`, and every run reported zero cache reads
and writes. Each request in the loop resends the system prompt, the tools,
the schema and the conversation so far. Caching that prefix would cut most
of the input cost.

The bound was $3.29 per run, eighteen times the dearest run. It assumes
every response runs to `max_tokens`. No run wrote more than 2,642 output
tokens, of the 49,152 its limits allowed. The bound guards the ledger and
is far too loose to predict spend.

### 4. Prompt and schema

The instructions state the rules cases 5, 6 and 8 test. If nothing is
late, there are no steps. An empty deploys table goes in `not_checked`. A
whose-time of `unknown` means poll telemetry is missing. The schema is
sent as `output_config.format`, so the final text is constrained to it. A
brief can only fail to parse when it is cut off or refused.

Live, every brief that parsed (46 of 46) was right on verdict, whose time,
not-checked list and cause. That includes the nothing-late case, the
missing deploy capture and the missing poll telemetry. No response was cut
off or refused. The misses were about citation discipline and length:

- Twice the headline cited evidence that no step cited (Layer A rule 2).
  The instructions state this rule only for placeholders. It could be put
  as plainly as the rule against typed digits.
- Once a next step cited a value name the record did not hold.
- Case 3 hit the six-request loop ceiling in 2 of its 6 runs. Ruling out a
  deploy, and showing that no worker polled, take more requests than the
  other cases. A ceiling of eight would likely clear it, and the bound
  would rise with it.
- In one smoke run, a step about one workflow type also said that two
  others were not late. The instructions forbid blending types. Neither
  layer catches it when the cited record names all three types.

### 5. The two waiting lists

The commit-level list (what a fact can say a run waits for) has no value
for "a workflow task to finish". The generator counts workflow-task
processing as waiting for work to start, so `run_timeline` gives it to
whoever owns the start: `work_to_be_handed_out` or `a_worker_to_pick_up`.
The time is short here, but a slow workflow task would be blamed on the
queue. The commit-level list needs that value, or the split needs a rule
for it.

Live, whose time was right in every brief that parsed, and no step used a
value outside the list. The model took `largest` from `run_timeline`, as
instructed. The gap above did not show, because no case has a slow
workflow task. It needs a case of its own before the list is settled.

### 6. Named questions against SQL

Over the memory store, the named questions were enough for the scripted
investigator in all eight cases, and it used three of the six. Over
DataFusion it writes SQL for the same steps. A column named `at` parses
without quoting.

Live, the model did as well with named questions as with SQL. Over
memory, 7 of 8 passed. Over DataFusion, 36 of 40 passed after regrading,
and case 3's loop ceiling was the one failure common to both stores. Over
DataFusion the model wrote SQL for every query: 132 statements and no
named questions. Over memory it used all six named questions across the
eight runs. Neither store needed the per-run cap of 12 tool calls.

SQL cost the spike one thing. A statement can filter on a value without
selecting it (`WHERE workflow_type = 'OrderFulfilment'`), so the value
never appears in the answer. 44 of the 132 statements filtered on a
workflow type this way, and Layer B had to learn to read the statement
(finding 9). Named questions echo their
arguments, so they have no such gap.

### 7. What Odori lacked

The spike was not allowed to add these to Odori, so each was worked around
or recorded:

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
  failed run its full bound. Live, that charged $6.60 for the two
  loop-ceiling runs, where a finished run cost about $0.15.
- **The runner's error loses the turn's error.** A loop-ceiling run reached
  the caller as "Activity task failed". The provider's message survived
  only in what the spike's recorder kept. The bench now reads the
  recorder's turn errors to classify the run.
- **No prompt caching.** The Anthropic provider sends no `cache_control`,
  so every request pays full price for a prefix that never changes within
  a run (finding 3).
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

Live, the split held up when a model read it. Every brief that parsed in
case 3 (no worker polling) and case 8 (no poll telemetry) got whose time
right, and case 8's briefs put worker polls under not checked. The model
also reached the polls table directly, by task queue, to show the
missing minutes. That is what led to finding 9.

### 9. Grounding has to follow how each kind of fact is keyed

Layer B's first rule was that a step's workflow type must appear in a
record the step cites. Runs and facts carry a workflow type, but polls
carry a task queue and deploys carry a service. A correct step such as
"workers on the billing queue stopped polling", or "no deploy explains
this", cites only polls or only deploys. The first rule could never pass
it, and in the first sweep it rejected 10 such steps.

The rule now accepts a record that names the step's workflow type or one
of that type's task queues, taken from the facts. It accepts deploy
records for any type, because nothing maps a service to a workflow type.
It still rejects a step whose evidence is about another type.

Two lessons carry over to a product. A grounding check needs the same
joins the data has: type to task queue here, and service to workflow type
if deploys are ever to count as evidence about a type. And a check that
reads only a record's answer misses what the question filtered on, which
is where a SQL statement often says what it is about.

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

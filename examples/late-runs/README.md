# late-runs

An agent investigates late workflow runs and writes a brief for the people who
operate them: what is late, whose time it is, and why. The brief is typed, and
the model never types a figure. Every number, time, version and run id in it
is a placeholder that names a value a tool returned. Two checks hold the brief
to that before anyone reads it.

## Run the example

```console
cargo run -p odori-examples --example late-runs
```

The default run uses a scripted investigator, so it needs no key and spends
nothing. The engine, the run-loop workflow, the tool activities and both
checks are real. Add `--case 2` (repeatable) to run fewer cases. Select
storage with `--storage in-memory` (the default), `--storage managed-dsql` or
`--storage adopt-existing-endpoint`, as for every example (see the
[storage-mode table](../../docs/examples/README.md#storage-mode-flag)).

Typical output, abbreviated:

```text
CASE 1: Activity retries rise after an application deploy
  GROUNDED: every figure came from a tool answer (6 tool calls answered, 0 refused)
  OrderFulfilment runs are late.
  1. [OrderFulfilment | the application's activities | measured] The longest late OrderFulfilment run has taken 1h 0m, and 58m 13s of that was time for the application's activities.
  2. [OrderFulfilment | the application's activities | measured] Failed activity attempts rose from 5 in the hour before the deploy to 467 in the hour after.
  3. [OrderFulfilment | the application's activities | inferred] The rise began when order-service v1.4.2 was deployed at 2026-11-02T09:00:00Z.
  right about the case

CASE 2: Work waits to start and poll rows show no requests
  GROUNDED: every figure came from a tool answer (4 tool calls answered, 0 refused)
  InvoiceRun runs are late.
  1. [InvoiceRun | the application's workers | measured] The longest late InvoiceRun run has taken 49m 0s, and 49m 0s of that was time for the application's workers.
  right about the case

CASE 3: Nothing is late
  GROUNDED: every figure came from a tool answer (2 tool calls answered, 0 refused)
  Nothing is late up to the watermark.
  right about the case

GREEN: 3 briefs grounded and right about their case
```

## The three cases

Each case is a set of facts, generated from a fixed seed: the runs, the
transitions they committed, worker polls, deploys, and how long each workflow
type is expected to take. The facts end at a watermark; nothing after it
exists for the agent.

| Case | What happened | What a right brief says |
| --- | --- | --- |
| 1 | An application deploy makes one activity fail on every attempt | `OrderFulfilment` is late, the time is the application's activities, and the failures rose when `order-service` was deployed |
| 2 | The workers on the `billing` task queue stop polling | `InvoiceRun` is late and the time is the application's workers; only the poll rows show it |
| 3 | Nothing | Nothing is late, and there are no steps |

A brief is scored from its typed fields only (verdict, each step's workflow
type and whose time it is, what it could not check, and the deploy it names),
never from its prose.

## How a brief is checked

The agent reaches the facts only through four read-only tools:
`describe_tables`, `query` (a fixed set of named questions), `run_timeline` and
`deploys`. Each call runs as a durable activity through Odori's MCP bridge, and
its answer is kept as evidence under an id made from the tool name and its
arguments, such as `e1a2b3c`. The model cites a value as
`{e1a2b3c.r1_after}`.

Whose time a wait was is decided in Rust, by the run timeline, and never by
the model. A run waiting for work to start is the application's workers' time
in the minutes whose poll rows show no worker asking for work, Tokeira's time
when workers were asking, and unknown when there is no poll row at all.

**Layer A** is an Odori output guardrail. It sees only the brief, and refuses
it when:

1. the headline, a step or the next step contains a digit outside a
   placeholder;
2. a step cites evidence it does not list, or the headline or next step cites
   evidence no step lists;
3. a measured step lists other than exactly one piece of evidence;
4. the verdict disagrees with whether there are steps.

A refusal ends the run and is not retried.

**Layer B** runs after the run, against the evidence this run's tools
recorded. Every placeholder must name a value that a tool returned, and each
step's evidence must speak about the step's workflow type: name the type,
name one of its task queues, or be a deploy record. Layer B then replaces
each placeholder with the value it names, which gives the text above.

## Run it live

With `ANTHROPIC_API_KEY` set in your environment:

```console
cargo run -p odori-examples --example late-runs -- --live --model claude-opus-5-5
```

`--live` writes the briefs with Claude through Odori's Anthropic provider.
The provider reads the key from the environment when a turn runs; the example
only checks that it is set. Without `--model`, the provider's default model
answers.

Every case spends API credit. Each case is one turn of at most eight model
requests, each with `max_tokens` 8192, and the turn is attempted once. In the
spike this example comes from (`spikes/brief-agent/README.md`), an
investigation on Claude Opus 5.5 cost a median of about $0.12. The run prints
each case's tokens; a failed turn reports none, so check its cost in the
Anthropic Console.

A live brief that a check refuses is reported with the reason, and the run
still exits cleanly: catching it is what the checks are for. The run ends with
`LIVE: n of 3 briefs grounded and right about their case`.

## Known limits at Odori 0.4.0

- **Evidence lives in process memory.** It does not survive a restart: after
  one, tool results replay from workflow history without the handlers
  running, so the evidence would be missing and Layer B would reject every
  citation. Every tool answer is already in history as its activity's
  result. Durable evidence would mean Layer B reading the answers from there;
  Odori has no API for reading a finished run's tool results yet.
- **A live run needs a workaround.** With the bridge attached, Odori adds the
  bridge's tool names to `allowed_native_tools`, and the API providers refuse
  any turn whose list is not empty. `WithoutNativeTools` clears the list
  before the provider sees the turn. Remove it once Odori stops adding the
  names for API providers.
- **No prompt caching.** The Anthropic provider sends no `cache_control`, so
  every request pays the full input price for the instructions and the tool
  answers so far.
- **A failed turn loses its reason.** The runner reports it as "Activity task
  failed", without the provider's message or the tokens spent. The example
  wraps the provider in a recorder that keeps both, which is how it can tell
  a run that hit the request limit from any other failure.
- **The request limit is retryable.** Running past it is a retryable error,
  so a turn with three attempts would be billed three times. The example sets
  one attempt.
- **No effort level.** The Anthropic provider turns an effort level into a
  `budget_tokens` thinking budget, which current models refuse. The agent sets
  none, so each model thinks as it does by default.

## Regression test

`late_runs_grounds_every_scripted_brief` in
`tests/embedded/tests/examples.rs` runs the three cases with the scripted
investigator and requires every brief to be grounded and right about its case,
with no tool call refused:

```console
cargo test -p odori-embedded-harness --test examples late_runs_grounds_every_scripted_brief --locked -- --exact
```

## Code structure

The example owns its implementation under `late-runs/scenario/`:

- `mod.rs` starts the engine and runtime, runs the cases one at a time, applies
  Layer B and prints each brief.
- `cases.rs` generates each case's facts and scores a brief against it.
- `facts.rs` holds the fact rows, the watermark cut, the in-memory store and
  its named questions, and the run timeline.
- `tools.rs` defines the four tools, the evidence records and the caps on
  what a run can read.
- `grounding.rs` holds Layer A as a guardrail and Layer B.
- `agents.rs` holds the agent's instructions, output schema and run
  configuration.
- `model.rs` holds the brief's type and the two waiting lists.
- `provider.rs` holds the scripted investigator, the recorder and
  `WithoutNativeTools`.

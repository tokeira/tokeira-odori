# late-runs

## What it demonstrates

An agent investigates late workflow runs and writes a typed brief: what is
late, whose time it is, and why. The model never types a figure. Every
number, time, version and run id in the brief is a placeholder such as
`{e1a2b3c.r1_after}`, naming a value that one of its durable tool calls
returned.

Two checks hold the brief to that. An Odori output guardrail (Layer A)
refuses a brief with a digit outside a placeholder, a citation its step does
not list, a measured step with other than one piece of evidence, or a verdict
that disagrees with its steps. After the run, Layer B checks every
placeholder against the evidence the run's own tool calls recorded, and that
each step's evidence speaks about the step's workflow type. Only then are the
values substituted into the text a reader sees.

Three cases run through one embedded engine: retries that rise after an
application deploy, workers that stop polling one task queue, and nothing
late at all.

## Run it

```console
cargo run -p odori-examples --example late-runs
```

The scripted investigator needs no key and spends nothing. Add `--case 2`
(repeatable) to run fewer cases, and `--storage <mode>` as described in the
[examples index](README.md#storage-mode-flag).

To write the briefs with Claude through Odori's Anthropic provider, set
`ANTHROPIC_API_KEY` in your environment and add `-- --live`, optionally with
`--model`. Every live case spends API credit.

## Read the output

Each case prints its outcome, the grounded brief with each step's workflow
type, whose time it is and whether it is measured or inferred, what it could
not check, and whether the brief is right about the case. `GROUNDED` means
both checks passed; any other outcome is printed with its reason. The scripted
run ends with `GREEN` once all three briefs are grounded and right; a live run
ends with how many were.

The cases, the checks, the live settings and the limits at Odori 0.4.0 are in
the [example README](../../examples/late-runs/README.md).

# Providers

One provider call executes one complete turn. Subscription providers supervise
the vendor harness, stream liveness into activity heartbeats, record a session
ID as soon as it exists, and classify the terminal process result. A retry
resumes the session recovered from heartbeat details. Later conversation turns
fork from the prior recorded session so a failed attempt cannot contaminate the
accepted lineage.

A `Providers` value has one default provider and any number of named
additional providers. `Agent::with_provider` selects by
`Provider::name()`; an unbound agent uses the default.

## Claude Code subscription

`ClaudeProvider` runs one supervised `claude -p --output-format stream-json`
process per turn. It depends on **Claude Code 2.1.220 or newer**; 2.1.220 is
the conformance baseline.

Install it with the
[official Claude Code quickstart](https://code.claude.com/docs/en/quickstart),
then authenticate the harness in the same user environment that will run the
Odori worker:

```console
claude login
claude --version
```

Use `claude setup-token` instead of `claude login` for a supported headless
authentication flow. The binary must be on `PATH`; a nonstandard installation
can be selected with `ClaudeConfig::with_binary`.

At turn start, the provider removes inherited `ANTHROPIC_BASE_URL`,
`ANTHROPIC_AUTH_TOKEN`, and `ANTHROPIC_API_KEY` so subscription
authentication comes from Claude Code's own store. Explicit
`ClaudeConfig::with_env` values are applied afterward. A `ClaudeConfig`'s
debug output names those entries but never prints their values.

`ClaudeConfig::with_name` registers an instance under another name, so
differently configured instances can serve side by side, and
`ClaudeConfig::with_args` appends arguments to every invocation, such as
`--max-budget-usd 5`. An argument that repeats a flag the provider renders
itself (session, prompt, output format, system prompt, model, effort, schema,
or tooling) fails before spawn as a non-retryable `TurnError::Config`.

The provider warns, but does not refuse to run, when `claude --version`
differs from 2.1.220. Unknown stream events remain liveness. Authentication
failure (including an API 401 or 403) and subscription usage-cap exhaustion
are terminal with a login or reset-window instruction. A request the API
rejects outright — status 400, 404 (an unknown model, for one), or 422 — is a
non-retryable configuration error, the same mapping as the Anthropic API tier.
Rate limits, overload, and other API failures are retryable. A missing session
is non-retryable. A process death, timeout, or harness death while MCP calls
are pending is retryable.

An agent's output schema (`Agent::with_output_schema`) is passed as
`--json-schema`. The harness enforces it through a synthetic `StructuredOutput`
tool and reports the validated value in the result's `structured_output` field.
That value becomes the turn's final text, so `Json<T>` parses exactly what the
harness checked. Tool inputs are objects, so the schema root must declare
`"type": "object"`: any other root fails before spawn, and a schema the harness
itself rejects fails at startup, both as non-retryable `TurnError::Config`.
When the model never submits a valid value within the harness's own retries
(five by default), the turn fails as a retryable `TurnError::Api` that keeps
the harness's reason.

Provider name: `claude`, or the name `ClaudeConfig::with_name` gives.

## Codex subscription

`CodexProvider` supervises `codex app-server` over JSON-RPC. It starts,
resumes, or forks a persisted Codex thread and completes after the
`turn/completed` notification. It depends on **Codex CLI
0.148.0-alpha.15 or newer**; 0.148.0-alpha.15 is the conformance baseline.

Install it with the
[official Codex CLI getting-started guide](https://learn.chatgpt.com/docs/codex/cli#getting-started),
then authenticate the harness in the worker's environment:

```console
codex login
codex login status
codex --version
```

`CodexProvider::new()` resolves `codex` through `PATH`;
`CodexProvider::with_command` selects another executable. Version drift logs
a warning because app-server protocol compatibility is not guaranteed. Missing
CLI and authentication errors are terminal and include the commands above.

The provider removes inherited OpenAI API keys, API endpoints, organization and
project IDs, and `CODEX_API_KEY`; subscription authentication comes from the
Codex credential store. Rate limits, usage limits, quota, server overload, and
stream failures are retryable provider API failures. Bad requests, policy or
context-window failures, and protocol drift are configuration failures.
Missing resumed threads are non-retryable. Sandboxing and MCP failures retain
their separate tooling classification.

Codex's MCP tool timeout at this pin is a fixed wall-clock ceiling; progress
notifications do not extend it. The bridge pins a timeout above its keepalive
cadence, but a real tool must still complete within that ceiling.

Provider name: `codex`.

## Anthropic Messages API

Enable the `api-anthropic` feature and set `ANTHROPIC_API_KEY` in the
environment of the worker process:

```toml
[dependencies]
odori = { version = "0.1.0", features = ["api-anthropic"] }
```

`AnthropicProvider` streams Messages API responses and runs its internal
model/tool loop to quiescence within one turn. It retries transient HTTP
failures at most four times, honors `retry-after` up to 30 seconds, reports
token usage, and calls framework tools only through the `preview` MCP bridge.

Prompt caching is on by default. Each request carries two cache
breakpoints, both with the API's default five-minute lifetime:

- one on the system prompt, or on the last tool when there is no system
  prompt, which caches the tools and the instructions together;
- the request-level `cache_control`, which the API places on the last
  block and moves forward as the loop appends tool results.

A cache write costs 1.25× the plain input price, and a read costs 0.1× or
less, depending on the model. The provider reports both figures in
`TurnUsage`. A prompt below the model's minimum cacheable length is not
cached, and costs nothing extra. Turn caching off with
`AnthropicConfig::with_prompt_caching(false)` for a gateway or platform
that rejects the request-level field.

Multi-turn here is continuity-within-process: the provider stores message
history in memory. A new worker process cannot resume that Anthropic API
session. Use the subscription harness tier when the model session itself must
survive a process boundary.

Provider name: `anthropic-api`.

## OpenAI Responses API

Enable the `api-openai` feature and set `OPENAI_API_KEY` in the worker
process:

```toml
[dependencies]
odori = { version = "0.1.0", features = ["api-openai"] }
```

`OpenAiProvider` streams Responses API events and runs its internal
model/tool loop to quiescence within one turn. It uses the same bounded
transient retry policy and MCP-only framework-tool path as the Anthropic API
provider.

Each completed response ID becomes the next `previous_response_id`. This
continuity is server-side rather than process-local, but only lasts as long as
OpenAI retains the response chain. A missing resumed response is
`SessionNotFound`.

Provider name: `openai-api`.

## API-tier boundaries

The raw API tier is secondary and feature-gated. Its internal loop makes one
framework turn, not a durable replacement for vendor harness session storage.
Whole-loop activity retry reissues model requests and re-spends their tokens.
Framework tool results with a stable recorded identity replay from workflow
history, so those tool effects do not repeat.

API authentication is environment-only. Missing or rejected keys are
non-retryable configuration errors. Transient network errors, HTTP 429/529, and
server errors retry with bounded backoff and then surface as retryable
`TurnError::Api`.

Each provider caps the model requests one turn's loop may make
(`max_loop_iterations`, 16 by default). A turn whose model is still calling
tools at the cap fails with `TurnError::LoopLimit`, which is not retried: a
retry would pay for the same requests again and usually end the same way.

## Reasoning effort

`Agent::with_effort(Effort)` sets a provider-neutral deliberation level:
`none`, `minimal`, `low`, `medium`, `high`, `xhigh`, or `max` — the
union of the vendor surfaces Odori drives. Unset means the backend's own
default; `none` is the explicit request for no deliberation, where the
backend can be told so.
Every (provider, level) pair either maps onto that backend's lever or
fails **before spawn** as a non-retryable `TurnError::Config` naming the
gap; a level is never silently ignored, clamped, or coerced. Like model
and guardrail selection, effort is worker-side agent configuration:
change it under in-flight runs and the same determinism caveat as any
registry change applies.

| Effort | Claude Code (pinned 2.1.220) | Codex app-server | Anthropic Messages API | OpenAI Responses API |
| --- | --- | --- | --- | --- |
| `none` | **config error** — the pin has no none tier | `model_reasoning_effort = "none"` | `thinking.type = "disabled"` (refused by models that always think, such as Claude Opus 5.5) | `reasoning.effort = "none"` |
| `minimal` | **config error** — the pin has no minimal tier | `"minimal"` | **config error** — the API has no minimal level | `"minimal"` |
| `low` | `--effort low` | `"low"` | adaptive thinking, `output_config.effort = "low"` | `"low"` |
| `medium` | `--effort medium` | `"medium"` | adaptive thinking, `output_config.effort = "medium"` | `"medium"` |
| `high` | `--effort high` | `"high"` | adaptive thinking, `output_config.effort = "high"` | `"high"` |
| `xhigh` | `--effort xhigh` | `"xhigh"` | adaptive thinking, `output_config.effort = "xhigh"` | `"xhigh"` |
| `max` | `--effort max` | **config error** — Codex tops out at `xhigh` | adaptive thinking, `output_config.effort = "max"` | **config error** — no such level |

Sources, checked 2026-08-30: the Claude column was verified against the
pinned 2.1.220 binary's own usage text (`--effort <level>` accepting
`low, medium, high, xhigh, max`); the Codex column against the Codex
configuration reference's `model_reasoning_effort` set; the API columns
against the vendors' request schemas. Within a mapped set, **model**
support still varies — Codex models and OpenAI's Responses API each
accept subsets of their ladder (`xhigh` is limited to the codex-max
line), and such rejections come back from the vendor as non-retryable
configuration errors rather than being second-guessed in Odori.

The Anthropic column was checked on 2026-12-01 against the Messages API
reference. Current models (Claude Opus 4.7 and later, Fable and Sonnet 5
and later) take adaptive thinking with an `output_config.effort` level of
the same name, and refuse `thinking.budget_tokens` with a 400. With no
effort set, the provider sends no thinking setting and the model uses its
own default; Claude Opus 5.5 always thinks, at `medium` unless told
otherwise. Models that predate adaptive thinking, such as Claude Haiku
4.5, take a budget instead: set `AnthropicConfig::with_thinking_budget(n)`,
the provider-level default for turns whose agent sets no effort,
validated on use against the API's 1024-token floor and the `max_tokens`
ceiling. An agent-level effort always overrides it, `Effort::None`
included. Streamed thinking blocks are assembled verbatim — text and
signature — so the internal tool loop's assistant echo satisfies the
API's thinking contract.

## Working directory

`Agent::with_working_directory` runs an agent's turns in a directory other
than the worker's own. Claude Code starts in that directory, which is also
where it looks for the project's `CLAUDE.md` and settings. Codex starts its
app-server there and opens the thread with that directory as its `cwd`. A
relative path resolves against the worker's working directory when the turn
starts. A directory that does not exist fails the turn before spawn as a
non-retryable `TurnError::Config`, as does a path Codex cannot receive
because it is not UTF-8. The API providers run no harness process and ignore
the setting.

## Error surfaces

Providers map failures to one public taxonomy:

| Class | Retry | Meaning |
| --- | --- | --- |
| `Api` | yes | Vendor API, rate limit, quota, overload, or exhausted transient HTTP retries |
| `SessionNotFound` | no | The requested harness session or API response chain no longer exists |
| `HarnessDied` | yes | The CLI ended without a terminal result |
| `HarnessDiedAwaitingTools` | yes | The CLI died with durable MCP calls still pending |
| `Config` | no | Missing binary, authentication, invalid flags, protocol drift, or rejected request |
| `Timeout` | yes | The provider-side turn deadline elapsed |
| `Tooling` | yes | The MCP attachment or tool transport failed mid-turn |
| `LoopLimit` | no | An API provider's tool loop made its configured number of model requests with the model still calling tools |

The turn activity applies its configured retry policy to retryable classes.
None of these classes turns a quota error or dead harness into an unbounded
wait.

//! The scripted provider for offline runs, and the recorder every run's
//! provider is wrapped in.
//!
//! The scripted provider is a fixed investigation routine, not a model: it
//! calls the four tools through the durable bridge exactly as a live model's
//! tool calls arrive (so each runs as an activity), reads their answers, and
//! writes a brief that cites them by placeholder. With the DataFusion store
//! it writes SQL. It exists so the tools, both grounding layers and the
//! substitution can be exercised end to end with no key and no spend.
//!
//! The recorder keeps each turn's final text and usage. Odori's runner
//! reports a guardrail block with its reason only, so without the recorder
//! the blocked text and the tokens it cost would be lost (finding 1).
//!
//! [`WithoutNativeTools`] works around an Odori 0.4.0 defect that stops any
//! API-backed agent with tools from running through the runner (finding 7).

use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex},
};

use async_trait::async_trait;
use odori::agents::provider::{
    Provider, TurnError, TurnEvent, TurnEventSink, TurnOutcome, TurnRequest, TurnTooling, TurnUsage,
};
use odori_dev_support::endpoint;
use serde_json::{Value, json};

use super::{
    facts::{StoreKind, parse_time},
    model::{Basis, Brief, Check, EvidenceId, Step, Verdict, VisualSpec, WhoseTime},
};

/// One turn as the recorder saw it.
#[derive(Debug, Clone)]
pub struct TurnCapture {
    /// The workflow run id, which is also what tools key evidence by.
    pub run_id: String,
    pub text: Option<String>,
    /// `None` when the turn failed: a failed turn returns no usage.
    pub usage: Option<TurnUsage>,
    pub error: Option<String>,
}

/// Wraps the provider a run uses and records each turn.
#[derive(Debug)]
pub struct Recorder {
    pub inner: Arc<dyn Provider>,
    pub captures: Arc<Mutex<Vec<TurnCapture>>>,
}

impl Recorder {
    pub const NAME: &'static str = "recorded";
}

#[async_trait]
impl Provider for Recorder {
    fn name(&self) -> &str {
        Self::NAME
    }

    async fn execute_turn(
        &self,
        request: TurnRequest,
        events: TurnEventSink,
    ) -> Result<TurnOutcome, TurnError> {
        let run_id = request.identity.run_id.clone();
        let result = self.inner.execute_turn(request, events).await;
        let capture = match &result {
            Ok(outcome) => TurnCapture {
                run_id,
                text: Some(outcome.text.clone()),
                usage: Some(outcome.usage.clone()),
                error: None,
            },
            Err(error) => TurnCapture {
                run_id,
                text: None,
                usage: None,
                error: Some(error.to_string()),
            },
        };
        self.captures.lock().expect("capture lock").push(capture);
        result
    }
}

/// Removes the bridge's tool names from `allowed_native_tools` before an
/// API-backed provider sees the turn.
///
/// With the bridge attached, Odori's turn activity adds every bridge tool
/// (`mcp__odori__query` and the rest) to `allowed_native_tools`, the list
/// Claude Code passes to `--allowedTools`. The API providers refuse any
/// non-empty list with `TurnError::Config` before making a request, so at
/// Odori 0.4.0 no API-tier agent with framework tools can run through the
/// runner. They reach the tools through the bridge's server entry in
/// `mcp_servers` and never read the list, so clearing it changes nothing
/// else. Remove this once Odori stops merging the names for API providers.
#[derive(Debug)]
pub struct WithoutNativeTools {
    pub inner: Arc<dyn Provider>,
}

#[async_trait]
impl Provider for WithoutNativeTools {
    fn name(&self) -> &str {
        self.inner.name()
    }

    async fn execute_turn(
        &self,
        mut request: TurnRequest,
        events: TurnEventSink,
    ) -> Result<TurnOutcome, TurnError> {
        request.tooling.allowed_native_tools = None;
        self.inner.execute_turn(request, events).await
    }
}

fn tooling_error(error: impl std::fmt::Display) -> TurnError {
    TurnError::Tooling {
        message: error.to_string(),
    }
}

/// Call one bridge tool over MCP `tools/call` and return its parsed answer.
async fn call_tool(
    tooling: &TurnTooling,
    name: &str,
    arguments: Value,
    call_id: &str,
) -> Result<Value, TurnError> {
    let (url, authorization) = endpoint(tooling)?;
    let body = reqwest::Client::new()
        .post(url)
        .header("Authorization", authorization)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": call_id,
            "method": "tools/call",
            "params": {
                "name": name,
                "arguments": arguments,
                "_meta": {"odori/callId": call_id},
            },
        }))
        .send()
        .await
        .map_err(tooling_error)?
        .text()
        .await
        .map_err(tooling_error)?;
    let frame = body
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .next_back()
        .ok_or_else(|| tooling_error("bridge returned no final SSE frame"))?;
    let frame: Value = serde_json::from_str(frame).map_err(tooling_error)?;
    if let Some(error) = frame.pointer("/error/message").and_then(Value::as_str) {
        return Err(tooling_error(error));
    }
    let text = frame
        .pointer("/result/content/0/text")
        .and_then(Value::as_str)
        .ok_or_else(|| tooling_error(format!("tool response has no text: {frame}")))?;
    if frame.pointer("/result/isError").and_then(Value::as_bool) == Some(true) {
        return Err(tooling_error(format!("{name} refused: {text}")));
    }
    serde_json::from_str(text).map_err(tooling_error)
}

/// A tool answer's id and values.
struct Answer {
    id: String,
    values: Value,
}

impl Answer {
    fn text(&self, name: &str) -> Option<&str> {
        self.values.get(name).and_then(Value::as_str)
    }

    fn int(&self, name: &str) -> Option<i64> {
        self.values.get(name).and_then(Value::as_i64)
    }

    fn cite(&self, name: &str) -> String {
        format!("{{{}.{name}}}", self.id)
    }
}

/// SQL literals here only ever carry workflow type names the tools returned.
fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

#[derive(Debug)]
pub struct ScriptedProvider {
    pub kind: StoreKind,
}

impl ScriptedProvider {
    pub const NAME: &'static str = "scripted";
}

/// One scripted investigation's state.
struct Script<'a> {
    kind: StoreKind,
    tooling: &'a TurnTooling,
    calls: u32,
}

impl Script<'_> {
    async fn call(&mut self, name: &str, arguments: Value) -> Result<Answer, TurnError> {
        self.calls += 1;
        let answer = call_tool(
            self.tooling,
            name,
            arguments,
            &format!("scripted-{}", self.calls),
        )
        .await?;
        Ok(Answer {
            id: answer["evidence_id"]
                .as_str()
                .ok_or_else(|| tooling_error("answer has no evidence_id"))?
                .to_owned(),
            values: answer["values"].clone(),
        })
    }

    async fn late_types(&mut self, watermark: i64) -> Result<Vec<String>, TurnError> {
        let answer = match self.kind {
            StoreKind::Memory => {
                self.call("query", json!({"question": "late_runs_by_type"}))
                    .await?
            }
            StoreKind::Sql => {
                self.call(
                    "query",
                    json!({"sql": format!(
                        "SELECT r.workflow_type, COUNT(*) AS runs, \
                         SUM(CASE WHEN COALESCE(to_unixtime(r.closed_at), {watermark}) \
                           - to_unixtime(r.started_at) > e.complete_within_seconds \
                           THEN 1 ELSE 0 END) AS late_runs \
                         FROM runs r JOIN expectations e \
                           ON r.namespace = e.namespace AND r.workflow_type = e.workflow_type \
                         GROUP BY r.workflow_type ORDER BY late_runs DESC, r.workflow_type"
                    )}),
                )
                .await?
            }
        };
        let rows = answer.int("row_count").unwrap_or_default();
        Ok((1..=rows)
            .filter(|row| answer.int(&format!("r{row}_late_runs")).unwrap_or_default() > 0)
            .filter_map(|row| {
                answer
                    .text(&format!("r{row}_workflow_type"))
                    .map(str::to_owned)
            })
            .collect())
    }

    async fn longest_late_run(
        &mut self,
        workflow_type: &str,
        watermark: i64,
    ) -> Result<String, TurnError> {
        let answer = match self.kind {
            StoreKind::Memory => {
                self.call(
                    "query",
                    json!({"question": "late_runs_of_type", "workflow_type": workflow_type, "limit": 1}),
                )
                .await?
            }
            StoreKind::Sql => {
                let elapsed = format!(
                    "COALESCE(to_unixtime(r.closed_at), {watermark}) - to_unixtime(r.started_at)"
                );
                self.call(
                    "query",
                    json!({"sql": format!(
                        "SELECT r.run_id, {elapsed} AS elapsed_seconds \
                         FROM runs r JOIN expectations e \
                           ON r.namespace = e.namespace AND r.workflow_type = e.workflow_type \
                         WHERE r.workflow_type = {} AND {elapsed} > e.complete_within_seconds \
                         ORDER BY elapsed_seconds DESC, r.run_id LIMIT 1",
                        quoted(workflow_type)
                    )}),
                )
                .await?
            }
        };
        answer
            .text("r1_run_id")
            .map(str::to_owned)
            .ok_or_else(|| tooling_error(format!("no late run of {workflow_type}")))
    }

    /// Activity failures before and after `at`, and the value names that
    /// hold them.
    async fn retries_around(
        &mut self,
        workflow_type: &str,
        at_text: &str,
    ) -> Result<(Answer, &'static str, &'static str), TurnError> {
        match self.kind {
            StoreKind::Memory => {
                let answer = self
                    .call(
                        "query",
                        json!({
                            "question": "retries_around",
                            "workflow_type": workflow_type,
                            "at": at_text,
                            "minutes": 60,
                        }),
                    )
                    .await?;
                Ok((answer, "r1_before", "r1_after"))
            }
            StoreKind::Sql => {
                let at =
                    parse_time(at_text).ok_or_else(|| tooling_error("unreadable deploy time"))?;
                let answer = self
                    .call(
                        "query",
                        json!({"sql": format!(
                            "SELECT {name} AS workflow_type, \
                             COUNT(CASE WHEN to_unixtime(at) < {at} THEN 1 END) AS failures_before, \
                             COUNT(CASE WHEN to_unixtime(at) >= {at} THEN 1 END) AS failures_after \
                             FROM facts WHERE workflow_type = {name} AND kind = 'activity_failed' \
                             AND to_unixtime(at) >= {from} AND to_unixtime(at) < {to}",
                            name = quoted(workflow_type),
                            from = at - 3600,
                            to = at + 3600,
                        )}),
                    )
                    .await?;
                Ok((answer, "r1_failures_before", "r1_failures_after"))
            }
        }
    }

    async fn investigate(&mut self) -> Result<Brief, TurnError> {
        let tables = self.call("describe_tables", json!({})).await?;
        let watermark_text = tables
            .text("watermark")
            .ok_or_else(|| tooling_error("describe_tables gave no watermark"))?
            .to_owned();
        let watermark =
            parse_time(&watermark_text).ok_or_else(|| tooling_error("unreadable watermark"))?;
        let deploys_captured = tables.int("deploys_rows").unwrap_or_default() > 0;
        let late = self.late_types(watermark).await?;
        if late.is_empty() {
            return Ok(Brief {
                verdict: Verdict::NothingLate,
                headline: "Nothing is late up to the watermark.".to_owned(),
                steps: Vec::new(),
                not_checked: if deploys_captured {
                    Vec::new()
                } else {
                    vec![Check::Deploys]
                },
                next_step: None,
            });
        }
        let mut steps = Vec::new();
        let mut not_checked = BTreeSet::new();
        let mut next_step = None;
        let mut deploys: Option<Answer> = None;
        for workflow_type in &late {
            let run_id = self.longest_late_run(workflow_type, watermark).await?;
            let line = self.call("run_timeline", json!({"run_id": run_id})).await?;
            let largest = line
                .text("largest")
                .and_then(WhoseTime::parse)
                .ok_or_else(|| tooling_error("run_timeline gave no largest"))?;
            steps.push(Step {
                workflow_type: workflow_type.clone(),
                whose_time: largest,
                sentence: format!(
                    "The longest late {} run has taken {}, and {} of that was time for {}.",
                    line.cite("workflow_type"),
                    line.cite("elapsed"),
                    line.cite(largest.as_str()),
                    line.cite("largest_owner"),
                ),
                evidence: vec![EvidenceId(line.id.clone())],
                basis: Basis::Measured,
                visual: VisualSpec::Timeline,
            });
            match largest {
                WhoseTime::ARetryToStart | WhoseTime::AnActivityToFinish => {
                    if !deploys_captured {
                        not_checked.insert(Check::Deploys);
                        continue;
                    }
                    if deploys.is_none() {
                        deploys = Some(
                            self.call(
                                "deploys",
                                json!({"from": super::facts::format_time(watermark - 4 * 3600)}),
                            )
                            .await?,
                        );
                    }
                    let found = deploys.as_ref().and_then(|answer| {
                        let rows = answer.int("row_count").unwrap_or_default();
                        (1..=rows).rev().find_map(|row| {
                            (answer.text(&format!("r{row}_owner")) == Some("application"))
                                .then(|| {
                                    answer
                                        .text(&format!("r{row}_at"))
                                        .map(|at| (row, at.to_owned()))
                                })
                                .flatten()
                        })
                    });
                    let Some((row, at)) = found else {
                        continue;
                    };
                    let (retries, before, after) = self.retries_around(workflow_type, &at).await?;
                    let deploy = deploys.as_ref().expect("deploys were read above");
                    steps.push(Step {
                        workflow_type: workflow_type.clone(),
                        whose_time: largest,
                        sentence: format!(
                            "Failed activity attempts rose from {} in the hour before the deploy to {} in the hour after.",
                            retries.cite(before),
                            retries.cite(after),
                        ),
                        evidence: vec![EvidenceId(retries.id.clone())],
                        basis: Basis::Measured,
                        visual: VisualSpec::BeforeAfter,
                    });
                    steps.push(Step {
                        workflow_type: workflow_type.clone(),
                        whose_time: largest,
                        sentence: format!(
                            "The rise began when {} {} was deployed at {}.",
                            deploy.cite(&format!("r{row}_service")),
                            deploy.cite(&format!("r{row}_version")),
                            deploy.cite(&format!("r{row}_at")),
                        ),
                        evidence: vec![
                            EvidenceId(deploy.id.clone()),
                            EvidenceId(retries.id.clone()),
                        ],
                        basis: Basis::Inferred,
                        visual: VisualSpec::None,
                    });
                }
                WhoseTime::Unknown => {
                    not_checked.insert(Check::WorkerPolls);
                }
                WhoseTime::ATimer | WhoseTime::ASignal => {
                    next_step = Some(format!(
                        "The expectation for {workflow_type} may be wrong: its runs wait on timers and signals by design."
                    ));
                }
                _ => {}
            }
        }
        Ok(Brief {
            verdict: Verdict::Late,
            headline: format!("{} runs are late.", late.join(" and ")),
            steps,
            not_checked: not_checked.into_iter().collect(),
            next_step,
        })
    }
}

#[async_trait]
impl Provider for ScriptedProvider {
    fn name(&self) -> &str {
        Self::NAME
    }

    async fn execute_turn(
        &self,
        request: TurnRequest,
        events: TurnEventSink,
    ) -> Result<TurnOutcome, TurnError> {
        let session_id = format!("scripted-{}", request.identity.run_id);
        events.emit(TurnEvent::SessionStarted {
            session_id: session_id.clone(),
        });
        let mut script = Script {
            kind: self.kind,
            tooling: &request.tooling,
            calls: 0,
        };
        let brief = script.investigate().await?;
        let text = serde_json::to_string(&brief).map_err(tooling_error)?;
        let mut usage = TurnUsage::default();
        usage.input_tokens = Some(1000);
        usage.output_tokens = Some(200);
        usage.cached_input_tokens = Some(0);
        usage.cache_creation_input_tokens = Some(0);
        events.report_usage(usage.clone());
        let mut outcome = TurnOutcome::new(session_id, text);
        outcome.usage = usage;
        Ok(outcome)
    }
}

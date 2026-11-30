//! The four read-only tools, and the evidence record behind every result.
//!
//! Every result carries an `evidence_id` and a flat map of named values. The
//! model cites a value as `{evidence_id.name}` and never copies a figure or
//! an identifier; Layer B later checks each citation against the record kept
//! here and substitutes the value.
//!
//! The id is derived from the tool name and its canonical arguments, so the
//! same call always yields the same id and a retried tool activity rewrites
//! the same record instead of adding one. Records live in process memory,
//! keyed by the workflow run id the tool context carries, in the way
//! slice-fleet keeps its `FleetState`. They do not survive a restart: after
//! one, tool results replay from history without the handlers running, so
//! the records would be missing. That is accepted here and is finding 2.
//!
//! Two caps bound what a run can read, and the per-run cost bound relies on
//! them: at most `calls_per_run` calls get an answer (later calls get a
//! short refusal), and no answer exceeds `result_bytes`.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::{Arc, Mutex},
};

use odori::{Tool, ToolFailure, agents::tool::ToolContext};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::{
    facts::{
        Cell, FactRow, FactStore, NAMESPACE, PollRow, Question, RunRow, StoreKind, TABLES, Table,
        format_time, humanize, parse_time, timeline,
    },
    model::{CommitWait, WhoseTime},
};

/// What a run may read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolLimits {
    /// Calls that get an answer; later calls are refused.
    pub calls_per_run: u32,
    /// Ceiling on one answer's serialized size, far under the bridge's
    /// 256 KiB result limit.
    pub result_bytes: usize,
    /// Rows a table answer may carry before byte trimming.
    pub rows: usize,
}

impl Default for ToolLimits {
    fn default() -> Self {
        Self {
            calls_per_run: 12,
            result_bytes: 6000,
            rows: 25,
        }
    }
}

/// The text a refused call gets, and its size bound for the cost bound.
pub const REFUSAL: &str = "tool call limit reached; write the brief from the evidence you have";

/// What one tool call returned, as the model saw it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvidenceRecord {
    pub id: String,
    pub tool: String,
    pub args: Value,
    pub values: BTreeMap<String, Value>,
}

#[derive(Debug, Default)]
struct RunEvidence {
    records: BTreeMap<String, EvidenceRecord>,
    /// Invocation ids answered, so a retried activity is not counted twice.
    answered: BTreeSet<String>,
    refused: BTreeSet<String>,
}

/// The tools' shared state: the store under investigation and the evidence
/// records per run. Investigations run one at a time; the store is swapped
/// between them.
#[derive(Debug)]
pub struct Desk {
    store: Mutex<Option<Arc<dyn FactStore>>>,
    evidence: Mutex<HashMap<String, RunEvidence>>,
    limits: ToolLimits,
}

/// What a finished run read.
#[derive(Debug, Clone, Default)]
pub struct Gathered {
    pub records: BTreeMap<String, EvidenceRecord>,
    pub answered: u32,
    pub refused: u32,
}

impl Desk {
    pub fn new(limits: ToolLimits) -> Self {
        Self {
            store: Mutex::new(None),
            evidence: Mutex::new(HashMap::new()),
            limits,
        }
    }

    pub fn limits(&self) -> ToolLimits {
        self.limits
    }

    pub fn set_store(&self, store: Arc<dyn FactStore>) {
        *self.store.lock().expect("desk store lock") = Some(store);
    }

    fn store(&self) -> Result<Arc<dyn FactStore>, ToolFailure> {
        self.store
            .lock()
            .expect("desk store lock")
            .clone()
            .ok_or_else(|| ToolFailure::terminal("no facts are loaded"))
    }

    /// Remove and return what a run read.
    #[cfg(test)]
    pub fn take(&self, run_id: &str) -> Gathered {
        let run = self
            .evidence
            .lock()
            .expect("desk evidence lock")
            .remove(run_id)
            .unwrap_or_default();
        Self::gathered(run)
    }

    /// Remove and return what every run read, keyed by run id. Called
    /// between investigations so nothing one run read can leak into the
    /// next, including a run whose turn never reported its run id.
    pub fn drain(&self) -> BTreeMap<String, Gathered> {
        self.evidence
            .lock()
            .expect("desk evidence lock")
            .drain()
            .map(|(run_id, run)| (run_id, Self::gathered(run)))
            .collect()
    }

    fn gathered(run: RunEvidence) -> Gathered {
        Gathered {
            answered: u32::try_from(run.answered.len()).expect("call count fits u32"),
            refused: u32::try_from(run.refused.len()).expect("call count fits u32"),
            records: run.records,
        }
    }

    /// Admit a call, or refuse it once the run has used its calls.
    fn admit(&self, context: &ToolContext) -> Result<(), ToolFailure> {
        let mut evidence = self.evidence.lock().expect("desk evidence lock");
        let run = evidence.entry(context.run_id.clone()).or_default();
        if run.answered.contains(&context.invocation_id) {
            return Ok(());
        }
        let answered = u32::try_from(run.answered.len()).expect("call count fits u32");
        if answered >= self.limits.calls_per_run {
            run.refused.insert(context.invocation_id.clone());
            return Err(ToolFailure::terminal(REFUSAL));
        }
        run.answered.insert(context.invocation_id.clone());
        Ok(())
    }

    fn keep(&self, run_id: &str, record: EvidenceRecord) {
        self.evidence
            .lock()
            .expect("desk evidence lock")
            .entry(run_id.to_owned())
            .or_default()
            .records
            .insert(record.id.clone(), record);
    }
}

/// Serialize with object keys sorted at every depth, whatever map type
/// serde_json was built with.
fn canonical(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let fields: Vec<String> = keys
                .into_iter()
                .map(|key| format!("{}:{}", Value::String(key.clone()), canonical(&map[key])))
                .collect();
            format!("{{{}}}", fields.join(","))
        }
        Value::Array(items) => format!(
            "[{}]",
            items.iter().map(canonical).collect::<Vec<_>>().join(",")
        ),
        other => other.to_string(),
    }
}

/// `e` and six hex digits of FNV-1a over the tool name and canonical
/// arguments. Short, because the model copies it into placeholders.
pub fn evidence_id(tool: &str, args: &Value) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in tool
        .bytes()
        .chain(std::iter::once(0))
        .chain(canonical(args).bytes())
    {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("e{:06x}", hash & 0x00ff_ffff)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Style {
    /// Cells only, as SQL returned them.
    Raw,
    /// Cells, plus a readable duration beside every `*_seconds` column.
    Named,
}

/// A tool's answer before rendering.
#[derive(Debug, Default)]
struct Payload {
    values: BTreeMap<String, Value>,
    table: Option<(Table, Style)>,
    detail: Option<Value>,
}

fn cell_value(cell: &Cell) -> Value {
    match cell {
        Cell::Null => Value::Null,
        Cell::Int(value) => json!(value),
        Cell::Float(value) => json!(value),
        Cell::Text(text) => json!(text),
        Cell::Time(seconds) => json!(format_time(*seconds)),
    }
}

fn column_name(name: &str) -> String {
    name.chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() {
                character.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect()
}

fn render(
    id: &str,
    payload: &Payload,
    rows: usize,
    with_detail: bool,
) -> (BTreeMap<String, Value>, Value) {
    let mut values = payload.values.clone();
    if let Some((table, style)) = &payload.table {
        let shown = rows.min(table.rows.len());
        values.insert("row_count".to_owned(), json!(table.rows.len()));
        values.insert(
            "truncated".to_owned(),
            json!(table.truncated || shown < table.rows.len()),
        );
        for (index, row) in table.rows.iter().take(shown).enumerate() {
            for (column, cell) in table.columns.iter().zip(row) {
                let column = column_name(column);
                let name = format!("r{}_{column}", index + 1);
                if *style == Style::Named
                    && let (Some(base), Some(seconds)) =
                        (column.strip_suffix("_seconds"), cell.as_int())
                {
                    values.insert(format!("r{}_{base}", index + 1), json!(humanize(seconds)));
                }
                values.insert(name, cell_value(cell));
            }
        }
    }
    let mut body = Map::new();
    body.insert("evidence_id".to_owned(), json!(id));
    body.insert(
        "values".to_owned(),
        Value::Object(values.clone().into_iter().collect()),
    );
    if with_detail && let Some(detail) = &payload.detail {
        body.insert("detail".to_owned(), detail.clone());
    }
    (values, Value::Object(body))
}

fn size(value: &Value) -> usize {
    value.to_string().len()
}

/// Admit, answer within the byte cap, and record the evidence.
async fn answer<F>(
    desk: &Desk,
    context: &ToolContext,
    tool: &str,
    args: &Value,
    compute: F,
) -> Result<Value, ToolFailure>
where
    F: Future<Output = Result<Payload, ToolFailure>>,
{
    desk.admit(context)?;
    let payload = compute.await?;
    let id = evidence_id(tool, args);
    let limits = desk.limits();
    let mut rows = payload
        .table
        .as_ref()
        .map_or(0, |(table, _)| table.rows.len().min(limits.rows));
    let mut with_detail = true;
    let (values, body) = loop {
        let (values, body) = render(&id, &payload, rows, with_detail);
        if size(&body) <= limits.result_bytes {
            break (values, body);
        }
        if with_detail && payload.detail.is_some() {
            with_detail = false;
        } else if rows > 0 {
            rows /= 2;
        } else {
            return Err(ToolFailure::terminal(
                "the answer is too large even with no rows; ask a narrower question",
            ));
        }
    };
    desk.keep(
        &context.run_id,
        EvidenceRecord {
            id,
            tool: tool.to_owned(),
            args: args.clone(),
            values,
        },
    );
    Ok(body)
}

fn failure(error: impl std::fmt::Display) -> ToolFailure {
    ToolFailure::terminal(error.to_string())
}

fn text_arg<'a>(args: &'a Value, name: &str) -> Option<&'a str> {
    args.get(name).and_then(Value::as_str)
}

fn required_text<'a>(args: &'a Value, name: &str, question: &str) -> Result<&'a str, ToolFailure> {
    text_arg(args, name)
        .ok_or_else(|| ToolFailure::terminal(format!("{question} needs {name} as a string")))
}

fn required_time(args: &Value, name: &str, question: &str) -> Result<i64, ToolFailure> {
    let raw = required_text(args, name, question)?;
    parse_time(raw).ok_or_else(|| {
        ToolFailure::terminal(format!(
            "{name} must be a UTC time like 2026-11-02T09:00:00Z, not {raw:?}"
        ))
    })
}

/// The in-memory store's `query` arguments, read into a [`Question`].
fn named_question(args: &Value) -> Result<(Question, BTreeMap<String, Value>), ToolFailure> {
    let name = required_text(args, "question", "query")?;
    let mut echo = BTreeMap::new();
    let mut keep = |key: &str, value: Value| {
        echo.insert(key.to_owned(), value);
    };
    let question = match name {
        "late_runs_by_type" => Question::LateRunsByType,
        "types_without_expectation" => Question::TypesWithoutExpectation,
        "late_runs_of_type" => {
            let workflow_type = required_text(args, "workflow_type", name)?.to_owned();
            let limit = args.get("limit").and_then(Value::as_i64).unwrap_or(5);
            keep("workflow_type", json!(workflow_type));
            Question::LateRunsOfType {
                workflow_type,
                limit: Question::clamp_limit(limit),
            }
        }
        "waits_by_type" => {
            let workflow_type = required_text(args, "workflow_type", name)?.to_owned();
            keep("workflow_type", json!(workflow_type));
            Question::WaitsByType { workflow_type }
        }
        "retries_around" => {
            let workflow_type = required_text(args, "workflow_type", name)?.to_owned();
            let at = required_time(args, "at", name)?;
            let minutes = args
                .get("minutes")
                .and_then(Value::as_i64)
                .unwrap_or(60)
                .clamp(5, 240);
            keep("workflow_type", json!(workflow_type));
            keep("at", json!(format_time(at)));
            keep("window", json!(humanize(minutes * 60)));
            Question::RetriesAround {
                workflow_type,
                at,
                minutes,
            }
        }
        "polls_by_queue" => {
            let task_queue = required_text(args, "task_queue", name)?.to_owned();
            let from = required_time(args, "from", name)?;
            let to = required_time(args, "to", name)?;
            keep("task_queue", json!(task_queue));
            keep("from", json!(format_time(from)));
            keep("to", json!(format_time(to)));
            Question::PollsByQueue {
                task_queue,
                from,
                to,
            }
        }
        other => {
            return Err(ToolFailure::terminal(format!(
                "unknown question {other:?}; ask one of {}",
                Question::PUBLIC.join(", ")
            )));
        }
    };
    Ok((question, echo))
}

/// The `query` tool's input schema for a store kind.
fn query_schema(kind: StoreKind) -> Value {
    match kind {
        StoreKind::Sql => json!({
            "type": "object",
            "properties": {
                "sql": {"type": "string", "description": "One read-only SELECT statement."},
            },
            "required": ["sql"],
            "additionalProperties": false,
        }),
        StoreKind::Memory => json!({
            "type": "object",
            "properties": {
                "question": {"type": "string", "enum": Question::PUBLIC},
                "workflow_type": {"type": "string"},
                "task_queue": {"type": "string"},
                "at": {"type": "string", "description": "UTC time, e.g. 2026-11-02T09:00:00Z"},
                "from": {"type": "string", "description": "UTC time"},
                "to": {"type": "string", "description": "UTC time"},
                "minutes": {"type": "integer", "description": "retries_around window; default 60"},
                "limit": {"type": "integer", "description": "late_runs_of_type rows; at most 10"},
            },
            "required": ["question"],
            "additionalProperties": false,
        }),
    }
}

fn query_description(kind: StoreKind) -> String {
    match kind {
        StoreKind::Sql => {
            "Run one read-only SQL SELECT over the tables facts, runs, expectations, \
             deploys and polls (DataFusion dialect). Time columns are UTC timestamps; \
             to_unixtime(column) gives seconds. Writes, DDL and more than one statement are \
             rejected. At most 25 rows come back. Each row's columns come back as named values \
             r1_<column>, r2_<column>, and so on."
                .to_owned()
        }
        StoreKind::Memory => "Ask one named question about the facts. Questions: \
             late_runs_by_type (per type with an expectation: runs, late runs, worst elapsed); \
             types_without_expectation; \
             late_runs_of_type (workflow_type, limit: late runs, longest first); \
             waits_by_type (workflow_type: across its late runs, time per commit-level wait); \
             retries_around (workflow_type, at, minutes: activity failures in the window before \
             and after at); \
             polls_by_queue (task_queue, from, to: minutes with polls, minutes with none, \
             requests). Each row's columns come back as named values r1_<column>, \
             r2_<column>, and so on; a *_seconds column also comes back as a readable duration \
             without the suffix."
            .to_owned(),
    }
}

const CITE: &str = " Every answer has an evidence_id and named values; cite a value as \
     {evidence_id.name} and never copy a figure or identifier.";

fn describe_tables_tool(desk: Arc<Desk>) -> Tool {
    Tool::new(
        "describe_tables",
        format!(
            "Describe the tables: columns and what they mean, rows visible, the two waiting \
             lists, and the watermark through which facts are complete. Call this first.{CITE}"
        ),
        json!({"type": "object", "properties": {}, "additionalProperties": false}),
        move |context, args| {
            let desk = desk.clone();
            async move {
                let store = desk.store()?;
                answer(&desk, &context, "describe_tables", &args, async {
                    let counts = store.row_counts().await.map_err(failure)?;
                    let mut values = BTreeMap::from([
                        (
                            "watermark".to_owned(),
                            json!(format_time(store.watermark())),
                        ),
                        ("namespace".to_owned(), json!(NAMESPACE)),
                    ]);
                    for (table, rows) in counts {
                        values.insert(format!("{table}_rows"), json!(rows));
                    }
                    let tables: Vec<Value> = TABLES
                        .iter()
                        .map(|table| {
                            json!({
                                "table": table.name,
                                "meaning": table.meaning,
                                "columns": table.columns.iter().map(|column| {
                                    format!("{} ({}): {}", column.name, column.kind, column.meaning)
                                }).collect::<Vec<_>>(),
                            })
                        })
                        .collect();
                    let waiting_for: Map<String, Value> = CommitWait::ALL
                        .into_iter()
                        .map(|wait| (wait.as_str().to_owned(), json!(wait.meaning())))
                        .collect();
                    let whose_time: Map<String, Value> = WhoseTime::ALL
                        .into_iter()
                        .map(|whose| (whose.as_str().to_owned(), json!(whose.owner())))
                        .collect();
                    Ok(Payload {
                        values,
                        table: None,
                        detail: Some(json!({
                            "tables": tables,
                            "waiting_for": waiting_for,
                            "whose_time": whose_time,
                            "whose_time_rule": "run_timeline splits each work_to_start wait by \
                                minute against polls: polls arrived = work_to_be_handed_out, \
                                a row with 0 = a_worker_to_pick_up, no row = unknown.",
                        })),
                    })
                })
                .await
            }
        },
    )
}

fn query_tool(desk: Arc<Desk>, kind: StoreKind) -> Tool {
    Tool::new(
        "query",
        format!("{}{CITE}", query_description(kind)),
        query_schema(kind),
        move |context, args| {
            let desk = desk.clone();
            async move {
                let store = desk.store()?;
                answer(&desk, &context, "query", &args, async {
                    match kind {
                        StoreKind::Sql => {
                            let statement = required_text(&args, "sql", "query")?;
                            let table = store
                                .sql(statement, desk.limits().rows)
                                .await
                                .map_err(failure)?;
                            Ok(Payload {
                                values: BTreeMap::new(),
                                table: Some((table, Style::Raw)),
                                detail: None,
                            })
                        }
                        StoreKind::Memory => {
                            let (question, echo) = named_question(&args)?;
                            let table = store.ask(&question).await.map_err(failure)?;
                            Ok(Payload {
                                values: echo,
                                table: Some((table, Style::Named)),
                                detail: None,
                            })
                        }
                    }
                })
                .await
            }
        },
    )
}

/// Rows of a [`Question::RunFacts`] answer, back as fact rows.
fn fact_rows(run: &RunRow, table: &Table) -> Vec<FactRow> {
    (0..table.rows.len())
        .map(|row| {
            let text = |column: &str| {
                table
                    .cell(row, column)
                    .and_then(Cell::as_text)
                    .map(str::to_owned)
            };
            let int = |column: &str| table.cell(row, column).and_then(Cell::as_int);
            FactRow {
                namespace: run.namespace.clone(),
                workflow_type: run.workflow_type.clone(),
                run_id: run.run_id.clone(),
                seq: int("seq").unwrap_or_default(),
                at: int("at").unwrap_or_default(),
                kind: text("kind").unwrap_or_default(),
                waiting_for: text("waiting_for").as_deref().and_then(CommitWait::parse),
                task_queue: text("task_queue"),
                attempt: int("attempt"),
            }
        })
        .collect()
}

fn run_row(table: &Table) -> Option<RunRow> {
    let text = |column: &str| {
        table
            .cell(0, column)
            .and_then(Cell::as_text)
            .map(str::to_owned)
    };
    Some(RunRow {
        namespace: text("namespace")?,
        workflow_type: text("workflow_type")?,
        run_id: text("run_id")?,
        started_at: table.cell(0, "started_at")?.as_int()?,
        closed_at: table.cell(0, "closed_at").and_then(Cell::as_int),
        outcome: text("outcome"),
    })
}

/// The run's timeline, read through the store's named questions.
async fn read_timeline(
    store: &dyn FactStore,
    run_id: &str,
) -> Result<super::facts::Timeline, ToolFailure> {
    let run_table = store
        .ask(&Question::Run {
            run_id: run_id.to_owned(),
        })
        .await
        .map_err(failure)?;
    let run = run_row(&run_table)
        .ok_or_else(|| ToolFailure::terminal(format!("no run {run_id:?} up to the watermark")))?;
    let facts_table = store
        .ask(&Question::RunFacts {
            run_id: run_id.to_owned(),
        })
        .await
        .map_err(failure)?;
    let facts = fact_rows(&run, &facts_table);
    let end = run.closed_at.unwrap_or(store.watermark());
    let mut polls = Vec::new();
    for queue in super::facts::queues_of(&facts) {
        let table = store
            .ask(&Question::Polls {
                task_queue: queue.clone(),
                from: run.started_at.div_euclid(60) * 60,
                to: end + 60,
            })
            .await
            .map_err(failure)?;
        for row in 0..table.rows.len() {
            if let (Some(minute), Some(requests)) = (
                table.cell(row, "minute").and_then(Cell::as_int),
                table.cell(row, "poll_requests").and_then(Cell::as_int),
            ) {
                polls.push(PollRow {
                    namespace: run.namespace.clone(),
                    task_queue: queue.clone(),
                    minute,
                    poll_requests: requests,
                });
            }
        }
    }
    Ok(timeline(&run, &facts, &polls, store.watermark()))
}

/// Segments a timeline answer shows: the first few and the last ones.
const SHOWN_HEAD: usize = 4;
const SHOWN_TAIL: usize = 8;

fn run_timeline_tool(desk: Arc<Desk>) -> Tool {
    Tool::new(
        "run_timeline",
        format!(
            "One run's transitions in order, with how long each wait lasted and whose time it \
             was. Values: workflow_type, run_id, state, elapsed, and for each whose-time value \
             its duration, <value>_seconds and <value>_share; largest names the whose-time \
             value holding the most time. An open run is measured to the watermark.{CITE}"
        ),
        json!({
            "type": "object",
            "properties": {"run_id": {"type": "string"}},
            "required": ["run_id"],
            "additionalProperties": false,
        }),
        move |context, args| {
            let desk = desk.clone();
            async move {
                let store = desk.store()?;
                answer(&desk, &context, "run_timeline", &args, async {
                    let run_id = required_text(&args, "run_id", "run_timeline")?;
                    let line = read_timeline(store.as_ref(), run_id).await?;
                    let elapsed = line.elapsed();
                    let mut values = BTreeMap::from([
                        ("workflow_type".to_owned(), json!(line.run.workflow_type)),
                        ("run_id".to_owned(), json!(line.run.run_id)),
                        ("namespace".to_owned(), json!(line.run.namespace)),
                        (
                            "started_at".to_owned(),
                            json!(format_time(line.run.started_at)),
                        ),
                        (
                            "state".to_owned(),
                            json!(if line.open { "open" } else { "closed" }),
                        ),
                        ("elapsed".to_owned(), json!(humanize(elapsed))),
                        ("elapsed_seconds".to_owned(), json!(elapsed)),
                    ]);
                    for (whose, seconds) in &line.totals {
                        let name = whose.as_str();
                        let share = if elapsed > 0 {
                            seconds * 100 / elapsed
                        } else {
                            0
                        };
                        values.insert(name.to_owned(), json!(humanize(*seconds)));
                        values.insert(format!("{name}_seconds"), json!(seconds));
                        values.insert(format!("{name}_share"), json!(format!("{share}%")));
                    }
                    if let Some(largest) = line.largest() {
                        values.insert("largest".to_owned(), json!(largest.as_str()));
                        values.insert("largest_owner".to_owned(), json!(largest.owner()));
                    }
                    if let Some(queue) = line
                        .segments
                        .iter()
                        .rev()
                        .find_map(|segment| segment.task_queue.clone())
                    {
                        values.insert("task_queue".to_owned(), json!(queue));
                    }
                    let count = line.segments.len();
                    let shown: Vec<Value> = line
                        .segments
                        .iter()
                        .enumerate()
                        .filter(|(index, _)| *index < SHOWN_HEAD || *index + SHOWN_TAIL >= count)
                        .map(|(_, segment)| {
                            json!({
                                "seq": segment.seq,
                                "at": format_time(segment.at),
                                "kind": segment.kind,
                                "attempt": segment.attempt,
                                "waiting_for": segment.waiting_for.map(CommitWait::as_str),
                                "lasted": humanize(segment.until - segment.at),
                                "whose_time": segment.split.iter().map(|(whose, seconds)| {
                                    (whose.as_str().to_owned(), json!(humanize(*seconds)))
                                }).collect::<Map<String, Value>>(),
                            })
                        })
                        .collect();
                    Ok(Payload {
                        values,
                        table: None,
                        detail: Some(json!({
                            "transitions": count,
                            "omitted": count.saturating_sub(SHOWN_HEAD + SHOWN_TAIL),
                            "segments": shown,
                        })),
                    })
                })
                .await
            }
        },
    )
}

fn deploys_tool(desk: Arc<Desk>) -> Tool {
    Tool::new(
        "deploys",
        format!(
            "Deploys of Tokeira and of the application from `from` up to `to` (default: the \
             watermark), oldest first. Each row comes back as r1_at, r1_service, r1_version, \
             r1_owner, and so on.{CITE}"
        ),
        json!({
            "type": "object",
            "properties": {
                "from": {"type": "string", "description": "UTC time"},
                "to": {"type": "string", "description": "UTC time; default the watermark"},
            },
            "required": ["from"],
            "additionalProperties": false,
        }),
        move |context, args| {
            let desk = desk.clone();
            async move {
                let store = desk.store()?;
                answer(&desk, &context, "deploys", &args, async {
                    let from = required_time(&args, "from", "deploys")?;
                    let watermark = store.watermark();
                    let to = match text_arg(&args, "to") {
                        Some(_) => required_time(&args, "to", "deploys")?.min(watermark + 1),
                        None => watermark + 1,
                    };
                    let table = store
                        .ask(&Question::Deploys { from, to })
                        .await
                        .map_err(failure)?;
                    Ok(Payload {
                        values: BTreeMap::from([("from".to_owned(), json!(format_time(from)))]),
                        table: Some((table, Style::Raw)),
                        detail: None,
                    })
                })
                .await
            }
        },
    )
}

/// The four tools, bound to the desk. `kind` picks `query`'s shape.
pub fn tools(desk: Arc<Desk>, kind: StoreKind) -> Vec<Tool> {
    vec![
        describe_tables_tool(desk.clone()),
        query_tool(desk.clone(), kind),
        run_timeline_tool(desk.clone()),
        deploys_tool(desk),
    ]
}

#[cfg(test)]
mod tests {
    use super::{
        super::{cases, facts::MemoryStore},
        *,
    };

    // `ToolContext` is non-exhaustive and has no constructor; its serde
    // form is public.
    fn context(run: &str, invocation: &str) -> ToolContext {
        serde_json::from_value(json!({
            "run_id": run,
            "turn": 0,
            "attempt": 1,
            "invocation_id": invocation,
        }))
        .expect("tool context")
    }

    fn desk_for(case: u8) -> Arc<Desk> {
        let desk = Arc::new(Desk::new(ToolLimits::default()));
        desk.set_store(Arc::new(MemoryStore::new(&cases::facts(case))));
        desk
    }

    fn tool(desk: &Arc<Desk>, name: &str) -> Tool {
        tools(desk.clone(), StoreKind::Memory)
            .into_iter()
            .find(|tool| tool.name() == name)
            .unwrap()
    }

    #[test]
    fn the_same_call_always_gets_the_same_id() {
        let first = evidence_id("query", &json!({"question": "x", "workflow_type": "T"}));
        let reordered = evidence_id("query", &json!({"workflow_type": "T", "question": "x"}));
        assert_eq!(first, reordered);
        assert_ne!(first, evidence_id("query", &json!({"question": "y"})));
        assert_eq!(first.len(), 7);
        assert!(first.starts_with('e'));
    }

    #[tokio::test]
    async fn a_retried_call_keeps_one_record_and_one_count() {
        let desk = desk_for(2);
        let describe = tool(&desk, "describe_tables");
        let first = describe
            .invoke(context("run-a", "call-1"), json!({}))
            .await
            .unwrap();
        let again = describe
            .invoke(context("run-a", "call-1"), json!({}))
            .await
            .unwrap();
        assert_eq!(first, again);
        let gathered = desk.take("run-a");
        assert_eq!(gathered.records.len(), 1);
        assert_eq!(gathered.answered, 1);
    }

    #[tokio::test]
    async fn calls_past_the_cap_are_refused_and_counted() {
        let desk = Arc::new(Desk::new(ToolLimits {
            calls_per_run: 2,
            ..ToolLimits::default()
        }));
        desk.set_store(Arc::new(MemoryStore::new(&cases::facts(5))));
        let describe = tool(&desk, "describe_tables");
        for call in ["a", "b"] {
            describe
                .invoke(context("run-b", call), json!({}))
                .await
                .unwrap();
        }
        let refused = describe
            .invoke(context("run-b", "c"), json!({}))
            .await
            .unwrap_err();
        assert_eq!(refused.message, REFUSAL);
        let gathered = desk.take("run-b");
        assert_eq!((gathered.answered, gathered.refused), (2, 1));
    }

    #[tokio::test]
    async fn every_answer_fits_the_byte_cap() {
        let desk = desk_for(1);
        let limit = desk.limits().result_bytes;
        let describe = tool(&desk, "describe_tables")
            .invoke(context("run-c", "1"), json!({}))
            .await
            .unwrap();
        assert!(
            size(&describe) <= limit,
            "describe_tables is {} bytes",
            size(&describe)
        );
        let late = tool(&desk, "query")
            .invoke(
                context("run-c", "2"),
                json!({"question": "late_runs_of_type", "workflow_type": "OrderFulfilment", "limit": 10}),
            )
            .await
            .unwrap();
        assert!(size(&late) <= limit);
        let run_id = late["values"]["r1_run_id"].as_str().unwrap().to_owned();
        let line = tool(&desk, "run_timeline")
            .invoke(context("run-c", "3"), json!({"run_id": run_id}))
            .await
            .unwrap();
        assert!(
            size(&line) <= limit,
            "run_timeline is {} bytes",
            size(&line)
        );
        assert_eq!(line["values"]["largest"], json!("a_retry_to_start"));
    }

    #[tokio::test]
    async fn the_deploys_tool_stops_at_the_watermark() {
        let desk = desk_for(1);
        let answer = tool(&desk, "deploys")
            .invoke(
                context("run-d", "1"),
                json!({"from": "2026-11-01T00:00:00Z", "to": "2026-11-03T00:00:00Z"}),
            )
            .await
            .unwrap();
        assert_eq!(answer["values"]["row_count"], json!(3));
        assert!(
            !answer.to_string().contains("v1.4.3"),
            "the deploy after the watermark is hidden"
        );
    }
}

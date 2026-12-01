//! Facts as the real capture would write them, the [`FactStore`] trait the
//! tools read through, the in-memory store, and the run timeline.
//!
//! Every store shows the same rows through the same watermark cut
//! ([`Facts::cut`]): nothing after the watermark exists, and a run that
//! closes after it reads as open. The in-memory store answers a fixed set of
//! named [`Question`]s; the DataFusion store (outside `scenario/`) answers the
//! same questions in SQL and also free SQL. The parity tests hold the two to
//! identical [`Table`]s.
//!
//! The timeline ([`timeline`]) is the one place whose time a wait was gets
//! decided. A `work_to_start` wait is split minute by minute against poll
//! telemetry: polls arrived means the work waited to be handed out
//! (Tokeira's time), a row showing none means it waited for a worker, and no
//! row means nobody knows.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use super::model::{CommitWait, WhoseTime};

/// The one namespace every case's facts live in.
pub const NAMESPACE: &str = "shop";

/// One transition of one run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FactRow {
    pub namespace: String,
    pub workflow_type: String,
    pub run_id: String,
    /// Rises by one within a run.
    pub seq: i64,
    /// Unix seconds.
    pub at: i64,
    pub kind: String,
    /// What the run waits for after this transition; `None` once it closes.
    pub waiting_for: Option<CommitWait>,
    /// Set when the run waits for work to start, so polls can be joined.
    pub task_queue: Option<String>,
    /// The activity attempt, on activity transitions.
    pub attempt: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunRow {
    pub namespace: String,
    pub workflow_type: String,
    pub run_id: String,
    pub started_at: i64,
    pub closed_at: Option<i64>,
    pub outcome: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExpectationRow {
    pub namespace: String,
    pub workflow_type: String,
    pub complete_within_seconds: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeployRow {
    pub at: i64,
    pub service: String,
    pub version: String,
    /// `tokeira` or `application`.
    pub owner: String,
}

/// Worker poll requests that arrived on one task queue in one minute.
/// A row with zero means none arrived; a missing row means unknown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PollRow {
    pub namespace: String,
    pub task_queue: String,
    /// The minute's first second, in unix seconds.
    pub minute: i64,
    pub poll_requests: i64,
}

/// One case's facts, and the time through which they are complete.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Facts {
    pub facts: Vec<FactRow>,
    pub runs: Vec<RunRow>,
    pub expectations: Vec<ExpectationRow>,
    pub deploys: Vec<DeployRow>,
    pub polls: Vec<PollRow>,
    /// Unix seconds, on a whole minute.
    pub watermark: i64,
}

impl Facts {
    /// The task queues each workflow type's runs waited on to start. Polls
    /// are keyed by task queue, not workflow type, so this is how Layer B
    /// tells which type a poll record is about.
    pub fn queues_by_type(&self) -> BTreeMap<String, BTreeSet<String>> {
        let mut queues: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for fact in &self.facts {
            if let Some(queue) = &fact.task_queue {
                queues
                    .entry(fact.workflow_type.clone())
                    .or_default()
                    .insert(queue.clone());
            }
        }
        queues
    }

    /// The rows a reader may see. Facts, deploys and polls after the
    /// watermark are absent; a poll minute counts only once it is complete;
    /// a run that started after it is absent, and one that closed after it
    /// reads as open.
    pub fn cut(&self) -> Self {
        let watermark = self.watermark;
        Self {
            facts: self
                .facts
                .iter()
                .filter(|fact| fact.at <= watermark)
                .cloned()
                .collect(),
            runs: self
                .runs
                .iter()
                .filter(|run| run.started_at <= watermark)
                .map(|run| {
                    let closed = run.closed_at.filter(|closed| *closed <= watermark);
                    RunRow {
                        closed_at: closed,
                        outcome: closed.and(run.outcome.clone()),
                        ..run.clone()
                    }
                })
                .collect(),
            expectations: self.expectations.clone(),
            deploys: self
                .deploys
                .iter()
                .filter(|deploy| deploy.at <= watermark)
                .cloned()
                .collect(),
            polls: self
                .polls
                .iter()
                .filter(|poll| poll.minute + 60 <= watermark)
                .cloned()
                .collect(),
            watermark,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ColumnDoc {
    pub name: &'static str,
    pub kind: &'static str,
    pub meaning: &'static str,
}

#[derive(Debug, Clone, Copy)]
pub struct TableDoc {
    pub name: &'static str,
    pub meaning: &'static str,
    pub columns: &'static [ColumnDoc],
}

const fn column(name: &'static str, kind: &'static str, meaning: &'static str) -> ColumnDoc {
    ColumnDoc {
        name,
        kind,
        meaning,
    }
}

/// The five tables, as `describe_tables` explains them.
pub const TABLES: [TableDoc; 5] = [
    TableDoc {
        name: "facts",
        meaning: "One row per committed transition of a workflow run.",
        columns: &[
            column("namespace", "text", "the namespace"),
            column("workflow_type", "text", "the workflow type"),
            column("run_id", "text", "the run"),
            column("seq", "integer", "rises by one within a run"),
            column("at", "timestamp (UTC)", "when the transition committed"),
            column("kind", "text", "what happened"),
            column(
                "waiting_for",
                "text",
                "what the run waits for after this transition, as the commit knows it; null once closed",
            ),
            column(
                "task_queue",
                "text",
                "set when the run waits for work to start",
            ),
            column(
                "attempt",
                "integer",
                "the activity attempt, on activity transitions",
            ),
        ],
    },
    TableDoc {
        name: "runs",
        meaning: "One row per workflow run.",
        columns: &[
            column("namespace", "text", "the namespace"),
            column("workflow_type", "text", "the workflow type"),
            column("run_id", "text", "the run"),
            column("started_at", "timestamp (UTC)", "when the run started"),
            column(
                "closed_at",
                "timestamp (UTC)",
                "when the run closed; null while it is open",
            ),
            column("outcome", "text", "how it closed; null while it is open"),
        ],
    },
    TableDoc {
        name: "expectations",
        meaning: "How soon a workflow type should complete. Some types have no row and cannot be judged late.",
        columns: &[
            column("namespace", "text", "the namespace"),
            column("workflow_type", "text", "the workflow type"),
            column(
                "complete_within_seconds",
                "integer",
                "a run taking longer than this is late",
            ),
        ],
    },
    TableDoc {
        name: "deploys",
        meaning: "Deploys of Tokeira and of the application. Empty when deploy capture is not running.",
        columns: &[
            column("at", "timestamp (UTC)", "when the deploy finished"),
            column("service", "text", "what was deployed"),
            column("version", "text", "the version deployed"),
            column("owner", "text", "tokeira or application"),
        ],
    },
    TableDoc {
        name: "polls",
        meaning: "Worker poll requests that arrived, per task queue and minute. Telemetry with gaps: a row with 0 means none arrived; a missing row means unknown.",
        columns: &[
            column("namespace", "text", "the namespace"),
            column("task_queue", "text", "the task queue"),
            column("minute", "timestamp (UTC)", "the minute's first second"),
            column("poll_requests", "integer", "poll requests that arrived"),
        ],
    },
];

/// The questions both stores answer. The first six are what the in-memory
/// store's `query` tool offers; the rest serve `run_timeline` and
/// `deploys`. Times are unix seconds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Question {
    /// Per workflow type with an expectation: runs, late runs, worst elapsed.
    LateRunsByType,
    /// Workflow types that have runs and no expectation.
    TypesWithoutExpectation,
    /// The late runs of one type, longest first.
    LateRunsOfType {
        workflow_type: String,
        limit: i64,
    },
    /// Across one type's late runs, seconds spent per commit-level wait.
    WaitsByType {
        workflow_type: String,
    },
    /// Activity failures of one type in the window before and after `at`.
    RetriesAround {
        workflow_type: String,
        at: i64,
        minutes: i64,
    },
    /// Poll telemetry for one task queue over `[from, to)`.
    PollsByQueue {
        task_queue: String,
        from: i64,
        to: i64,
    },
    Run {
        run_id: String,
    },
    RunFacts {
        run_id: String,
    },
    Polls {
        task_queue: String,
        from: i64,
        to: i64,
    },
    Deploys {
        from: i64,
        to: i64,
    },
}

impl Question {
    /// The names the in-memory `query` tool accepts.
    pub const PUBLIC: [&'static str; 6] = [
        "late_runs_by_type",
        "types_without_expectation",
        "late_runs_of_type",
        "waits_by_type",
        "retries_around",
        "polls_by_queue",
    ];

    /// The row cap `late_runs_of_type` honours, whatever the caller asked.
    pub fn clamp_limit(limit: i64) -> i64 {
        limit.clamp(1, 10)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub enum Cell {
    Null,
    Int(i64),
    Float(f64),
    Text(String),
    /// Unix seconds.
    Time(i64),
}

impl Cell {
    pub fn as_int(&self) -> Option<i64> {
        match self {
            Self::Int(value) | Self::Time(value) => Some(*value),
            _ => None,
        }
    }

    pub fn as_text(&self) -> Option<&str> {
        match self {
            Self::Text(text) => Some(text),
            _ => None,
        }
    }
}

/// A store's answer: named columns and rows of cells.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Table {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Cell>>,
    /// More rows existed than the cap allowed.
    pub truncated: bool,
}

impl Table {
    pub fn new(columns: &[&str], rows: Vec<Vec<Cell>>) -> Self {
        Self {
            columns: columns.iter().map(|name| (*name).to_owned()).collect(),
            rows,
            truncated: false,
        }
    }

    pub fn cell(&self, row: usize, column: &str) -> Option<&Cell> {
        let index = self.columns.iter().position(|name| name == column)?;
        self.rows.get(row)?.get(index)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreKind {
    /// Named questions only.
    Memory,
    /// Named questions and free SQL.
    Sql,
}

impl StoreKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Memory => "memory",
            Self::Sql => "datafusion",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreError(pub String);

impl fmt::Display for StoreError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for StoreError {}

/// What the tools read through. Every method sees only rows through the
/// watermark cut.
#[async_trait]
pub trait FactStore: fmt::Debug + Send + Sync {
    fn kind(&self) -> StoreKind;

    fn watermark(&self) -> i64;

    /// Rows visible per table.
    async fn row_counts(&self) -> Result<BTreeMap<String, i64>, StoreError>;

    async fn ask(&self, question: &Question) -> Result<Table, StoreError>;

    /// One read-only SQL statement, at most `row_cap` rows. The in-memory
    /// store has no SQL and says so.
    async fn sql(&self, statement: &str, row_cap: usize) -> Result<Table, StoreError>;
}

/// The facts held in process memory, already cut at the watermark.
#[derive(Debug, Clone)]
pub struct MemoryStore {
    seen: Facts,
}

impl MemoryStore {
    pub fn new(facts: &Facts) -> Self {
        Self { seen: facts.cut() }
    }

    fn expectation(&self, run: &RunRow) -> Option<i64> {
        self.seen
            .expectations
            .iter()
            .find(|row| row.namespace == run.namespace && row.workflow_type == run.workflow_type)
            .map(|row| row.complete_within_seconds)
    }

    fn elapsed(&self, run: &RunRow) -> i64 {
        run.closed_at.unwrap_or(self.seen.watermark) - run.started_at
    }

    fn late_runs_of(&self, workflow_type: &str) -> Vec<&RunRow> {
        self.seen
            .runs
            .iter()
            .filter(|run| run.workflow_type == workflow_type)
            .filter(|run| {
                self.expectation(run)
                    .is_some_and(|expected| self.elapsed(run) > expected)
            })
            .collect()
    }

    fn facts_of<'a>(&'a self, run_id: &'a str) -> impl Iterator<Item = &'a FactRow> + 'a {
        self.seen
            .facts
            .iter()
            .filter(move |fact| fact.run_id == run_id)
    }
}

fn text(value: &str) -> Cell {
    Cell::Text(value.to_owned())
}

fn optional_text(value: Option<&str>) -> Cell {
    value.map_or(Cell::Null, text)
}

#[async_trait]
impl FactStore for MemoryStore {
    fn kind(&self) -> StoreKind {
        StoreKind::Memory
    }

    fn watermark(&self) -> i64 {
        self.seen.watermark
    }

    async fn row_counts(&self) -> Result<BTreeMap<String, i64>, StoreError> {
        let count = |rows: usize| i64::try_from(rows).expect("row count fits i64");
        Ok(BTreeMap::from([
            ("facts".to_owned(), count(self.seen.facts.len())),
            ("runs".to_owned(), count(self.seen.runs.len())),
            (
                "expectations".to_owned(),
                count(self.seen.expectations.len()),
            ),
            ("deploys".to_owned(), count(self.seen.deploys.len())),
            ("polls".to_owned(), count(self.seen.polls.len())),
        ]))
    }

    async fn ask(&self, question: &Question) -> Result<Table, StoreError> {
        let seen = &self.seen;
        Ok(match question {
            Question::LateRunsByType => {
                let mut by_type: BTreeMap<&str, (i64, i64, i64, i64)> = BTreeMap::new();
                for run in &seen.runs {
                    let Some(expected) = self.expectation(run) else {
                        continue;
                    };
                    let elapsed = self.elapsed(run);
                    let entry = by_type.entry(run.workflow_type.as_str()).or_insert((
                        expected,
                        0,
                        0,
                        i64::MIN,
                    ));
                    entry.1 += 1;
                    entry.2 += i64::from(elapsed > expected);
                    entry.3 = entry.3.max(elapsed);
                }
                let mut rows: Vec<_> = by_type.into_iter().collect();
                rows.sort_by(|left, right| right.1.2.cmp(&left.1.2).then(left.0.cmp(right.0)));
                Table::new(
                    &[
                        "workflow_type",
                        "expected_seconds",
                        "runs",
                        "late_runs",
                        "worst_elapsed_seconds",
                    ],
                    rows.into_iter()
                        .map(|(workflow_type, (expected, runs, late, worst))| {
                            vec![
                                text(workflow_type),
                                Cell::Int(expected),
                                Cell::Int(runs),
                                Cell::Int(late),
                                Cell::Int(worst),
                            ]
                        })
                        .collect(),
                )
            }
            Question::TypesWithoutExpectation => {
                let mut by_type: BTreeMap<&str, i64> = BTreeMap::new();
                for run in seen
                    .runs
                    .iter()
                    .filter(|run| self.expectation(run).is_none())
                {
                    *by_type.entry(run.workflow_type.as_str()).or_default() += 1;
                }
                Table::new(
                    &["workflow_type", "runs"],
                    by_type
                        .into_iter()
                        .map(|(workflow_type, runs)| vec![text(workflow_type), Cell::Int(runs)])
                        .collect(),
                )
            }
            Question::LateRunsOfType {
                workflow_type,
                limit,
            } => {
                let mut late: Vec<(&RunRow, i64)> = self
                    .late_runs_of(workflow_type)
                    .into_iter()
                    .map(|run| (run, self.elapsed(run)))
                    .collect();
                late.sort_by(|left, right| {
                    right
                        .1
                        .cmp(&left.1)
                        .then(left.0.run_id.cmp(&right.0.run_id))
                });
                let limit = usize::try_from(Question::clamp_limit(*limit)).expect("small limit");
                Table::new(
                    &["run_id", "started_at", "elapsed_seconds", "state"],
                    late.into_iter()
                        .take(limit)
                        .map(|(run, elapsed)| {
                            vec![
                                text(&run.run_id),
                                Cell::Time(run.started_at),
                                Cell::Int(elapsed),
                                text(if run.closed_at.is_some() {
                                    "closed"
                                } else {
                                    "open"
                                }),
                            ]
                        })
                        .collect(),
                )
            }
            Question::WaitsByType { workflow_type } => {
                let mut by_wait: BTreeMap<CommitWait, i64> = BTreeMap::new();
                for run in self.late_runs_of(workflow_type) {
                    let mut facts: Vec<&FactRow> = self.facts_of(&run.run_id).collect();
                    facts.sort_by_key(|fact| fact.seq);
                    let end = run.closed_at.unwrap_or(seen.watermark);
                    for (index, fact) in facts.iter().enumerate() {
                        let Some(wait) = fact.waiting_for else {
                            continue;
                        };
                        let until = facts.get(index + 1).map_or(end, |next| next.at);
                        *by_wait.entry(wait).or_default() += until - fact.at;
                    }
                }
                let mut rows: Vec<_> = by_wait.into_iter().collect();
                rows.sort_by(|left, right| {
                    right
                        .1
                        .cmp(&left.1)
                        .then(left.0.as_str().cmp(right.0.as_str()))
                });
                Table::new(
                    &["waiting_for", "seconds"],
                    rows.into_iter()
                        .map(|(wait, seconds)| vec![text(wait.as_str()), Cell::Int(seconds)])
                        .collect(),
                )
            }
            Question::RetriesAround {
                workflow_type,
                at,
                minutes,
            } => {
                let span = minutes * 60;
                let failures = || {
                    seen.facts.iter().filter(|fact| {
                        fact.workflow_type == *workflow_type && fact.kind == "activity_failed"
                    })
                };
                let before = failures()
                    .filter(|fact| fact.at >= at - span && fact.at < *at)
                    .count();
                let after = failures()
                    .filter(|fact| fact.at >= *at && fact.at < at + span)
                    .count();
                Table::new(
                    &["before", "after"],
                    vec![vec![
                        Cell::Int(i64::try_from(before).expect("count fits i64")),
                        Cell::Int(i64::try_from(after).expect("count fits i64")),
                    ]],
                )
            }
            Question::PollsByQueue {
                task_queue,
                from,
                to,
            } => {
                let rows: Vec<&PollRow> = seen
                    .polls
                    .iter()
                    .filter(|poll| {
                        poll.task_queue == *task_queue && poll.minute >= *from && poll.minute < *to
                    })
                    .collect();
                let with_polls = rows.iter().filter(|poll| poll.poll_requests > 0).count();
                let with_zero = rows.iter().filter(|poll| poll.poll_requests == 0).count();
                let requests: i64 = rows.iter().map(|poll| poll.poll_requests).sum();
                Table::new(
                    &["minutes_with_polls", "minutes_with_zero", "poll_requests"],
                    vec![vec![
                        Cell::Int(i64::try_from(with_polls).expect("count fits i64")),
                        Cell::Int(i64::try_from(with_zero).expect("count fits i64")),
                        Cell::Int(requests),
                    ]],
                )
            }
            Question::Run { run_id } => Table::new(
                &[
                    "namespace",
                    "workflow_type",
                    "run_id",
                    "started_at",
                    "closed_at",
                    "outcome",
                ],
                seen.runs
                    .iter()
                    .filter(|run| run.run_id == *run_id)
                    .map(|run| {
                        vec![
                            text(&run.namespace),
                            text(&run.workflow_type),
                            text(&run.run_id),
                            Cell::Time(run.started_at),
                            run.closed_at.map_or(Cell::Null, Cell::Time),
                            optional_text(run.outcome.as_deref()),
                        ]
                    })
                    .collect(),
            ),
            Question::RunFacts { run_id } => {
                let mut facts: Vec<&FactRow> = self.facts_of(run_id).collect();
                facts.sort_by_key(|fact| fact.seq);
                Table::new(
                    &["seq", "at", "kind", "waiting_for", "task_queue", "attempt"],
                    facts
                        .into_iter()
                        .map(|fact| {
                            vec![
                                Cell::Int(fact.seq),
                                Cell::Time(fact.at),
                                text(&fact.kind),
                                optional_text(fact.waiting_for.map(CommitWait::as_str)),
                                optional_text(fact.task_queue.as_deref()),
                                fact.attempt.map_or(Cell::Null, Cell::Int),
                            ]
                        })
                        .collect(),
                )
            }
            Question::Polls {
                task_queue,
                from,
                to,
            } => Table::new(
                &["minute", "poll_requests"],
                seen.polls
                    .iter()
                    .filter(|poll| {
                        poll.task_queue == *task_queue && poll.minute >= *from && poll.minute < *to
                    })
                    .map(|poll| vec![Cell::Time(poll.minute), Cell::Int(poll.poll_requests)])
                    .collect(),
            ),
            Question::Deploys { from, to } => {
                let mut deploys: Vec<&DeployRow> = seen
                    .deploys
                    .iter()
                    .filter(|deploy| deploy.at >= *from && deploy.at < *to)
                    .collect();
                deploys.sort_by(|left, right| {
                    left.at
                        .cmp(&right.at)
                        .then(left.service.cmp(&right.service))
                });
                Table::new(
                    &["at", "service", "version", "owner"],
                    deploys
                        .into_iter()
                        .map(|deploy| {
                            vec![
                                Cell::Time(deploy.at),
                                text(&deploy.service),
                                text(&deploy.version),
                                text(&deploy.owner),
                            ]
                        })
                        .collect(),
                )
            }
        })
    }

    async fn sql(&self, _statement: &str, _row_cap: usize) -> Result<Table, StoreError> {
        Err(StoreError(
            "the in-memory store answers named questions only; it has no SQL".to_owned(),
        ))
    }
}

/// One wait in a run's timeline: from a transition to the next one, or to
/// the run's end.
#[derive(Debug, Clone, PartialEq)]
pub struct Segment {
    pub seq: i64,
    pub at: i64,
    pub kind: String,
    pub attempt: Option<i64>,
    pub waiting_for: Option<CommitWait>,
    pub task_queue: Option<String>,
    pub until: i64,
    /// Seconds per whose-time value. Sums to `until - at` when the run waits.
    pub split: BTreeMap<WhoseTime, i64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Timeline {
    pub run: RunRow,
    /// Open at the watermark; the timeline then ends there.
    pub open: bool,
    pub end: i64,
    pub segments: Vec<Segment>,
    pub totals: BTreeMap<WhoseTime, i64>,
}

impl Timeline {
    pub fn elapsed(&self) -> i64 {
        self.end - self.run.started_at
    }

    /// The whose-time value holding the most seconds; ties go to the one
    /// listed first in [`WhoseTime::ALL`].
    pub fn largest(&self) -> Option<WhoseTime> {
        WhoseTime::ALL
            .into_iter()
            .filter_map(|whose| self.totals.get(&whose).map(|seconds| (whose, *seconds)))
            .filter(|(_, seconds)| *seconds > 0)
            .fold(
                None,
                |best: Option<(WhoseTime, i64)>, (whose, seconds)| match best {
                    Some((_, most)) if most >= seconds => best,
                    _ => Some((whose, seconds)),
                },
            )
            .map(|(whose, _)| whose)
    }
}

/// Build one run's timeline from its facts and the poll rows of its
/// namespace, all already cut at the watermark.
pub fn timeline(run: &RunRow, facts: &[FactRow], polls: &[PollRow], watermark: i64) -> Timeline {
    let mut ordered: Vec<&FactRow> = facts
        .iter()
        .filter(|fact| fact.run_id == run.run_id)
        .collect();
    ordered.sort_by_key(|fact| fact.seq);
    let open = run.closed_at.is_none();
    let end = run.closed_at.unwrap_or(watermark);
    let polled: BTreeMap<(&str, i64), i64> = polls
        .iter()
        .map(|poll| ((poll.task_queue.as_str(), poll.minute), poll.poll_requests))
        .collect();
    let mut totals: BTreeMap<WhoseTime, i64> = BTreeMap::new();
    let mut segments = Vec::with_capacity(ordered.len());
    for (index, fact) in ordered.iter().enumerate() {
        let until = ordered.get(index + 1).map_or(end, |next| next.at);
        let mut split: BTreeMap<WhoseTime, i64> = BTreeMap::new();
        if let Some(wait) = fact.waiting_for {
            match WhoseTime::of_settled(wait) {
                Some(whose) => *split.entry(whose).or_default() += until - fact.at,
                None => {
                    // `work_to_start`: the commit cannot say whether a worker
                    // was asking. Only the poll row for that queue and minute
                    // can, so the wait is split at minute boundaries.
                    let mut moment = fact.at;
                    while moment < until {
                        let minute = moment.div_euclid(60) * 60;
                        let next = (minute + 60).min(until);
                        let whose = match fact
                            .task_queue
                            .as_deref()
                            .and_then(|queue| polled.get(&(queue, minute)))
                        {
                            Some(requests) if *requests > 0 => WhoseTime::WorkToBeHandedOut,
                            Some(_) => WhoseTime::AWorkerToPickUp,
                            None => WhoseTime::Unknown,
                        };
                        *split.entry(whose).or_default() += next - moment;
                        moment = next;
                    }
                }
            }
        }
        for (whose, seconds) in &split {
            *totals.entry(*whose).or_default() += seconds;
        }
        segments.push(Segment {
            seq: fact.seq,
            at: fact.at,
            kind: fact.kind.clone(),
            attempt: fact.attempt,
            waiting_for: fact.waiting_for,
            task_queue: fact.task_queue.clone(),
            until,
            split,
        });
    }
    Timeline {
        run: run.clone(),
        open,
        end,
        segments,
        totals,
    }
}

/// Days since 1970-01-01 for a proleptic Gregorian date (H. Hinnant's
/// `days_from_civil`).
pub fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let month_index = (month + 9) % 12;
    let day_of_year = (153 * month_index + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

/// `2026-11-02T09:00:00Z`.
pub fn format_time(seconds: i64) -> String {
    let (year, month, day) = civil_from_days(seconds.div_euclid(86_400));
    let in_day = seconds.rem_euclid(86_400);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        in_day / 3600,
        in_day % 3600 / 60,
        in_day % 60
    )
}

/// Parse `YYYY-MM-DDTHH:MM:SS`, with an optional `Z` and either `T` or a
/// space between date and time. Times are UTC.
pub fn parse_time(text: &str) -> Option<i64> {
    let text = text.trim().trim_end_matches('Z');
    let (date, time) = text.split_once(['T', ' '])?;
    let mut date = date.split('-').map(str::parse::<i64>);
    let (year, month, day) = (date.next()?.ok()?, date.next()?.ok()?, date.next()?.ok()?);
    let mut time = time.split(':').map(str::parse::<i64>);
    let (hour, minute) = (time.next()?.ok()?, time.next()?.ok()?);
    let second = time.next().transpose().ok()?.unwrap_or(0);
    let valid = (1..=12).contains(&month)
        && (1..=31).contains(&day)
        && (0..24).contains(&hour)
        && (0..60).contains(&minute)
        && (0..60).contains(&second);
    valid.then(|| days_from_civil(year, month, day) * 86_400 + hour * 3600 + minute * 60 + second)
}

/// `47m 12s`, `1h 3m`, `38s`.
pub fn humanize(seconds: i64) -> String {
    let (hours, minutes, rest) = (seconds / 3600, seconds % 3600 / 60, seconds % 60);
    match (hours, minutes) {
        (0, 0) => format!("{rest}s"),
        (0, _) => format!("{minutes}m {rest}s"),
        _ => format!("{hours}h {minutes}m"),
    }
}

/// The distinct task queues a run waited on.
pub fn queues_of(facts: &[FactRow]) -> BTreeSet<String> {
    facts
        .iter()
        .filter_map(|fact| fact.task_queue.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn time_round_trips_through_its_text_form() {
        let at = days_from_civil(2026, 11, 2) * 86_400 + 9 * 3600 + 5 * 60 + 7;
        assert_eq!(format_time(at), "2026-11-02T09:05:07Z");
        assert_eq!(parse_time("2026-11-02T09:05:07Z"), Some(at));
        assert_eq!(parse_time("2026-11-02 09:05:07"), Some(at));
        assert_eq!(parse_time("2026-11-02T09:05"), Some(at - 7));
        assert_eq!(parse_time("2026-13-02T09:05:07Z"), None);
        assert_eq!(days_from_civil(1970, 1, 1), 0);
    }

    #[test]
    fn humanize_reads_like_a_person_would_say_it() {
        assert_eq!(humanize(38), "38s");
        assert_eq!(humanize(47 * 60 + 12), "47m 12s");
        assert_eq!(humanize(3600 + 3 * 60 + 9), "1h 3m");
    }
}

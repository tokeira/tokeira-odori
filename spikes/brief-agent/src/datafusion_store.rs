//! The SQL store: each case's facts written to Parquet and read through
//! DataFusion, answering the named questions in SQL and the agent's own
//! read-only statements.
//!
//! The Parquet files hold every generated row, including those after the
//! watermark, as a live store would. The cut is applied by views: the files
//! are registered in a private context, and the context the agent's SQL
//! runs in holds only views over them, each filtered at the watermark the
//! way `Facts::cut` filters. No statement can name a file or a raw table.
//!
//! Files are written with fixed writer properties so the same case always
//! produces the same bytes (a test holds this).

use std::{collections::BTreeMap, fmt, fs::File, path::Path, sync::Arc};

use async_trait::async_trait;
use datafusion::{
    arrow::{
        array::{
            Array, ArrayRef, AsArray, Int64Array, RecordBatch, StringArray, TimestampSecondArray,
        },
        compute::cast,
        datatypes::{DataType, Field, Float64Type, Int64Type, Schema, TimeUnit},
        util::display::array_value_to_string,
    },
    dataframe::DataFrame,
    execution::context::SQLOptions,
    parquet::{arrow::ArrowWriter, basic::Compression, file::properties::WriterProperties},
    prelude::{ParquetReadOptions, SessionConfig, SessionContext},
};

use crate::scenario::facts::{
    Cell, FactStore, Facts, Question, StoreError, StoreKind, TABLES, Table,
};

const UTC: &str = "UTC";

fn store_error(error: impl fmt::Display) -> StoreError {
    StoreError(error.to_string())
}

fn time_type() -> DataType {
    DataType::Timestamp(TimeUnit::Second, Some(UTC.into()))
}

fn text<'a>(values: impl IntoIterator<Item = Option<&'a str>>) -> ArrayRef {
    Arc::new(values.into_iter().collect::<StringArray>())
}

fn int(values: impl IntoIterator<Item = Option<i64>>) -> ArrayRef {
    Arc::new(values.into_iter().collect::<Int64Array>())
}

fn time(values: impl IntoIterator<Item = Option<i64>>) -> ArrayRef {
    Arc::new(
        values
            .into_iter()
            .collect::<TimestampSecondArray>()
            .with_timezone(UTC),
    )
}

fn batch(columns: Vec<(&str, DataType, bool, ArrayRef)>) -> Result<RecordBatch, StoreError> {
    let schema = Schema::new(
        columns
            .iter()
            .map(|(name, kind, nullable, _)| Field::new(*name, kind.clone(), *nullable))
            .collect::<Vec<_>>(),
    );
    RecordBatch::try_new(
        Arc::new(schema),
        columns.into_iter().map(|(_, _, _, array)| array).collect(),
    )
    .map_err(store_error)
}

/// The five tables as Arrow batches, every row included.
fn batches(facts: &Facts) -> Result<BTreeMap<&'static str, RecordBatch>, StoreError> {
    let rows = &facts.facts;
    let runs = &facts.runs;
    let expectations = &facts.expectations;
    let deploys = &facts.deploys;
    let polls = &facts.polls;
    Ok(BTreeMap::from([
        (
            "facts",
            batch(vec![
                (
                    "namespace",
                    DataType::Utf8,
                    false,
                    text(rows.iter().map(|row| Some(row.namespace.as_str()))),
                ),
                (
                    "workflow_type",
                    DataType::Utf8,
                    false,
                    text(rows.iter().map(|row| Some(row.workflow_type.as_str()))),
                ),
                (
                    "run_id",
                    DataType::Utf8,
                    false,
                    text(rows.iter().map(|row| Some(row.run_id.as_str()))),
                ),
                (
                    "seq",
                    DataType::Int64,
                    false,
                    int(rows.iter().map(|row| Some(row.seq))),
                ),
                (
                    "at",
                    time_type(),
                    false,
                    time(rows.iter().map(|row| Some(row.at))),
                ),
                (
                    "kind",
                    DataType::Utf8,
                    false,
                    text(rows.iter().map(|row| Some(row.kind.as_str()))),
                ),
                (
                    "waiting_for",
                    DataType::Utf8,
                    true,
                    text(
                        rows.iter()
                            .map(|row| row.waiting_for.map(|wait| wait.as_str())),
                    ),
                ),
                (
                    "task_queue",
                    DataType::Utf8,
                    true,
                    text(rows.iter().map(|row| row.task_queue.as_deref())),
                ),
                (
                    "attempt",
                    DataType::Int64,
                    true,
                    int(rows.iter().map(|row| row.attempt)),
                ),
            ])?,
        ),
        (
            "runs",
            batch(vec![
                (
                    "namespace",
                    DataType::Utf8,
                    false,
                    text(runs.iter().map(|run| Some(run.namespace.as_str()))),
                ),
                (
                    "workflow_type",
                    DataType::Utf8,
                    false,
                    text(runs.iter().map(|run| Some(run.workflow_type.as_str()))),
                ),
                (
                    "run_id",
                    DataType::Utf8,
                    false,
                    text(runs.iter().map(|run| Some(run.run_id.as_str()))),
                ),
                (
                    "started_at",
                    time_type(),
                    false,
                    time(runs.iter().map(|run| Some(run.started_at))),
                ),
                (
                    "closed_at",
                    time_type(),
                    true,
                    time(runs.iter().map(|run| run.closed_at)),
                ),
                (
                    "outcome",
                    DataType::Utf8,
                    true,
                    text(runs.iter().map(|run| run.outcome.as_deref())),
                ),
            ])?,
        ),
        (
            "expectations",
            batch(vec![
                (
                    "namespace",
                    DataType::Utf8,
                    false,
                    text(expectations.iter().map(|row| Some(row.namespace.as_str()))),
                ),
                (
                    "workflow_type",
                    DataType::Utf8,
                    false,
                    text(
                        expectations
                            .iter()
                            .map(|row| Some(row.workflow_type.as_str())),
                    ),
                ),
                (
                    "complete_within_seconds",
                    DataType::Int64,
                    false,
                    int(expectations
                        .iter()
                        .map(|row| Some(row.complete_within_seconds))),
                ),
            ])?,
        ),
        (
            "deploys",
            batch(vec![
                (
                    "at",
                    time_type(),
                    false,
                    time(deploys.iter().map(|row| Some(row.at))),
                ),
                (
                    "service",
                    DataType::Utf8,
                    false,
                    text(deploys.iter().map(|row| Some(row.service.as_str()))),
                ),
                (
                    "version",
                    DataType::Utf8,
                    false,
                    text(deploys.iter().map(|row| Some(row.version.as_str()))),
                ),
                (
                    "owner",
                    DataType::Utf8,
                    false,
                    text(deploys.iter().map(|row| Some(row.owner.as_str()))),
                ),
            ])?,
        ),
        (
            "polls",
            batch(vec![
                (
                    "namespace",
                    DataType::Utf8,
                    false,
                    text(polls.iter().map(|row| Some(row.namespace.as_str()))),
                ),
                (
                    "task_queue",
                    DataType::Utf8,
                    false,
                    text(polls.iter().map(|row| Some(row.task_queue.as_str()))),
                ),
                (
                    "minute",
                    time_type(),
                    false,
                    time(polls.iter().map(|row| Some(row.minute))),
                ),
                (
                    "poll_requests",
                    DataType::Int64,
                    false,
                    int(polls.iter().map(|row| Some(row.poll_requests))),
                ),
            ])?,
        ),
    ]))
}

/// Write one case's facts as `<table>.parquet` under `dir`. The writer's
/// properties are fixed, `created_by` included, so the bytes depend only on
/// the facts.
pub fn write(facts: &Facts, dir: &Path) -> Result<(), StoreError> {
    std::fs::create_dir_all(dir).map_err(store_error)?;
    for (name, batch) in batches(facts)? {
        let properties = WriterProperties::builder()
            .set_created_by("brief-agent-spike".to_owned())
            .set_compression(Compression::UNCOMPRESSED)
            .build();
        let file = File::create(dir.join(format!("{name}.parquet"))).map_err(store_error)?;
        let mut writer =
            ArrowWriter::try_new(file, batch.schema(), Some(properties)).map_err(store_error)?;
        writer.write(&batch).map_err(store_error)?;
        writer.close().map_err(store_error)?;
    }
    Ok(())
}

/// Each table's view, cut at `watermark` exactly as `Facts::cut` cuts.
fn cut(table: &str, watermark: i64) -> String {
    match table {
        "facts" => format!(r#"SELECT * FROM facts WHERE to_unixtime("at") <= {watermark}"#),
        "runs" => format!(
            "SELECT namespace, workflow_type, run_id, started_at, \
             CASE WHEN to_unixtime(closed_at) <= {watermark} THEN closed_at END AS closed_at, \
             CASE WHEN to_unixtime(closed_at) <= {watermark} THEN outcome END AS outcome \
             FROM runs WHERE to_unixtime(started_at) <= {watermark}"
        ),
        "deploys" => format!(r#"SELECT * FROM deploys WHERE to_unixtime("at") <= {watermark}"#),
        "polls" => {
            format!(r#"SELECT * FROM polls WHERE to_unixtime("minute") + 60 <= {watermark}"#)
        }
        other => format!("SELECT * FROM {other}"),
    }
}

/// The facts behind DataFusion, seen only through watermark-cut views.
pub struct SqlStore {
    context: SessionContext,
    watermark: i64,
}

impl fmt::Debug for SqlStore {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SqlStore")
            .field("watermark", &self.watermark)
            .finish_non_exhaustive()
    }
}

/// A string literal. Values here come from tool arguments, so quotes are
/// doubled rather than trusted.
fn literal(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

impl SqlStore {
    /// Open the Parquet files a `write` left under `dir`.
    pub async fn open(dir: &Path, watermark: i64) -> Result<Self, StoreError> {
        let config = SessionConfig::new().with_target_partitions(1);
        let files = SessionContext::new_with_config(config.clone());
        let context = SessionContext::new_with_config(config);
        for table in TABLES {
            let path = dir.join(format!("{}.parquet", table.name));
            files
                .register_parquet(
                    table.name,
                    path.to_str()
                        .ok_or_else(|| store_error("the facts path is not UTF-8"))?,
                    ParquetReadOptions::default(),
                )
                .await
                .map_err(store_error)?;
            let view = files
                .sql(&cut(table.name, watermark))
                .await
                .map_err(store_error)?
                .into_view();
            context
                .register_table(table.name, view)
                .map_err(store_error)?;
        }
        Ok(Self { context, watermark })
    }

    fn elapsed(&self) -> String {
        format!(
            "(COALESCE(to_unixtime(r.closed_at), {}) - to_unixtime(r.started_at))",
            self.watermark
        )
    }

    fn statement(&self, question: &Question) -> String {
        let joined = "runs r JOIN expectations e \
                      ON r.namespace = e.namespace AND r.workflow_type = e.workflow_type";
        let elapsed = self.elapsed();
        let watermark = self.watermark;
        match question {
            Question::LateRunsByType => format!(
                "SELECT r.workflow_type AS workflow_type, \
                 MAX(e.complete_within_seconds) AS expected_seconds, \
                 COUNT(*) AS runs, \
                 SUM(CASE WHEN {elapsed} > e.complete_within_seconds THEN 1 ELSE 0 END) AS late_runs, \
                 MAX({elapsed}) AS worst_elapsed_seconds \
                 FROM {joined} GROUP BY r.workflow_type \
                 ORDER BY late_runs DESC, workflow_type"
            ),
            Question::TypesWithoutExpectation => "SELECT r.workflow_type AS workflow_type, \
                 COUNT(*) AS runs FROM runs r LEFT JOIN expectations e \
                 ON r.namespace = e.namespace AND r.workflow_type = e.workflow_type \
                 WHERE e.workflow_type IS NULL GROUP BY r.workflow_type ORDER BY workflow_type"
                .to_owned(),
            Question::LateRunsOfType {
                workflow_type,
                limit,
            } => format!(
                "SELECT r.run_id AS run_id, r.started_at AS started_at, \
                 {elapsed} AS elapsed_seconds, \
                 CASE WHEN r.closed_at IS NULL THEN 'open' ELSE 'closed' END AS state \
                 FROM {joined} \
                 WHERE r.workflow_type = {} AND {elapsed} > e.complete_within_seconds \
                 ORDER BY elapsed_seconds DESC, run_id LIMIT {}",
                literal(workflow_type),
                Question::clamp_limit(*limit)
            ),
            Question::WaitsByType { workflow_type } => format!(
                "WITH late AS ( \
                   SELECT r.run_id AS run_id, \
                   COALESCE(to_unixtime(r.closed_at), {watermark}) AS end_at \
                   FROM {joined} \
                   WHERE r.workflow_type = {} AND {elapsed} > e.complete_within_seconds), \
                 segments AS ( \
                   SELECT f.waiting_for AS waiting_for, to_unixtime(f.\"at\") AS from_at, \
                   COALESCE(LEAD(to_unixtime(f.\"at\")) OVER (PARTITION BY f.run_id ORDER BY f.seq), \
                     late.end_at) AS until_at \
                   FROM facts f JOIN late ON f.run_id = late.run_id) \
                 SELECT waiting_for, SUM(until_at - from_at) AS seconds FROM segments \
                 WHERE waiting_for IS NOT NULL GROUP BY waiting_for \
                 ORDER BY seconds DESC, waiting_for",
                literal(workflow_type)
            ),
            Question::RetriesAround {
                workflow_type,
                at,
                minutes,
            } => {
                let span = minutes * 60;
                format!(
                    "SELECT \
                     COUNT(CASE WHEN to_unixtime(\"at\") >= {from} AND to_unixtime(\"at\") < {at} THEN 1 END) AS \"before\", \
                     COUNT(CASE WHEN to_unixtime(\"at\") >= {at} AND to_unixtime(\"at\") < {to} THEN 1 END) AS \"after\" \
                     FROM facts WHERE workflow_type = {} AND kind = 'activity_failed'",
                    literal(workflow_type),
                    from = at - span,
                    to = at + span,
                )
            }
            Question::PollsByQueue {
                task_queue,
                from,
                to,
            } => format!(
                "SELECT \
                 COUNT(CASE WHEN poll_requests > 0 THEN 1 END) AS minutes_with_polls, \
                 COUNT(CASE WHEN poll_requests = 0 THEN 1 END) AS minutes_with_zero, \
                 COALESCE(SUM(poll_requests), 0) AS poll_requests \
                 FROM polls WHERE task_queue = {} \
                 AND to_unixtime(\"minute\") >= {from} AND to_unixtime(\"minute\") < {to}",
                literal(task_queue)
            ),
            Question::Run { run_id } => format!(
                "SELECT namespace, workflow_type, run_id, started_at, closed_at, outcome \
                 FROM runs WHERE run_id = {}",
                literal(run_id)
            ),
            Question::RunFacts { run_id } => format!(
                "SELECT seq, \"at\", kind, waiting_for, task_queue, attempt \
                 FROM facts WHERE run_id = {} ORDER BY seq",
                literal(run_id)
            ),
            Question::Polls {
                task_queue,
                from,
                to,
            } => format!(
                "SELECT \"minute\", poll_requests FROM polls WHERE task_queue = {} \
                 AND to_unixtime(\"minute\") >= {from} AND to_unixtime(\"minute\") < {to} \
                 ORDER BY \"minute\"",
                literal(task_queue)
            ),
            Question::Deploys { from, to } => format!(
                "SELECT \"at\", service, version, owner FROM deploys \
                 WHERE to_unixtime(\"at\") >= {from} AND to_unixtime(\"at\") < {to} \
                 ORDER BY \"at\", service"
            ),
        }
    }
}

/// One Arrow column as cells.
fn column_cells(array: &ArrayRef) -> Result<Vec<Cell>, StoreError> {
    let rows = array.len();
    let present = |row: usize| !array.is_null(row);
    let cells = match array.data_type() {
        DataType::Int8
        | DataType::Int16
        | DataType::Int32
        | DataType::Int64
        | DataType::UInt8
        | DataType::UInt16
        | DataType::UInt32
        | DataType::UInt64 => {
            let values = cast(array, &DataType::Int64).map_err(store_error)?;
            let values = values.as_primitive::<Int64Type>();
            (0..rows)
                .map(|row| {
                    if present(row) {
                        Cell::Int(values.value(row))
                    } else {
                        Cell::Null
                    }
                })
                .collect()
        }
        DataType::Float16
        | DataType::Float32
        | DataType::Float64
        | DataType::Decimal128(..)
        | DataType::Decimal256(..) => {
            let values = cast(array, &DataType::Float64).map_err(store_error)?;
            let values = values.as_primitive::<Float64Type>();
            (0..rows)
                .map(|row| {
                    if present(row) {
                        Cell::Float(values.value(row))
                    } else {
                        Cell::Null
                    }
                })
                .collect()
        }
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View => {
            let values = cast(array, &DataType::Utf8).map_err(store_error)?;
            let values = values.as_string::<i32>();
            (0..rows)
                .map(|row| {
                    if present(row) {
                        Cell::Text(values.value(row).to_owned())
                    } else {
                        Cell::Null
                    }
                })
                .collect()
        }
        DataType::Timestamp(unit, _) => {
            let per_second = match unit {
                TimeUnit::Second => 1,
                TimeUnit::Millisecond => 1_000,
                TimeUnit::Microsecond => 1_000_000,
                TimeUnit::Nanosecond => 1_000_000_000,
            };
            let values = cast(array, &DataType::Int64).map_err(store_error)?;
            let values = values.as_primitive::<Int64Type>();
            (0..rows)
                .map(|row| {
                    if present(row) {
                        Cell::Time(values.value(row).div_euclid(per_second))
                    } else {
                        Cell::Null
                    }
                })
                .collect()
        }
        _ => (0..rows)
            .map(|row| {
                if present(row) {
                    array_value_to_string(array, row)
                        .map(Cell::Text)
                        .map_err(store_error)
                } else {
                    Ok(Cell::Null)
                }
            })
            .collect::<Result<_, _>>()?,
    };
    Ok(cells)
}

async fn collect(frame: DataFrame) -> Result<Table, StoreError> {
    let columns: Vec<String> = frame
        .schema()
        .fields()
        .iter()
        .map(|field| field.name().clone())
        .collect();
    let mut rows = Vec::new();
    for batch in frame.collect().await.map_err(store_error)? {
        let mut by_column = batch
            .columns()
            .iter()
            .map(column_cells)
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .map(Vec::into_iter)
            .collect::<Vec<_>>();
        for _ in 0..batch.num_rows() {
            rows.push(
                by_column
                    .iter_mut()
                    .map(|column| column.next().unwrap_or(Cell::Null))
                    .collect(),
            );
        }
    }
    Ok(Table {
        columns,
        rows,
        truncated: false,
    })
}

#[async_trait]
impl FactStore for SqlStore {
    fn kind(&self) -> StoreKind {
        StoreKind::Sql
    }

    fn watermark(&self) -> i64 {
        self.watermark
    }

    async fn row_counts(&self) -> Result<BTreeMap<String, i64>, StoreError> {
        let mut counts = BTreeMap::new();
        for table in TABLES {
            let frame = self.context.table(table.name).await.map_err(store_error)?;
            let rows = frame.count().await.map_err(store_error)?;
            counts.insert(
                table.name.to_owned(),
                i64::try_from(rows).expect("row count fits i64"),
            );
        }
        Ok(counts)
    }

    async fn ask(&self, question: &Question) -> Result<Table, StoreError> {
        let frame = self
            .context
            .sql(&self.statement(question))
            .await
            .map_err(store_error)?;
        collect(frame).await
    }

    /// The agent's statement, read-only: DDL, DML and session statements
    /// are refused before planning, and DataFusion rejects more than one
    /// statement. One row past the cap is fetched to tell whether rows were
    /// cut.
    async fn sql(&self, statement: &str, row_cap: usize) -> Result<Table, StoreError> {
        let options = SQLOptions::new()
            .with_allow_ddl(false)
            .with_allow_dml(false)
            .with_allow_statements(false);
        let frame = self
            .context
            .sql_with_options(statement, options)
            .await
            .map_err(store_error)?
            .limit(0, Some(row_cap + 1))
            .map_err(store_error)?;
        let mut table = collect(frame).await?;
        if table.rows.len() > row_cap {
            table.rows.truncate(row_cap);
            table.truncated = true;
        }
        Ok(table)
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::scenario::{
        cases::{CASE_IDS, facts},
        facts::{MemoryStore, NAMESPACE},
    };

    fn scratch(name: &str) -> PathBuf {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target/brief-agent-tests")
            .join(format!("{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    async fn stores(case: u8, name: &str) -> (MemoryStore, SqlStore) {
        let facts = facts(case);
        let dir = scratch(&format!("{name}-case-{case}"));
        write(&facts, &dir).expect("parquet written");
        (
            MemoryStore::new(&facts),
            SqlStore::open(&dir, facts.watermark)
                .await
                .expect("store opened"),
        )
    }

    fn questions(facts: &Facts) -> Vec<Question> {
        let watermark = facts.watermark;
        let mut questions = vec![
            Question::LateRunsByType,
            Question::TypesWithoutExpectation,
            Question::Deploys {
                from: watermark - 6 * 3600,
                to: watermark + 1,
            },
        ];
        let types: std::collections::BTreeSet<&str> = facts
            .runs
            .iter()
            .map(|run| run.workflow_type.as_str())
            .collect();
        for workflow_type in types {
            questions.push(Question::LateRunsOfType {
                workflow_type: workflow_type.to_owned(),
                limit: 10,
            });
            questions.push(Question::WaitsByType {
                workflow_type: workflow_type.to_owned(),
            });
            questions.push(Question::RetriesAround {
                workflow_type: workflow_type.to_owned(),
                at: watermark - 3600,
                minutes: 30,
            });
        }
        let queues: std::collections::BTreeSet<&str> = facts
            .polls
            .iter()
            .map(|poll| poll.task_queue.as_str())
            .collect();
        for task_queue in queues {
            for question in [
                Question::PollsByQueue {
                    task_queue: task_queue.to_owned(),
                    from: watermark - 2 * 3600,
                    to: watermark,
                },
                Question::Polls {
                    task_queue: task_queue.to_owned(),
                    from: watermark - 1800,
                    to: watermark,
                },
            ] {
                questions.push(question);
            }
        }
        for run in facts.runs.iter().step_by(17) {
            questions.push(Question::Run {
                run_id: run.run_id.clone(),
            });
            questions.push(Question::RunFacts {
                run_id: run.run_id.clone(),
            });
        }
        questions
    }

    #[tokio::test]
    async fn both_stores_answer_every_question_alike() {
        for case in CASE_IDS {
            let (memory, sql) = stores(case, "parity").await;
            assert_eq!(
                memory.row_counts().await.expect("memory counts"),
                sql.row_counts().await.expect("sql counts"),
                "case {case} row counts"
            );
            for question in questions(&facts(case)) {
                let expected = memory.ask(&question).await.expect("memory answer");
                let actual = sql.ask(&question).await.expect("sql answer");
                assert_eq!(expected, actual, "case {case}: {question:?}");
            }
        }
    }

    #[test]
    fn the_same_facts_write_the_same_bytes() {
        let facts = facts(1);
        let first = scratch("bytes-first");
        let second = scratch("bytes-second");
        write(&facts, &first).expect("first write");
        write(&facts, &second).expect("second write");
        for table in TABLES {
            let name = format!("{}.parquet", table.name);
            assert_eq!(
                std::fs::read(first.join(&name)).expect("first file"),
                std::fs::read(second.join(&name)).expect("second file"),
                "{name}"
            );
        }
    }

    #[tokio::test]
    async fn the_agents_sql_cannot_write_or_chain() {
        let (_, sql) = stores(1, "readonly").await;
        for statement in [
            "CREATE TABLE stolen AS SELECT * FROM facts",
            "INSERT INTO deploys VALUES (now(), 'x', 'y', 'z')",
            "SET datafusion.execution.batch_size = 1",
            "SELECT 1; SELECT 2",
            "CREATE EXTERNAL TABLE raw STORED AS PARQUET LOCATION '/'",
        ] {
            assert!(
                sql.sql(statement, 25).await.is_err(),
                "{statement} was accepted"
            );
        }
    }

    #[tokio::test]
    async fn the_agents_sql_sees_nothing_after_the_watermark() {
        for case in CASE_IDS {
            let (_, sql) = stores(case, "cut").await;
            let watermark = sql.watermark();
            for statement in [
                format!(r#"SELECT COUNT(*) AS n FROM facts WHERE to_unixtime("at") > {watermark}"#),
                format!(
                    r#"SELECT COUNT(*) AS n FROM deploys WHERE to_unixtime("at") > {watermark}"#
                ),
                format!(
                    r#"SELECT COUNT(*) AS n FROM polls WHERE to_unixtime("minute") + 60 > {watermark}"#
                ),
                format!(
                    "SELECT COUNT(*) AS n FROM runs WHERE to_unixtime(started_at) > {watermark} \
                     OR to_unixtime(closed_at) > {watermark}"
                ),
            ] {
                let table = sql.sql(&statement, 25).await.expect("count");
                assert_eq!(
                    table.cell(0, "n"),
                    Some(&Cell::Int(0)),
                    "case {case}: {statement}"
                );
            }
            let open = sql
                .sql(
                    "SELECT COUNT(*) AS n FROM runs WHERE closed_at IS NULL AND outcome IS NOT NULL",
                    25,
                )
                .await
                .expect("open runs");
            assert_eq!(open.cell(0, "n"), Some(&Cell::Int(0)));
        }
    }

    #[tokio::test]
    async fn a_row_cap_marks_the_answer_truncated() {
        let (_, sql) = stores(1, "cap").await;
        let table = sql
            .sql(
                &format!("SELECT * FROM runs WHERE namespace = '{NAMESPACE}'"),
                3,
            )
            .await
            .expect("runs");
        assert_eq!(table.rows.len(), 3);
        assert!(table.truncated);
    }
}

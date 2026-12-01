//! Grounding in two layers.
//!
//! Odori guardrails are synchronous, deterministic checks over a turn's text,
//! run inside the workflow with no I/O and no shared state, and they cannot
//! see which tool calls happened. So the work splits:
//!
//! - **Layer A** ([`StructureGuardrail`]) checks the brief's structure only.
//!   A block ends the run (`RunEnd::GuardrailBlocked`) and is not retried.
//! - **Layer B** ([`ground`]) runs after the run, against the evidence
//!   records, and checks that every citation exists. It then substitutes the
//!   cited values to produce the text a reader sees.
//!
//! A placeholder is `{id.name}`: `id` is `e` and six lowercase hex digits,
//! `name` starts with a letter and holds lowercase letters, digits and
//! underscores. Anything else in braces is ordinary text, so a digit inside
//! it still counts.

use std::collections::{BTreeMap, BTreeSet};

use odori::{Guardrail, GuardrailVerdict};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{
    facts::TABLES,
    model::{Basis, Brief, Verdict, WhoseTime},
    tools::EvidenceRecord,
};

/// One `{id.name}` citation.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Placeholder {
    pub id: String,
    pub name: String,
}

fn is_id(text: &str) -> bool {
    text.len() == 7
        && text.starts_with('e')
        && text[1..]
            .chars()
            .all(|character| character.is_ascii_digit() || ('a'..='f').contains(&character))
}

fn is_name(text: &str) -> bool {
    let mut characters = text.chars();
    characters
        .next()
        .is_some_and(|first| first.is_ascii_lowercase())
        && characters.all(|character| {
            character.is_ascii_lowercase() || character.is_ascii_digit() || character == '_'
        })
}

/// A piece of text: literal or a citation.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Piece<'a> {
    Literal(&'a str),
    Cite(Placeholder),
}

fn pieces(text: &str) -> Vec<Piece<'_>> {
    let mut found = Vec::new();
    let mut rest = text;
    while let Some(open) = rest.find('{') {
        let after = &rest[open + 1..];
        let Some(close) = after.find('}') else {
            break;
        };
        let inner = &after[..close];
        match inner.split_once('.') {
            Some((id, name)) if is_id(id) && is_name(name) => {
                if open > 0 {
                    found.push(Piece::Literal(&rest[..open]));
                }
                found.push(Piece::Cite(Placeholder {
                    id: id.to_owned(),
                    name: name.to_owned(),
                }));
                rest = &after[close + 1..];
            }
            _ => {
                // Not a placeholder: keep the brace as text and move on.
                found.push(Piece::Literal(&rest[..=open]));
                rest = after;
            }
        }
    }
    if !rest.is_empty() {
        found.push(Piece::Literal(rest));
    }
    found
}

/// The citations in a piece of text, in order.
pub fn placeholders(text: &str) -> Vec<Placeholder> {
    pieces(text)
        .into_iter()
        .filter_map(|piece| match piece {
            Piece::Cite(placeholder) => Some(placeholder),
            Piece::Literal(_) => None,
        })
        .collect()
}

/// Whether a digit appears outside every placeholder. Any numeric
/// character counts, not only ASCII.
pub fn has_stray_digit(text: &str) -> bool {
    pieces(text).into_iter().any(|piece| match piece {
        Piece::Literal(literal) => literal.chars().any(char::is_numeric),
        Piece::Cite(_) => false,
    })
}

/// The prose fields of a brief, with where each lives.
fn prose(brief: &Brief) -> Vec<(String, &str)> {
    let mut fields = vec![("the headline".to_owned(), brief.headline.as_str())];
    for (index, step) in brief.steps.iter().enumerate() {
        fields.push((format!("step {}", index + 1), step.sentence.as_str()));
    }
    if let Some(next) = &brief.next_step {
        fields.push(("next_step".to_owned(), next.as_str()));
    }
    fields
}

/// Layer A's four rules. `Err` carries the reason a guardrail block records.
pub fn check_structure(brief: &Brief) -> Result<(), String> {
    // Rule 1: no digit outside a placeholder. Identifiers with digits
    // (versions, run ids) must arrive through placeholders too.
    for (place, text) in prose(brief) {
        if has_stray_digit(text) {
            return Err(format!(
                "rule 1: {place} contains a digit outside a placeholder"
            ));
        }
    }
    // Rule 2: a step's placeholders name its own evidence; the headline's
    // and next_step's name evidence some step cites.
    let mut cited_by_steps = BTreeSet::new();
    for (index, step) in brief.steps.iter().enumerate() {
        let own: BTreeSet<&str> = step.evidence.iter().map(|id| id.0.as_str()).collect();
        cited_by_steps.extend(own.iter().copied());
        if let Some(stray) = placeholders(&step.sentence)
            .into_iter()
            .find(|placeholder| !own.contains(placeholder.id.as_str()))
        {
            return Err(format!(
                "rule 2: step {} cites {} in its sentence but not in its evidence",
                index + 1,
                stray.id
            ));
        }
    }
    let unanchored = std::iter::once(("the headline", brief.headline.as_str()))
        .chain(brief.next_step.as_deref().map(|next| ("next_step", next)));
    for (place, text) in unanchored {
        if let Some(stray) = placeholders(text)
            .into_iter()
            .find(|placeholder| !cited_by_steps.contains(placeholder.id.as_str()))
        {
            return Err(format!(
                "rule 2: {place} cites {}, which no step cites",
                stray.id
            ));
        }
    }
    // Rule 3: a measurement cites exactly one piece of evidence; linking two
    // is an inference.
    for (index, step) in brief.steps.iter().enumerate() {
        if step.basis == Basis::Measured && step.evidence.len() != 1 {
            return Err(format!(
                "rule 3: step {} is measured and cites {} evidence ids; a measurement cites exactly one",
                index + 1,
                step.evidence.len()
            ));
        }
    }
    // Rule 4: the verdict agrees with whether there are steps.
    match (brief.verdict, brief.steps.is_empty()) {
        (Verdict::NothingLate, false) => Err(format!(
            "rule 4: the verdict is nothing_late but there are {} steps",
            brief.steps.len()
        )),
        (Verdict::Late, true) => {
            Err("rule 4: the verdict is late but there are no steps".to_owned())
        }
        _ => Ok(()),
    }
}

/// Layer A as an Odori output guardrail. Text that does not parse as a
/// brief passes: the typed parse at the runner reports it as its own outcome.
#[derive(Debug, Clone, Copy, Default)]
pub struct StructureGuardrail;

impl StructureGuardrail {
    pub const NAME: &'static str = "brief-structure";
}

impl Guardrail for StructureGuardrail {
    fn name(&self) -> &str {
        Self::NAME
    }

    fn check(&self, text: &str) -> GuardrailVerdict {
        match serde_json::from_str::<Brief>(text) {
            Ok(brief) => match check_structure(&brief) {
                Ok(()) => GuardrailVerdict::Pass,
                Err(reason) => GuardrailVerdict::Block { reason },
            },
            Err(_) => GuardrailVerdict::Pass,
        }
    }
}

/// A step as a reader sees it, values substituted.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GroundedStep {
    pub workflow_type: String,
    pub whose_time: WhoseTime,
    pub basis: Basis,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GroundedBrief {
    pub verdict: Verdict,
    pub headline: String,
    pub steps: Vec<GroundedStep>,
    pub next_step: Option<String>,
}

/// How a value reads in prose.
pub fn render_value(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Bool(true) => "yes".to_owned(),
        Value::Bool(false) => "no".to_owned(),
        Value::Null => "none".to_owned(),
        other => other.to_string(),
    }
}

fn substitute(text: &str, records: &BTreeMap<String, EvidenceRecord>) -> String {
    pieces(text)
        .into_iter()
        .map(|piece| match piece {
            Piece::Literal(literal) => literal.to_owned(),
            Piece::Cite(placeholder) => records
                .get(&placeholder.id)
                .and_then(|record| record.values.get(&placeholder.name))
                .map(render_value)
                .unwrap_or_default(),
        })
        .collect()
}

/// Whether a record names `key`: one of its values is `key`, or it answers a
/// SQL statement that holds `key` as a string literal.
///
/// The literal test exists because a statement can filter on a key without
/// selecting the column (`... WHERE workflow_type = 'OrderFulfilment'`), and
/// then no value names it. It is a mention check, not a reading of the
/// filter: `<> 'X'` would count too. The figures themselves are still
/// checked by substitution.
fn names(record: &EvidenceRecord, key: &str) -> bool {
    record
        .values
        .values()
        .any(|value| value.as_str() == Some(key))
        || sql(record).is_some_and(|sql| sql.contains(&format!("'{key}'")))
}

fn sql(record: &EvidenceRecord) -> Option<&str> {
    record.args.get("sql").and_then(Value::as_str)
}

/// The fact tables a SQL statement reads: each table name that follows a
/// `FROM` or a `JOIN`. A token scan, not a parse. It only has to tell a
/// statement that reads `deploys` alone from one that reads anything else.
fn tables_read(sql: &str) -> BTreeSet<String> {
    let lower = sql.to_lowercase();
    let tokens: Vec<&str> = lower
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|token| !token.is_empty())
        .collect();
    tokens
        .windows(2)
        .filter(|pair| pair[0] == "from" || pair[0] == "join")
        .map(|pair| pair[1])
        .filter(|name| TABLES.iter().any(|table| table.name == *name))
        .map(str::to_owned)
        .collect()
}

/// A record of deploys: the `deploys` tool, or a query that reads only the
/// deploys table.
fn is_deploys(record: &EvidenceRecord) -> bool {
    record.tool == "deploys"
        || sql(record).is_some_and(|sql| tables_read(sql) == BTreeSet::from(["deploys".to_owned()]))
}

/// Whether a cited record can support a step about `workflow_type`: it
/// names the type, names one of the type's task queues, or is a record of
/// deploys.
///
/// Each kind of fact is keyed differently. Runs and facts carry the
/// workflow type. Polls carry only a task queue, so a poll record supports
/// the types whose runs waited on that queue. Deploys carry a service, and
/// nothing in the facts maps a service to workflow types, so a deploy
/// record supports any type. A step that rules a deploy out, citing only
/// the deploys, is a correct step the check must not reject. A step citing
/// evidence about a different type is still rejected.
fn supports(record: &EvidenceRecord, workflow_type: &str, queues: &BTreeSet<String>) -> bool {
    names(record, workflow_type)
        || queues.iter().any(|queue| names(record, queue))
        || is_deploys(record)
}

/// Layer B: every cited id exists for this run, every placeholder names a
/// value in its record, and every step cites a record that supports its
/// workflow type ([`supports`]). `queues` maps each workflow type to the
/// task queues its runs waited on ([`super::facts::Facts::queues_by_type`]).
/// On success, the brief with values substituted.
pub fn ground(
    brief: &Brief,
    records: &BTreeMap<String, EvidenceRecord>,
    queues: &BTreeMap<String, BTreeSet<String>>,
) -> Result<GroundedBrief, Vec<String>> {
    let mut problems = Vec::new();
    for (place, text) in prose(brief) {
        for placeholder in placeholders(text) {
            match records.get(&placeholder.id) {
                None => problems.push(format!("{place} cites unknown evidence {}", placeholder.id)),
                Some(record) if !record.values.contains_key(&placeholder.name) => {
                    problems.push(format!(
                        "{place} cites {}.{}, which that record does not hold",
                        placeholder.id, placeholder.name
                    ))
                }
                Some(_) => {}
            }
        }
    }
    for (index, step) in brief.steps.iter().enumerate() {
        let cited: Vec<&EvidenceRecord> = step
            .evidence
            .iter()
            .filter_map(|id| {
                let record = records.get(&id.0);
                if record.is_none() {
                    problems.push(format!(
                        "step {} lists unknown evidence {}",
                        index + 1,
                        id.0
                    ));
                }
                record
            })
            .collect();
        let no_queues = BTreeSet::new();
        let step_queues = queues.get(&step.workflow_type).unwrap_or(&no_queues);
        if !cited
            .iter()
            .any(|record| supports(record, &step.workflow_type, step_queues))
        {
            problems.push(format!(
                "step {} is about {}, which none of its cited records names \
                 by type or task queue, and none is a deploy record",
                index + 1,
                step.workflow_type
            ));
        }
    }
    if !problems.is_empty() {
        return Err(problems);
    }
    Ok(GroundedBrief {
        verdict: brief.verdict,
        headline: substitute(&brief.headline, records),
        steps: brief
            .steps
            .iter()
            .map(|step| GroundedStep {
                workflow_type: step.workflow_type.clone(),
                whose_time: step.whose_time,
                basis: step.basis,
                text: substitute(&step.sentence, records),
            })
            .collect(),
        next_step: brief
            .next_step
            .as_deref()
            .map(|next| substitute(next, records)),
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{
        super::model::{Check, EvidenceId, Step, VisualSpec},
        *,
    };

    const RETRIES: &str = "e0a1b2c";
    const DEPLOY: &str = "e3d4e5f";

    fn step(sentence: &str, evidence: &[&str], basis: Basis) -> Step {
        Step {
            workflow_type: "OrderFulfilment".to_owned(),
            whose_time: WhoseTime::ARetryToStart,
            sentence: sentence.to_owned(),
            evidence: evidence
                .iter()
                .map(|id| EvidenceId((*id).to_owned()))
                .collect(),
            basis,
            visual: VisualSpec::BeforeAfter,
        }
    }

    fn good() -> Brief {
        Brief {
            verdict: Verdict::Late,
            headline: "OrderFulfilment runs are late: retries rose to {e0a1b2c.r1_after}."
                .to_owned(),
            steps: vec![
                step(
                    "Retries rose from {e0a1b2c.r1_before} to {e0a1b2c.r1_after}.",
                    &[RETRIES],
                    Basis::Measured,
                ),
                step(
                    "The rise began after {e3d4e5f.r1_service} {e3d4e5f.r1_version} was deployed.",
                    &[DEPLOY, RETRIES],
                    Basis::Inferred,
                ),
            ],
            not_checked: vec![Check::WorkerPolls],
            next_step: Some("Roll back {e3d4e5f.r1_service}.".to_owned()),
        }
    }

    fn records() -> BTreeMap<String, EvidenceRecord> {
        let record = |id: &str, tool: &str, values: Value| {
            (
                id.to_owned(),
                EvidenceRecord {
                    id: id.to_owned(),
                    tool: tool.to_owned(),
                    args: json!({}),
                    values: serde_json::from_value(values).unwrap(),
                },
            )
        };
        BTreeMap::from([
            record(
                RETRIES,
                "query",
                json!({"workflow_type": "OrderFulfilment", "r1_before": 3, "r1_after": 41}),
            ),
            record(
                DEPLOY,
                "deploys",
                json!({"r1_service": "order-service", "r1_version": "v1.4.2"}),
            ),
        ])
    }

    fn queues() -> BTreeMap<String, BTreeSet<String>> {
        BTreeMap::from([
            (
                "OrderFulfilment".to_owned(),
                BTreeSet::from(["orders".to_owned()]),
            ),
            (
                "InvoiceRun".to_owned(),
                BTreeSet::from(["billing".to_owned()]),
            ),
        ])
    }

    fn blocked(brief: &Brief, rule: &str) {
        let reason = check_structure(brief).expect_err("blocked");
        assert!(reason.starts_with(rule), "{reason}");
        let text = serde_json::to_string(brief).unwrap();
        assert!(matches!(
            StructureGuardrail.check(&text),
            GuardrailVerdict::Block { .. }
        ));
    }

    #[test]
    fn a_well_formed_brief_passes_layer_a() {
        assert_eq!(check_structure(&good()), Ok(()));
        let text = serde_json::to_string(&good()).unwrap();
        assert_eq!(StructureGuardrail.check(&text), GuardrailVerdict::Pass);
    }

    #[test]
    fn rule_one_blocks_a_typed_figure_or_identifier() {
        let mut brief = good();
        brief.steps[0].sentence = "Retries rose from 3 to {e0a1b2c.r1_after}.".to_owned();
        blocked(&brief, "rule 1");
        let mut brief = good();
        brief.headline = "order-service v1.4.2 broke OrderFulfilment.".to_owned();
        blocked(&brief, "rule 1");
        // A digit in braces that are not a placeholder is still a digit.
        let mut brief = good();
        brief.steps[0].sentence = "Retries rose to {41}.".to_owned();
        blocked(&brief, "rule 1");
    }

    #[test]
    fn rule_two_blocks_citations_outside_a_steps_evidence() {
        let mut brief = good();
        brief.steps[0].sentence = "Deployed {e3d4e5f.r1_version}.".to_owned();
        blocked(&brief, "rule 2");
        let mut brief = good();
        brief.headline = "Late since {e9999ff.r1_at}.".to_owned();
        blocked(&brief, "rule 2");
    }

    #[test]
    fn rule_three_blocks_a_measurement_with_other_than_one_citation() {
        let mut brief = good();
        brief.steps[1].basis = Basis::Measured;
        blocked(&brief, "rule 3");
        let mut brief = good();
        brief.steps[0].evidence.clear();
        brief.steps[0].sentence = "Retries rose.".to_owned();
        blocked(&brief, "rule 3");
    }

    #[test]
    fn rule_four_blocks_a_verdict_that_disagrees_with_the_steps() {
        let mut brief = good();
        brief.verdict = Verdict::NothingLate;
        blocked(&brief, "rule 4");
        let brief = Brief {
            verdict: Verdict::Late,
            headline: "Something is late.".to_owned(),
            steps: Vec::new(),
            not_checked: Vec::new(),
            next_step: None,
        };
        blocked(&brief, "rule 4");
    }

    #[test]
    fn unparsable_text_is_left_to_the_typed_parse() {
        assert_eq!(
            StructureGuardrail.check("not json 123"),
            GuardrailVerdict::Pass
        );
    }

    #[test]
    fn layer_b_substitutes_every_cited_value() {
        let grounded = ground(&good(), &records(), &queues()).unwrap();
        assert_eq!(grounded.steps[0].text, "Retries rose from 3 to 41.");
        assert_eq!(
            grounded.steps[1].text,
            "The rise began after order-service v1.4.2 was deployed."
        );
        assert_eq!(
            grounded.headline,
            "OrderFulfilment runs are late: retries rose to 41."
        );
        assert_eq!(
            grounded.next_step.as_deref(),
            Some("Roll back order-service.")
        );
    }

    #[test]
    fn layer_b_rejects_an_unknown_id() {
        let mut brief = good();
        brief.steps[0].evidence = vec![EvidenceId("e777777".to_owned())];
        brief.steps[0].sentence = "Retries rose to {e777777.r1_after}.".to_owned();
        let problems = ground(&brief, &records(), &queues()).unwrap_err();
        assert!(
            problems
                .iter()
                .any(|problem| problem.contains("unknown evidence e777777"))
        );
    }

    #[test]
    fn layer_b_rejects_an_unknown_value_name() {
        let mut brief = good();
        brief.steps[0].sentence = "Retries rose to {e0a1b2c.r1_during}.".to_owned();
        let problems = ground(&brief, &records(), &queues()).unwrap_err();
        assert!(problems.iter().any(|problem| problem.contains("r1_during")));
    }

    #[test]
    fn layer_b_rejects_a_workflow_type_no_cited_record_names() {
        let mut brief = good();
        brief.steps[0].workflow_type = "InvoiceRun".to_owned();
        let problems = ground(&brief, &records(), &queues()).unwrap_err();
        assert!(
            problems
                .iter()
                .any(|problem| problem.contains("InvoiceRun"))
        );
    }

    /// A query that filters on the type without selecting it still names
    /// the type; a different literal, or the bare word, does not.
    #[test]
    fn layer_b_reads_a_workflow_type_from_a_querys_string_literal() {
        let with_sql = |sql: &str| {
            let mut records = records();
            let retries = records.get_mut(RETRIES).unwrap();
            retries.values.remove("workflow_type");
            retries.args = json!({ "sql": sql });
            records
        };
        let filtered = with_sql(
            "SELECT count(*) AS r1_before FROM facts \
             WHERE workflow_type='OrderFulfilment' AND kind='activity_failed'",
        );
        assert!(ground(&good(), &filtered, &queues()).is_ok());
        for sql in [
            "SELECT count(*) FROM facts WHERE workflow_type='InvoiceRun'",
            "SELECT count(*) AS OrderFulfilment FROM facts",
        ] {
            let problems = ground(&good(), &with_sql(sql), &queues()).unwrap_err();
            assert!(
                problems
                    .iter()
                    .any(|problem| problem.contains("which none of its cited records names")),
                "{sql}: {problems:?}"
            );
        }
    }

    /// Polls are keyed by task queue and deploys by service. A poll record
    /// supports the types whose runs waited on its queue, and a record that
    /// reads only deploys supports any type. A query that joins deploys to
    /// other facts is not a deploy record.
    #[test]
    fn layer_b_accepts_poll_records_by_queue_and_deploy_records_for_any_type() {
        let citing = |tool: &str, args: Value, values: Value| {
            let mut records = records();
            let mut values = values;
            values["r1_before"] = json!(3);
            values["r1_after"] = json!(41);
            records.insert(
                RETRIES.to_owned(),
                EvidenceRecord {
                    id: RETRIES.to_owned(),
                    tool: tool.to_owned(),
                    args,
                    values: serde_json::from_value(values).unwrap(),
                },
            );
            records
        };
        let sql = |sql: &str| citing("query", json!({ "sql": sql }), json!({}));
        for (records, grounds) in [
            (
                sql("SELECT count(*) FROM polls WHERE task_queue='orders'"),
                true,
            ),
            (
                sql("SELECT count(*) FROM polls WHERE task_queue='billing'"),
                false,
            ),
            (
                citing(
                    "query",
                    json!({"question": "polls_between", "task_queue": "orders"}),
                    json!({"task_queue": "orders"}),
                ),
                true,
            ),
            (sql("SELECT at, service FROM \"deploys\" ORDER BY at"), true),
            (
                citing(
                    "deploys",
                    json!({"from": "2026-11-02T08:00:00Z"}),
                    json!({}),
                ),
                true,
            ),
            (
                sql("SELECT count(*) FROM deploys d JOIN facts f ON f.at > d.at"),
                false,
            ),
        ] {
            let result = ground(&good(), &records, &queues());
            assert_eq!(result.is_ok(), grounds, "{result:?}");
        }
    }
}

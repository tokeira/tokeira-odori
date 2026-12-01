//! The brief's typed shape, and the two waiting lists.
//!
//! The two lists are this example's own vocabulary, not Odori or Tokeira
//! types, so they live here and nowhere else:
//!
//! - [`CommitWait`] is what a run waits for after a transition, as the commit
//!   knows it. It is what `facts.waiting_for` carries.
//! - [`WhoseTime`] is whose time a wait was. Rust works it out in the run
//!   timeline from the commit-level value plus worker poll telemetry; the
//!   model only ever copies it.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// What the run waits for after a transition, as the commit knows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommitWait {
    /// A workflow task or activity is scheduled and not yet started.
    WorkToStart,
    /// An activity has started and not finished.
    AnActivityToFinish,
    /// An activity failed and waits for its next attempt.
    ARetryToStart,
    /// A timer is running.
    ATimer,
    /// The run waits for a signal.
    ASignal,
    /// The run waits for a child workflow.
    AChildWorkflow,
}

impl CommitWait {
    pub const ALL: [Self; 6] = [
        Self::WorkToStart,
        Self::AnActivityToFinish,
        Self::ARetryToStart,
        Self::ATimer,
        Self::ASignal,
        Self::AChildWorkflow,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::WorkToStart => "work_to_start",
            Self::AnActivityToFinish => "an_activity_to_finish",
            Self::ARetryToStart => "a_retry_to_start",
            Self::ATimer => "a_timer",
            Self::ASignal => "a_signal",
            Self::AChildWorkflow => "a_child_workflow",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|wait| wait.as_str() == text)
    }

    pub fn meaning(self) -> &'static str {
        match self {
            Self::WorkToStart => "a workflow task or activity is scheduled and not yet started",
            Self::AnActivityToFinish => "an activity has started and not finished",
            Self::ARetryToStart => "an activity failed and waits for its next attempt",
            Self::ATimer => "a timer is running",
            Self::ASignal => "the run waits for a signal",
            Self::AChildWorkflow => "the run waits for a child workflow",
        }
    }
}

/// Whose time a wait was. Computed in Rust by the run timeline, never by the
/// model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WhoseTime {
    /// `work_to_start`, in minutes when polls arrived on that task queue.
    WorkToBeHandedOut,
    /// `work_to_start`, in minutes whose poll row shows none arrived.
    AWorkerToPickUp,
    /// `work_to_start`, in minutes with no poll row at all.
    Unknown,
    AnActivityToFinish,
    ARetryToStart,
    ATimer,
    ASignal,
    AChildWorkflow,
}

impl WhoseTime {
    pub const ALL: [Self; 8] = [
        Self::WorkToBeHandedOut,
        Self::AWorkerToPickUp,
        Self::Unknown,
        Self::AnActivityToFinish,
        Self::ARetryToStart,
        Self::ATimer,
        Self::ASignal,
        Self::AChildWorkflow,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::WorkToBeHandedOut => "work_to_be_handed_out",
            Self::AWorkerToPickUp => "a_worker_to_pick_up",
            Self::Unknown => "unknown",
            Self::AnActivityToFinish => "an_activity_to_finish",
            Self::ARetryToStart => "a_retry_to_start",
            Self::ATimer => "a_timer",
            Self::ASignal => "a_signal",
            Self::AChildWorkflow => "a_child_workflow",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|whose| whose.as_str() == text)
    }

    /// Who the time belongs to, in the words a brief would use.
    pub fn owner(self) -> &'static str {
        match self {
            Self::WorkToBeHandedOut => "Tokeira",
            Self::AWorkerToPickUp => "the application's workers",
            Self::Unknown => "not known",
            Self::AnActivityToFinish | Self::ARetryToStart => "the application's activities",
            Self::ATimer | Self::ASignal => "waiting by design",
            Self::AChildWorkflow => "follows the child workflow",
        }
    }

    /// The whose-time value for every commit-level wait except
    /// `work_to_start`, which only poll telemetry can split.
    pub fn of_settled(wait: CommitWait) -> Option<Self> {
        match wait {
            CommitWait::WorkToStart => None,
            CommitWait::AnActivityToFinish => Some(Self::AnActivityToFinish),
            CommitWait::ARetryToStart => Some(Self::ARetryToStart),
            CommitWait::ATimer => Some(Self::ATimer),
            CommitWait::ASignal => Some(Self::ASignal),
            CommitWait::AChildWorkflow => Some(Self::AChildWorkflow),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Late,
    NothingLate,
}

/// Evidence the brief could not consult.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Check {
    /// The deploys table was empty, so deploy capture is not running.
    Deploys,
    /// A task queue had no poll telemetry for part of the period.
    WorkerPolls,
    /// A workflow type had no expectation, so it cannot be judged late.
    Expectations,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Basis {
    /// One measurement, read from one tool result.
    Measured,
    /// A link between measurements, such as a deploy and a rise in retries.
    Inferred,
}

/// How a step could be drawn. The example prints text only, so nothing
/// draws it yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VisualSpec {
    None,
    Timeline,
    BeforeAfter,
    Breakdown,
}

/// A tool result's id, derived from the tool name and its canonical
/// arguments.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct EvidenceId(pub String);

/// The brief: what is late, where, whose time it is, and why.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Brief {
    pub verdict: Verdict,
    pub headline: String,
    pub steps: Vec<Step>,
    pub not_checked: Vec<Check>,
    pub next_step: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Step {
    /// Must appear in one of the records the step cites (Layer B).
    pub workflow_type: String,
    pub whose_time: WhoseTime,
    /// Prose with `{evidence_id.value_name}` placeholders and no digits.
    pub sentence: String,
    pub evidence: Vec<EvidenceId>,
    pub basis: Basis,
    pub visual: VisualSpec,
}

/// The JSON Schema sent through the Messages API's `output_config.format`.
///
/// Kept to the subset structured outputs accept: every object closes with
/// `additionalProperties: false` and lists every property as required, and
/// the optional `next_step` is a nullable string rather than an absent one.
pub fn brief_schema() -> Value {
    let names = |values: &[&str]| json!(values);
    json!({
        "type": "object",
        "properties": {
            "verdict": {"type": "string", "enum": ["late", "nothing_late"]},
            "headline": {"type": "string"},
            "steps": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "workflow_type": {"type": "string"},
                        "whose_time": {
                            "type": "string",
                            "enum": names(&WhoseTime::ALL.map(WhoseTime::as_str)),
                        },
                        "sentence": {"type": "string"},
                        "evidence": {"type": "array", "items": {"type": "string"}},
                        "basis": {"type": "string", "enum": ["measured", "inferred"]},
                        "visual": {
                            "type": "string",
                            "enum": ["none", "timeline", "before_after", "breakdown"],
                        },
                    },
                    "required": ["workflow_type", "whose_time", "sentence", "evidence", "basis", "visual"],
                    "additionalProperties": false,
                },
            },
            "not_checked": {
                "type": "array",
                "items": {"type": "string", "enum": ["deploys", "worker_polls", "expectations"]},
            },
            "next_step": {"anyOf": [{"type": "string"}, {"type": "null"}]},
        },
        "required": ["verdict", "headline", "steps", "not_checked", "next_step"],
        "additionalProperties": false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_list_value_round_trips_through_its_wire_name() {
        for wait in CommitWait::ALL {
            assert_eq!(CommitWait::parse(wait.as_str()), Some(wait));
            assert_eq!(serde_json::to_value(wait).unwrap(), json!(wait.as_str()));
        }
        for whose in WhoseTime::ALL {
            assert_eq!(WhoseTime::parse(whose.as_str()), Some(whose));
            assert_eq!(serde_json::to_value(whose).unwrap(), json!(whose.as_str()));
        }
    }

    #[test]
    fn schema_enums_match_the_serde_names() {
        let brief = Brief {
            verdict: Verdict::NothingLate,
            headline: "Nothing is late.".to_owned(),
            steps: vec![Step {
                workflow_type: "OrderFulfilment".to_owned(),
                whose_time: WhoseTime::AWorkerToPickUp,
                sentence: "s".to_owned(),
                evidence: vec![EvidenceId("eabc123".to_owned())],
                basis: Basis::Inferred,
                visual: VisualSpec::BeforeAfter,
            }],
            not_checked: vec![Check::WorkerPolls],
            next_step: None,
        };
        let value = serde_json::to_value(&brief).unwrap();
        let schema = brief_schema();
        let allowed = |pointer: &str| schema.pointer(pointer).unwrap().clone();
        assert!(
            allowed("/properties/verdict/enum")
                .as_array()
                .unwrap()
                .contains(&value["verdict"])
        );
        let step_schema = "/properties/steps/items/properties";
        for (field, path) in [
            ("whose_time", "whose_time"),
            ("basis", "basis"),
            ("visual", "visual"),
        ] {
            assert!(
                allowed(&format!("{step_schema}/{path}/enum"))
                    .as_array()
                    .unwrap()
                    .contains(&value["steps"][0][field])
            );
        }
        assert!(
            allowed("/properties/not_checked/items/enum")
                .as_array()
                .unwrap()
                .contains(&value["not_checked"][0])
        );
        assert_eq!(serde_json::from_value::<Brief>(value).unwrap(), brief);
    }
}

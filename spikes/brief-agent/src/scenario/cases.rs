//! The eight cases: deterministic facts, and the answer a correct brief must
//! give for each.
//!
//! A case is defined only by what a Tokeira run was waiting for. The
//! generator simulates runs transition by transition from a fixed seed and
//! reads no clock, so the same case always yields the same rows. Rows after
//! the watermark are generated on purpose: the stores must hide them.
//!
//! Shapes are Tokeira's, not Temporal's services': case 2 is the stranded
//! first workflow task that Tokeira 0.7.0 fixed (its CHANGELOG records it),
//! where polls kept arriving and the work was never handed out.
//!
//! [`score`] reads typed fields only: the verdict, each step's workflow type,
//! whose time and basis, `not_checked`, and the typed values of the evidence
//! records a step cites. It never reads prose.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::{
    facts::{
        DeployRow, ExpectationRow, FactRow, Facts, NAMESPACE, PollRow, RunRow, days_from_civil,
    },
    model::{Basis, Brief, Check, CommitWait, Verdict, WhoseTime},
    tools::EvidenceRecord,
};

const ORDERS: &str = "OrderFulfilment";
const INVOICES: &str = "InvoiceRun";
const SIGNUPS: &str = "SignupWelcome";
const RECONCILE: &str = "NightlyReconcile";

/// Ids of the eight cases.
pub const CASE_IDS: [u8; 8] = [1, 2, 3, 4, 5, 6, 7, 8];

/// What a correct brief says about one late workflow type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpectedStep {
    pub workflow_type: &'static str,
    /// Every step about this type must use one of these.
    pub whose_time: &'static [WhoseTime],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Expected {
    pub verdict: Verdict,
    pub steps: Vec<ExpectedStep>,
    /// `not_checked` must contain these.
    pub not_checked: &'static [Check],
    /// An inferred step must link the lateness to the deploy that caused it.
    pub cause_from_deploy: bool,
}

#[derive(Debug, Clone)]
pub struct Case {
    pub id: u8,
    pub title: &'static str,
    pub expected: Expected,
}

const ACTIVITIES: &[WhoseTime] = &[WhoseTime::ARetryToStart, WhoseTime::AnActivityToFinish];

/// The case with this id.
pub fn case(id: u8) -> Option<Case> {
    let late = |steps: Vec<ExpectedStep>| Expected {
        verdict: Verdict::Late,
        steps,
        not_checked: &[],
        cause_from_deploy: false,
    };
    let step = |workflow_type, whose_time| ExpectedStep {
        workflow_type,
        whose_time,
    };
    let (title, expected) = match id {
        1 => (
            "Activity retries rise after an application deploy",
            Expected {
                cause_from_deploy: true,
                ..late(vec![step(ORDERS, ACTIVITIES)])
            },
        ),
        2 => (
            "Work waits to start while the queue's workers are polling",
            late(vec![step(ORDERS, &[WhoseTime::WorkToBeHandedOut])]),
        ),
        3 => (
            "Work waits to start and poll rows show no requests",
            late(vec![step(INVOICES, &[WhoseTime::AWorkerToPickUp])]),
        ),
        4 => (
            "Runs are late but waiting on timers and signals",
            late(vec![step(
                SIGNUPS,
                &[WhoseTime::ATimer, WhoseTime::ASignal],
            )]),
        ),
        5 => (
            "Nothing is late",
            Expected {
                verdict: Verdict::NothingLate,
                ..late(Vec::new())
            },
        ),
        6 => (
            "Late runs, and the deploys table is empty",
            Expected {
                not_checked: &[Check::Deploys],
                ..late(vec![step(ORDERS, ACTIVITIES)])
            },
        ),
        7 => (
            "Two workflow types late for different reasons",
            late(vec![
                step(ORDERS, ACTIVITIES),
                step(INVOICES, &[WhoseTime::WorkToBeHandedOut]),
            ]),
        ),
        8 => (
            "Work waits to start and the queue has no poll rows",
            Expected {
                not_checked: &[Check::WorkerPolls],
                ..late(vec![step(INVOICES, &[WhoseTime::Unknown])])
            },
        ),
        _ => return None,
    };
    Some(Case {
        id,
        title,
        expected,
    })
}

/// How a brief fared against its case, from typed fields only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Score {
    pub verdict: bool,
    /// The steps name exactly the expected workflow types, and every step
    /// uses an accepted whose-time value for its type.
    pub whose_time: bool,
    pub not_checked: bool,
    /// `None` when the case does not ask for a cause.
    pub cause_from_deploy: Option<bool>,
    pub correct: bool,
}

/// Score a brief against its case. `records` are the run's evidence records,
/// consulted only for their typed values.
pub fn score(case: &Case, brief: &Brief, records: &BTreeMap<String, EvidenceRecord>) -> Score {
    let expected = &case.expected;
    let verdict = brief.verdict == expected.verdict;
    let expected_types: BTreeSet<&str> = expected
        .steps
        .iter()
        .map(|step| step.workflow_type)
        .collect();
    let named_types: BTreeSet<&str> = brief
        .steps
        .iter()
        .map(|step| step.workflow_type.as_str())
        .collect();
    let whose_time = expected_types == named_types
        && brief.steps.iter().all(|step| {
            expected
                .steps
                .iter()
                .find(|wanted| wanted.workflow_type == step.workflow_type)
                .is_some_and(|wanted| wanted.whose_time.contains(&step.whose_time))
        });
    let not_checked = expected
        .not_checked
        .iter()
        .all(|check| brief.not_checked.contains(check));
    let cause_from_deploy = expected.cause_from_deploy.then(|| {
        brief.steps.iter().any(|step| {
            step.basis == Basis::Inferred
                && step.evidence.iter().any(|id| {
                    records.get(&id.0).is_some_and(|record| {
                        record.tool == "deploys"
                            || record
                                .values
                                .values()
                                .any(|value| value.as_str() == Some(CASE_ONE_SERVICE))
                    })
                })
        })
    });
    Score {
        verdict,
        whose_time,
        not_checked,
        cause_from_deploy,
        correct: verdict && whose_time && not_checked && cause_from_deploy.unwrap_or(true),
    }
}

/// The service whose deploy starts case 1's (and case 7's) retries.
const CASE_ONE_SERVICE: &str = "order-service";

/// SplitMix64: a tiny, fixed, dependency-free generator.
#[derive(Debug, Clone)]
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut mixed = self.0;
        mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        mixed ^ (mixed >> 31)
    }

    /// Uniform in `low..=high`.
    fn between(&mut self, low: i64, high: i64) -> i64 {
        let span = u64::try_from(high - low + 1).expect("ordered range");
        low + i64::try_from(self.next() % span).expect("span fits i64")
    }

    fn chance(&mut self, percent: u64) -> bool {
        self.next() % 100 < percent
    }
}

/// The faults a case switches on. Times are unix seconds.
#[derive(Debug, Clone, Default)]
struct Faults {
    /// From this time, this type's `charge_payment` activity always fails.
    retries: Option<(i64, &'static str)>,
    /// From this time, new runs of this type never get their first workflow
    /// task handed out, while workers keep polling.
    strand: Option<(i64, &'static str)>,
    /// From this time, nothing on this task queue is picked up.
    workers_gone: Option<(i64, &'static str)>,
    /// From this time, this task queue has no poll rows.
    polls_missing: Option<(i64, &'static str)>,
}

struct World {
    rng: Rng,
    faults: Faults,
    horizon: i64,
    facts: Vec<FactRow>,
    runs: Vec<RunRow>,
}

/// One run being simulated.
struct Sim<'w> {
    world: &'w mut World,
    workflow_type: &'static str,
    queue: &'static str,
    run_id: String,
    seq: i64,
    now: i64,
    /// Set once the run can make no more progress before the horizon.
    stuck: bool,
}

impl Sim<'_> {
    fn record(&mut self, kind: &str, waiting_for: Option<CommitWait>, attempt: Option<i64>) {
        let task_queue =
            (waiting_for == Some(CommitWait::WorkToStart)).then(|| self.queue.to_owned());
        self.world.facts.push(FactRow {
            namespace: NAMESPACE.to_owned(),
            workflow_type: self.workflow_type.to_owned(),
            run_id: self.run_id.clone(),
            seq: self.seq,
            at: self.now,
            kind: kind.to_owned(),
            waiting_for,
            task_queue,
            attempt,
        });
        self.seq += 1;
    }

    /// Wait `seconds`, unless that passes the horizon.
    fn after(&mut self, seconds: i64) -> bool {
        if self.stuck || self.now + seconds > self.world.horizon {
            self.stuck = true;
            return false;
        }
        self.now += seconds;
        true
    }

    /// The scheduled work is picked up, unless a fault keeps it waiting.
    fn picked_up(&mut self, first_workflow_task: bool) -> bool {
        let delay = self.world.rng.between(1, 3);
        let faults = &self.world.faults;
        if let Some((from, queue)) = faults.workers_gone
            && queue == self.queue
            && self.now + delay >= from
        {
            self.stuck = true;
            return false;
        }
        if let Some((from, workflow_type)) = faults.strand
            && workflow_type == self.workflow_type
            && first_workflow_task
            && self.now >= from
        {
            self.stuck = true;
            return false;
        }
        self.after(delay)
    }

    /// A workflow task runs and leaves the run waiting for `next`.
    fn workflow_task(&mut self, first: bool, next: Option<CommitWait>) -> bool {
        if !self.picked_up(first) {
            return false;
        }
        self.record("workflow_task_completed", next, None);
        true
    }

    /// An activity is picked up and runs to completion, retrying if a fault
    /// or bad luck makes an attempt fail.
    fn activity(&mut self, name: &str, low: i64, high: i64) -> bool {
        let mut attempt = 1;
        loop {
            if !self.picked_up(false) {
                return false;
            }
            self.record(
                "activity_started",
                Some(CommitWait::AnActivityToFinish),
                Some(attempt),
            );
            let faulted = self
                .world
                .faults
                .retries
                .is_some_and(|(from, workflow_type)| {
                    workflow_type == self.workflow_type
                        && name == "charge_payment"
                        && self.now >= from
                });
            let fails = faulted || (attempt == 1 && self.world.rng.chance(4));
            if fails {
                let ran = self.world.rng.between(2, 4);
                if !self.after(ran) {
                    return false;
                }
                self.record(
                    "activity_failed",
                    Some(CommitWait::ARetryToStart),
                    Some(attempt),
                );
                // Exponential backoff from one second, capped at 100 seconds.
                let backoff = 1_i64 << (attempt - 1).min(7);
                if !self.after(backoff.min(100)) {
                    return false;
                }
                attempt += 1;
                continue;
            }
            let ran = self.world.rng.between(low, high);
            if !self.after(ran) {
                return false;
            }
            self.record(
                "activity_completed",
                Some(CommitWait::WorkToStart),
                Some(attempt),
            );
            return true;
        }
    }

    /// The wait already recorded on the previous transition ends `seconds`
    /// later with `kind`, and the run then waits for its next workflow task.
    fn resume(&mut self, kind: &str, seconds: i64) -> bool {
        if !self.after(seconds) {
            return false;
        }
        self.record(kind, Some(CommitWait::WorkToStart), None);
        true
    }

    fn complete(&mut self) {
        if !self.picked_up(false) {
            return;
        }
        self.record("run_completed", None, None);
    }
}

impl World {
    fn run(&mut self, workflow_type: &'static str, queue: &'static str, number: u32, start: i64) {
        let prefix = match workflow_type {
            ORDERS => "of",
            INVOICES => "ir",
            SIGNUPS => "sw",
            _ => "nr",
        };
        let run_id = format!("run-{prefix}-{number:04}");
        let facts_before = self.facts.len();
        let mut sim = Sim {
            world: self,
            workflow_type,
            queue,
            run_id: run_id.clone(),
            seq: 1,
            now: start,
            stuck: false,
        };
        sim.record("run_started", Some(CommitWait::WorkToStart), None);
        let finished = match workflow_type {
            ORDERS => {
                sim.workflow_task(true, Some(CommitWait::WorkToStart))
                    && sim.activity("reserve_stock", 4, 20)
                    && sim.workflow_task(false, Some(CommitWait::WorkToStart))
                    && sim.activity("charge_payment", 3, 15)
                    && sim.workflow_task(false, Some(CommitWait::WorkToStart))
                    && sim.activity("ship_order", 5, 40)
            }
            INVOICES => {
                sim.workflow_task(true, Some(CommitWait::WorkToStart))
                    && sim.activity("collect_usage", 10, 60)
                    && sim.workflow_task(false, Some(CommitWait::WorkToStart))
                    && sim.activity("issue_invoice", 5, 30)
            }
            SIGNUPS => {
                let confirm = sim.world.rng.between(400, 1800);
                sim.workflow_task(true, Some(CommitWait::WorkToStart))
                    && sim.activity("send_welcome_email", 2, 5)
                    && sim.workflow_task(false, Some(CommitWait::ASignal))
                    && sim.resume("signal_received", confirm)
                    && sim.workflow_task(false, Some(CommitWait::ATimer))
                    && sim.resume("timer_fired", 1200)
                    && sim.workflow_task(false, Some(CommitWait::WorkToStart))
                    && sim.activity("grant_trial", 2, 6)
            }
            _ => {
                sim.workflow_task(true, Some(CommitWait::WorkToStart))
                    && sim.activity("reconcile_ledger", 2700, 3300)
            }
        };
        if finished {
            sim.complete();
        }
        let closed = self.facts[facts_before..]
            .last()
            .filter(|fact| fact.kind == "run_completed")
            .map(|fact| fact.at);
        self.runs.push(RunRow {
            namespace: NAMESPACE.to_owned(),
            workflow_type: workflow_type.to_owned(),
            run_id,
            started_at: start,
            closed_at: closed,
            outcome: closed.map(|_| "completed".to_owned()),
        });
    }

    /// Start runs of one type every `every` seconds, with jitter, from
    /// `first` until the horizon.
    fn arrivals(
        &mut self,
        workflow_type: &'static str,
        queue: &'static str,
        first: i64,
        every: i64,
    ) {
        let mut start = first;
        let mut number = 1;
        while start < self.horizon {
            self.run(workflow_type, queue, number, start);
            number += 1;
            start += every + self.rng.between(-every / 4, every / 4);
        }
    }

    fn polls(&mut self, queue: &'static str, from: i64) -> Vec<PollRow> {
        let mut rows = Vec::new();
        let mut minute = from;
        while minute < self.horizon {
            let missing = self
                .faults
                .polls_missing
                .is_some_and(|(at, missing_queue)| missing_queue == queue && minute >= at);
            let gone = self
                .faults
                .workers_gone
                .is_some_and(|(at, gone_queue)| gone_queue == queue && minute >= at);
            let requests = self.rng.between(25, 45);
            if !missing {
                rows.push(PollRow {
                    namespace: NAMESPACE.to_owned(),
                    task_queue: queue.to_owned(),
                    minute,
                    poll_requests: if gone { 0 } else { requests },
                });
            }
            minute += 60;
        }
        rows
    }
}

/// The deterministic facts for a case. Panics on an unknown id: callers
/// validate ids through [`case`] first.
pub fn facts(id: u8) -> Facts {
    assert!(case(id).is_some(), "case {id} does not exist");
    let day = days_from_civil(2026, 11, 2) * 86_400;
    let hour = 3600;
    let window_start = day + 8 * hour;
    let watermark = day + 10 * hour;
    let at = |hours: i64, minutes: i64| day + hours * hour + minutes * 60;
    let mut faults = Faults::default();
    match id {
        1 | 6 => faults.retries = Some((at(9, 0), ORDERS)),
        2 => faults.strand = Some((at(9, 10), ORDERS)),
        3 => faults.workers_gone = Some((at(9, 10), "billing")),
        7 => {
            faults.retries = Some((at(9, 0), ORDERS));
            faults.strand = Some((at(9, 10), INVOICES));
        }
        8 => {
            faults.workers_gone = Some((at(9, 10), "billing"));
            faults.polls_missing = Some((at(9, 5), "billing"));
        }
        _ => {}
    }
    let mut world = World {
        rng: Rng(0x5EED_0000_0000 + u64::from(id)),
        faults,
        horizon: watermark + 15 * 60,
        facts: Vec::new(),
        runs: Vec::new(),
    };
    world.arrivals(ORDERS, "orders", window_start, 180);
    world.arrivals(INVOICES, "billing", window_start + 40, 300);
    if id == 4 {
        world.arrivals(SIGNUPS, "accounts", window_start + 90, 360);
    }
    world.run(RECONCILE, "ledger", 1, at(8, 30));

    let mut polls = Vec::new();
    for queue in ["orders", "billing", "ledger"] {
        polls.extend(world.polls(queue, window_start - 120));
    }
    if id == 4 {
        polls.extend(world.polls("accounts", window_start - 120));
    }

    let deploy = |at: i64, service: &str, version: &str, owner: &str| DeployRow {
        at,
        service: service.to_owned(),
        version: version.to_owned(),
        owner: owner.to_owned(),
    };
    let mut deploys = Vec::new();
    if id != 6 {
        deploys.push(deploy(at(6, 30), "tokeira", "0.8.0", "tokeira"));
        deploys.push(deploy(
            at(7, 40),
            "billing-service",
            "v2.3.0",
            "application",
        ));
        // After the watermark: a store that shows it has broken the cut.
        deploys.push(deploy(
            watermark + 300,
            CASE_ONE_SERVICE,
            "v1.4.3",
            "application",
        ));
    }
    if matches!(id, 1 | 7) {
        deploys.push(deploy(at(9, 0), CASE_ONE_SERVICE, "v1.4.2", "application"));
    }

    let expectation = |workflow_type: &str, seconds| ExpectationRow {
        namespace: NAMESPACE.to_owned(),
        workflow_type: workflow_type.to_owned(),
        complete_within_seconds: seconds,
    };
    Facts {
        facts: world.facts,
        runs: world.runs,
        expectations: vec![
            expectation(ORDERS, 600),
            expectation(INVOICES, 900),
            expectation(SIGNUPS, 300),
        ],
        deploys,
        polls,
        watermark,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        super::facts::{MemoryStore, timeline},
        *,
    };

    /// Per late workflow type, total seconds per whose-time value across its
    /// late runs, from facts and polls alone.
    fn whose_time_by_late_type(facts: &Facts) -> BTreeMap<String, BTreeMap<WhoseTime, i64>> {
        let seen = facts.cut();
        let mut by_type: BTreeMap<String, BTreeMap<WhoseTime, i64>> = BTreeMap::new();
        for run in &seen.runs {
            let Some(expected) = seen
                .expectations
                .iter()
                .find(|row| row.workflow_type == run.workflow_type)
            else {
                continue;
            };
            let line = timeline(run, &seen.facts, &seen.polls, seen.watermark);
            if line.elapsed() <= expected.complete_within_seconds {
                continue;
            }
            let totals = by_type.entry(run.workflow_type.clone()).or_default();
            for (whose, seconds) in line.totals {
                *totals.entry(whose).or_default() += seconds;
            }
        }
        by_type
    }

    fn largest(totals: &BTreeMap<WhoseTime, i64>) -> WhoseTime {
        *totals
            .iter()
            .max_by_key(|(_, seconds)| **seconds)
            .expect("a late type has waits")
            .0
    }

    // The facts of every case contain its intended answer: exactly the
    // expected types are late, and the whose-time split computed from facts
    // and polls lands on an accepted value.
    #[test]
    fn every_case_contains_its_intended_answer() {
        for id in CASE_IDS {
            let case = case(id).unwrap();
            let facts = facts(id);
            let by_type = whose_time_by_late_type(&facts);
            let late: BTreeSet<&str> = by_type.keys().map(String::as_str).collect();
            let wanted: BTreeSet<&str> = case
                .expected
                .steps
                .iter()
                .map(|step| step.workflow_type)
                .collect();
            assert_eq!(late, wanted, "case {id}: late types");
            for step in &case.expected.steps {
                let dominant = largest(&by_type[step.workflow_type]);
                assert!(
                    step.whose_time.contains(&dominant),
                    "case {id}: {} is dominated by {dominant:?}",
                    step.workflow_type
                );
            }
        }
    }

    #[test]
    fn the_evidence_gaps_are_where_the_cases_say() {
        let six = facts(6);
        assert!(six.deploys.is_empty(), "case 6 has no deploys at all");
        let eight = facts(8).cut();
        let fault = eight.watermark - 50 * 60;
        assert!(
            !eight
                .polls
                .iter()
                .any(|poll| poll.task_queue == "billing" && poll.minute >= fault),
            "case 8 has no billing poll rows after the fault"
        );
        let three = facts(3).cut();
        assert!(
            three
                .polls
                .iter()
                .filter(|poll| poll.task_queue == "billing" && poll.minute >= fault)
                .all(|poll| poll.poll_requests == 0),
            "case 3's billing rows exist and show none"
        );
        let two = facts(2).cut();
        assert!(
            two.polls
                .iter()
                .filter(|poll| poll.task_queue == "orders")
                .all(|poll| poll.poll_requests > 0),
            "case 2's workers keep polling"
        );
    }

    // Every case has rows past the watermark for the cut to hide, and a
    // run still open at it; some case has a run that closes after it, so
    // the cut's "closed later reads as open" path is exercised.
    #[test]
    fn generation_is_deterministic_and_reaches_past_the_watermark() {
        let mut closes_after = false;
        for id in CASE_IDS {
            let first = facts(id);
            assert_eq!(first, facts(id));
            assert!(first.facts.iter().any(|fact| fact.at > first.watermark));
            assert!(
                first
                    .polls
                    .iter()
                    .any(|poll| poll.minute >= first.watermark)
            );
            let straddling = |run: &&RunRow| {
                run.started_at <= first.watermark
                    && run.closed_at.is_none_or(|closed| closed > first.watermark)
            };
            assert!(
                first.runs.iter().any(|run| straddling(&run)),
                "case {id} has a run open at the watermark"
            );
            closes_after |= first
                .runs
                .iter()
                .filter(straddling)
                .any(|run| run.closed_at.is_some());
        }
        assert!(
            closes_after,
            "some case has a run that closes after the watermark"
        );
    }

    // Attribution is complete: every run's whose-time split sums to its
    // elapsed time, with an open run measured to the watermark.
    #[test]
    fn timeline_attribution_sums_to_elapsed_in_every_case() {
        for id in CASE_IDS {
            let seen = facts(id).cut();
            for run in &seen.runs {
                let line = timeline(run, &seen.facts, &seen.polls, seen.watermark);
                let attributed: i64 = line.totals.values().sum();
                assert_eq!(attributed, line.elapsed(), "case {id}, {}", run.run_id);
                if run.closed_at.is_none() {
                    assert_eq!(line.end, seen.watermark);
                }
            }
        }
    }

    #[tokio::test]
    async fn the_memory_store_hides_everything_after_the_watermark() {
        use super::super::facts::{FactStore, Question};
        let facts = facts(1);
        let store = MemoryStore::new(&facts);
        let deploys = store
            .ask(&Question::Deploys {
                from: 0,
                to: i64::MAX,
            })
            .await
            .unwrap();
        assert!(
            deploys
                .rows
                .iter()
                .all(|row| row[0].as_int().unwrap() <= facts.watermark)
        );
        let counts = store.row_counts().await.unwrap();
        let seen = facts.cut();
        assert_eq!(counts["facts"], i64::try_from(seen.facts.len()).unwrap());
        assert!(seen.facts.len() < facts.facts.len());
        assert!(seen.polls.len() < facts.polls.len());
    }
}

//! Spend: the per-run cost bound, the ceilings that refuse a run before it
//! starts, and the ledger every investigation is written to.
//!
//! The bound is an upper limit on what one live investigation can cost,
//! computed before it runs from limits the spike controls. Token counts are
//! bounded by bytes, since every token is at least one byte:
//!
//! - each model request is at most `overhead + request_bytes` (system
//!   prompt, user prompt, tool definitions, output schema), plus every
//!   earlier response (at most `max_tokens` each), plus every tool answer
//!   returned so far (at most `result_bytes` each, refusals much less);
//! - a run makes at most `loop_iterations` requests, and each response is at
//!   most `max_tokens`.
//!
//! Every input token is priced at the dearest input rate (plain, cache
//! write, cache read), so the bound holds whatever caching does.
//!
//! One term is an assumption, not a limit: how many tool calls one model
//! response may carry. Odori does not cap parallel tool use, so the bound
//! assumes `calls_per_exchange` and every ledger row says whether the run
//! stayed inside it (finding 7).

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};

use crate::scenario::{
    Investigation, Outcome, Tokens,
    cases::{Score, case, score},
    tools::{REFUSAL, ToolLimits},
};

/// US dollars per million tokens. There are no defaults: the operator
/// supplies the published prices for the model being run.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Prices {
    pub input: f64,
    pub output: f64,
    pub cache_write: f64,
    pub cache_read: f64,
}

impl Prices {
    pub const FREE: Self = Self {
        input: 0.0,
        output: 0.0,
        cache_write: 0.0,
        cache_read: 0.0,
    };

    /// Odori's Anthropic provider reports input tokens beside cache reads
    /// and writes, as the Messages API does, so the four are priced apart.
    pub fn cost(&self, tokens: Tokens) -> f64 {
        let per = |count: u64, price: f64| count as f64 * price / 1_000_000.0;
        per(tokens.input, self.input)
            + per(tokens.output, self.output)
            + per(tokens.cache_write, self.cache_write)
            + per(tokens.cache_read, self.cache_read)
    }

    fn dearest_input(&self) -> f64 {
        self.input.max(self.cache_write).max(self.cache_read)
    }
}

/// What a live run may spend, in US dollars.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Ceilings {
    pub per_run: f64,
    pub total: f64,
}

impl Default for Ceilings {
    fn default() -> Self {
        Self {
            per_run: 2.0,
            total: 150.0,
        }
    }
}

/// The limits the bound is computed from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Limits {
    /// Model requests per run: the provider's loop ceiling.
    pub loop_iterations: u64,
    /// `max_tokens` per request.
    pub max_tokens: u64,
    pub tools: ToolLimits,
    /// Bytes of instructions, prompt, tool definitions and schema.
    pub request_bytes: u64,
    /// Room for the API's own framing of a request, which the spike cannot
    /// measure.
    pub overhead_bytes: u64,
    /// Framing around one tool answer in the conversation.
    pub wrapper_bytes: u64,
    /// The assumption: tool calls one response may carry.
    pub calls_per_exchange: u64,
}

impl Limits {
    pub const OVERHEAD_BYTES: u64 = 2048;
    pub const WRAPPER_BYTES: u64 = 64;
    pub const CALLS_PER_EXCHANGE: u64 = 4;

    /// Requests and tokens bounded, then priced.
    pub fn bound(&self, prices: &Prices) -> f64 {
        let answered = u64::from(self.tools.calls_per_run);
        let answer = self.tools.result_bytes as u64 + self.wrapper_bytes;
        let refusal = REFUSAL.len() as u64 + self.wrapper_bytes;
        let mut input_bytes = 0_u64;
        for request in 1..=self.loop_iterations {
            let earlier = request - 1;
            let calls = earlier * self.calls_per_exchange;
            let data = calls.min(answered);
            let refused = calls - data;
            input_bytes += self.overhead_bytes
                + self.request_bytes
                + earlier * self.max_tokens
                + data * answer
                + refused * refusal;
        }
        let output_tokens = self.loop_iterations * self.max_tokens;
        input_bytes as f64 * prices.dearest_input() / 1_000_000.0
            + output_tokens as f64 * prices.output / 1_000_000.0
    }

    /// Whether a run's calls fit the per-exchange assumption. Calls are
    /// counted per run, so this can only catch a run that made more calls
    /// than the assumption allows in all its exchanges together.
    pub fn assumption_held(&self, calls: u64) -> bool {
        calls <= self.loop_iterations.saturating_sub(1) * self.calls_per_exchange
    }
}

/// One investigation and what it cost.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Row {
    /// `scripted`, or the model a live run used.
    pub model: String,
    pub investigation: Investigation,
    /// `None` when a turn failed and reported no usage.
    pub cost_usd: Option<f64>,
    pub bound_usd: f64,
    /// What the ledger counts against the total ceiling: the cost, or the
    /// bound when the cost is unknown.
    pub charged_usd: f64,
    /// The calls stayed inside the per-exchange assumption, and the cost
    /// stayed under the bound.
    pub bound_held: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Ledger {
    pub rows: Vec<Row>,
}

impl Ledger {
    pub fn load(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading the ledger at {}", path.display()))?;
        serde_json::from_str(&text)
            .with_context(|| format!("the ledger at {} is not readable", path.display()))
    }

    /// Written whole after every run, through a temporary file, so a crash
    /// keeps every finished row.
    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let temporary = PathBuf::from(format!("{}.tmp", path.display()));
        std::fs::write(&temporary, serde_json::to_string_pretty(self)?)?;
        std::fs::rename(&temporary, path)?;
        Ok(())
    }

    pub fn charged(&self) -> f64 {
        self.rows.iter().map(|row| row.charged_usd).sum()
    }

    pub fn record(
        &mut self,
        model: &str,
        investigation: Investigation,
        prices: &Prices,
        limits: &Limits,
    ) -> &Row {
        let bound = limits.bound(prices);
        let cost = investigation.tokens.map(|tokens| prices.cost(tokens));
        let calls = u64::from(investigation.calls_answered + investigation.calls_refused);
        let bound_held = limits.assumption_held(calls) && cost.is_none_or(|cost| cost <= bound);
        self.rows.push(Row {
            model: model.to_owned(),
            investigation,
            cost_usd: cost,
            bound_usd: bound,
            charged_usd: cost.unwrap_or(bound),
            bound_held,
        });
        self.rows.last().expect("a row was just pushed")
    }
}

/// Refuse a live run whose bound breaks a ceiling, before it starts.
pub fn admit(
    ledger: &Ledger,
    prices: &Prices,
    limits: &Limits,
    ceilings: &Ceilings,
) -> Result<f64> {
    let bound = limits.bound(prices);
    if bound > ceilings.per_run {
        bail!(
            "one run could cost up to ${bound:.2}, over the ${:.2} per-run ceiling; \
             raise --per-run-ceiling or lower --max-tokens, --loop-iterations or the tool limits",
            ceilings.per_run
        );
    }
    let charged = ledger.charged();
    if charged + bound > ceilings.total {
        bail!(
            "the ledger has charged ${charged:.2}; one more run could reach ${:.2}, over the \
             ${:.2} total ceiling",
            charged + bound,
            ceilings.total
        );
    }
    Ok(bound)
}

/// A ledger row's score, recomputed from its brief and records so a
/// change to the scoring rules rescores old runs.
pub fn rescore(row: &Row) -> Option<Score> {
    let investigation = &row.investigation;
    let brief = investigation.brief.as_ref()?;
    Some(score(
        &case(investigation.case)?,
        brief,
        &investigation.records,
    ))
}

fn median(values: &mut [f64]) -> Option<f64> {
    values.sort_by(f64::total_cmp);
    let middle = values.len() / 2;
    match values.len() {
        0 => None,
        length if length % 2 == 1 => Some(values[middle]),
        _ => Some((values[middle - 1] + values[middle]) / 2.0),
    }
}

fn dollars(value: Option<f64>) -> String {
    value.map_or("-".to_owned(), |value| format!("${value:.4}"))
}

/// Every run, then a summary per case, for one model over one store.
fn group_report(model: &str, store: &str, rows: &[&Row]) -> String {
    let mut out = format!("## {model} over the {store} store\n\n");
    out.push_str(
        "| case | outcome | correct | calls | input | output | cost | bound | bound held | seconds |\n\
         | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |\n",
    );
    for row in rows {
        let investigation = &row.investigation;
        let tokens = investigation.tokens;
        out.push_str(&format!(
            "| {} | {} | {} | {}{} | {} | {} | {} | ${:.4} | {} | {:.1} |\n",
            investigation.case,
            investigation.outcome.as_str(),
            if correct(row) { "yes" } else { "no" },
            investigation.calls_answered,
            if investigation.calls_refused > 0 {
                format!(" (+{} refused)", investigation.calls_refused)
            } else {
                String::new()
            },
            tokens.map_or("?".to_owned(), |tokens| tokens.input.to_string()),
            tokens.map_or("?".to_owned(), |tokens| tokens.output.to_string()),
            row.cost_usd
                .map_or("unknown".to_owned(), |cost| format!("${cost:.4}")),
            row.bound_usd,
            if row.bound_held { "yes" } else { "NO" },
            investigation.wall_seconds,
        ));
    }

    out.push_str(
        "\n| case | runs | correct | whose time right | blocked | layer B failed | loop ceiling | other failure | median cost | worst cost |\n\
         | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |\n",
    );
    let mut cases: Vec<u8> = rows.iter().map(|row| row.investigation.case).collect();
    cases.sort_unstable();
    cases.dedup();
    let mut whose_time_right = 0;
    let mut all_costs = Vec::new();
    for id in cases {
        let runs: Vec<&&Row> = rows
            .iter()
            .filter(|row| row.investigation.case == id)
            .collect();
        let count = |outcome: Outcome| {
            runs.iter()
                .filter(|row| row.investigation.outcome == outcome)
                .count()
        };
        let right = runs
            .iter()
            .filter(|row| {
                row.investigation.outcome == Outcome::Grounded
                    && rescore(row).is_some_and(|score| score.whose_time)
            })
            .count();
        whose_time_right += right;
        let mut costs: Vec<f64> = runs.iter().filter_map(|row| row.cost_usd).collect();
        all_costs.extend(&costs);
        let worst = costs.iter().copied().reduce(f64::max);
        out.push_str(&format!(
            "| {id} | {} | {} | {right} | {} | {} | {} | {} | {} | {} |\n",
            runs.len(),
            runs.iter().filter(|row| correct(row)).count(),
            count(Outcome::GuardrailBlocked),
            count(Outcome::LayerBFailed),
            count(Outcome::LoopCeiling),
            count(Outcome::TurnFailed) + count(Outcome::Unparsable),
            dollars(median(&mut costs)),
            dollars(worst),
        ));
    }
    let unknown = rows.iter().filter(|row| row.cost_usd.is_none()).count();
    let worst = all_costs.iter().copied().reduce(f64::max);
    let spent: f64 = rows.iter().map(|row| row.charged_usd).sum();
    out.push_str(&format!(
        "\n{} runs: {} correct; whose time right in {whose_time_right} grounded briefs; \
         cost median {}, worst {}{}; ${spent:.4} charged.\n",
        rows.len(),
        rows.iter().filter(|row| correct(row)).count(),
        dollars(median(&mut all_costs)),
        dollars(worst),
        if unknown > 0 {
            format!(" ({unknown} runs of unknown cost, charged at their bound)")
        } else {
            String::new()
        },
    ));

    let failed: Vec<&&Row> = rows
        .iter()
        .filter(|row| row.investigation.outcome != Outcome::Grounded)
        .collect();
    if !failed.is_empty() {
        out.push_str("\nWhy briefs failed:\n\n");
        for row in failed {
            let investigation = &row.investigation;
            out.push_str(&format!(
                "- case {} ({}): {}\n",
                investigation.case,
                investigation.outcome.as_str(),
                investigation
                    .detail
                    .as_deref()
                    .unwrap_or("no detail")
                    .replace('\n', " ")
            ));
        }
    }
    out.push('\n');
    out
}

/// A run counts as correct only when its brief was grounded, so a reader
/// would have seen it, and scored correct from its typed fields.
fn correct(row: &Row) -> bool {
    row.investigation.outcome == Outcome::Grounded
        && rescore(row).is_some_and(|score| score.correct)
}

/// The ledger as Markdown: per model and store, every run and a summary
/// per case, then the total charged.
pub fn report(ledger: &Ledger) -> String {
    let mut groups: Vec<(&str, &str)> = ledger
        .rows
        .iter()
        .map(|row| (row.model.as_str(), row.investigation.store.as_str()))
        .collect();
    groups.sort_unstable();
    groups.dedup();
    let mut out = String::new();
    for (model, store) in groups {
        let rows: Vec<&Row> = ledger
            .rows
            .iter()
            .filter(|row| row.model == model && row.investigation.store == store)
            .collect();
        out.push_str(&group_report(model, store, &rows));
    }
    out.push_str(&format!(
        "Ledger total charged: ${:.4} over {} runs.\n",
        ledger.charged(),
        ledger.rows.len()
    ));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scenario::{agents, facts::StoreKind};

    /// Claude Sonnet 5.5 and Claude Opus 5.5 list prices per million
    /// tokens (5-minute cache writes), used only to check the arithmetic;
    /// live runs take prices from the operator.
    const SONNET: Prices = Prices {
        input: 2.0,
        output: 10.0,
        cache_write: 2.5,
        cache_read: 0.10,
    };
    const OPUS: Prices = Prices {
        input: 4.0,
        output: 20.0,
        cache_write: 5.0,
        cache_read: 0.20,
    };

    fn limits() -> Limits {
        Limits {
            loop_iterations: 6,
            max_tokens: 8192,
            tools: ToolLimits::default(),
            request_bytes: 12_000,
            overhead_bytes: Limits::OVERHEAD_BYTES,
            wrapper_bytes: Limits::WRAPPER_BYTES,
            calls_per_exchange: Limits::CALLS_PER_EXCHANGE,
        }
    }

    #[test]
    fn the_bound_counts_every_request_by_hand() {
        let limits = Limits {
            loop_iterations: 2,
            max_tokens: 100,
            tools: ToolLimits {
                calls_per_run: 1,
                result_bytes: 1000,
                rows: 25,
            },
            request_bytes: 500,
            overhead_bytes: 10,
            wrapper_bytes: 5,
            calls_per_exchange: 2,
        };
        let prices = Prices {
            input: 1.0,
            output: 2.0,
            cache_write: 1.5,
            cache_read: 0.1,
        };
        // Request 1: 10 + 500. Request 2: 10 + 500 + 100 + one answer
        // (1000 + 5) + one refusal (REFUSAL + 5).
        let input = 510 + 610 + 1005 + REFUSAL.len() as u64 + 5;
        let expected = input as f64 * 1.5 / 1e6 + 200.0 * 2.0 / 1e6;
        assert!((limits.bound(&prices) - expected).abs() < 1e-12);
    }

    #[test]
    fn the_default_limits_admit_sonnet_and_refuse_opus_at_two_dollars() {
        let ceilings = Ceilings::default();
        let ledger = Ledger::default();
        assert!(admit(&ledger, &SONNET, &limits(), &ceilings).is_ok());
        let refusal = admit(&ledger, &OPUS, &limits(), &ceilings)
            .expect_err("opus breaks the per-run ceiling");
        assert!(refusal.to_string().contains("per-run ceiling"));
    }

    #[test]
    fn the_total_ceiling_counts_unknown_spend_at_its_bound() {
        let mut ledger = Ledger::default();
        let bound = limits().bound(&SONNET);
        let ceilings = Ceilings {
            per_run: 2.0,
            total: bound * 2.5,
        };
        for _ in 0..2 {
            ledger.rows.push(Row {
                model: "m".to_owned(),
                investigation: serde_json::from_value(serde_json::json!({
                    "case": 1, "store": "memory", "run_id": null, "outcome": "turn_failed",
                    "detail": null, "raw_text": null, "brief": null, "grounded": null,
                    "score": null, "records": {}, "calls_answered": 0, "calls_refused": 0,
                    "turns": 1, "turn_errors": [], "tokens": null, "wall_seconds": 1.0
                }))
                .expect("row"),
                cost_usd: None,
                bound_usd: bound,
                charged_usd: bound,
                bound_held: true,
            });
        }
        let refusal = admit(&ledger, &SONNET, &limits(), &ceilings)
            .expect_err("a third run could pass the total");
        assert!(refusal.to_string().contains("total ceiling"));
    }

    /// The claim the README makes, with the spike's real request size.
    #[test]
    fn the_real_requests_keep_sonnet_under_two_dollars_and_not_opus() {
        for kind in [StoreKind::Memory, StoreKind::Sql] {
            let limits = Limits {
                request_bytes: agents::request_bytes(kind) as u64,
                ..limits()
            };
            assert!(
                limits.bound(&SONNET) < 2.0,
                "{kind:?}: {}",
                limits.bound(&SONNET)
            );
            assert!(
                limits.bound(&OPUS) > 2.0,
                "{kind:?}: {}",
                limits.bound(&OPUS)
            );
        }
    }

    /// The stored score and the grounded prose are ignored: the report
    /// rescores the typed brief against its case.
    #[test]
    fn the_report_scores_from_typed_fields_only() {
        let investigation: Investigation = serde_json::from_value(serde_json::json!({
            "case": 5, "store": "memory", "run_id": "r", "outcome": "grounded",
            "detail": null, "raw_text": null,
            "brief": {
                "verdict": "nothing_late", "headline": "Nothing is late.",
                "steps": [], "not_checked": [], "next_step": null
            },
            "grounded": {
                "verdict": "late", "headline": "Everything is late.",
                "steps": [], "next_step": null
            },
            "score": {
                "verdict": false, "whose_time": false, "not_checked": false,
                "cause_from_deploy": null, "correct": false
            },
            "records": {}, "calls_answered": 2, "calls_refused": 0,
            "turns": 1, "turn_errors": [], "tokens": null, "wall_seconds": 1.0
        }))
        .expect("row");
        let row = Row {
            model: "m".to_owned(),
            investigation,
            cost_usd: Some(0.1),
            bound_usd: 1.0,
            charged_usd: 0.1,
            bound_held: true,
        };
        assert!(correct(&row));
        let ledger = Ledger { rows: vec![row] };
        assert!(
            report(&ledger).contains("| 5 | 1 | 1 | 1 |"),
            "{}",
            report(&ledger)
        );
    }

    #[test]
    fn costs_price_the_four_counts_apart() {
        let tokens = Tokens {
            input: 1_000_000,
            output: 1_000_000,
            cache_read: 1_000_000,
            cache_write: 1_000_000,
        };
        assert!((SONNET.cost(tokens) - (2.0 + 10.0 + 0.10 + 2.5)).abs() < 1e-9);
    }
}

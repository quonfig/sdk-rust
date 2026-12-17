//! The per-tick expectation step and the run report (ITD chaos/README.md,
//! "Timeline rules"), ported from sdk-go `stepChaosExpectation`,
//! `finishChaosExpectation`, `chaosSkipTally` and `reportChaosExpectation`.

use std::time::Duration;

use super::expr::{ExprResult, RiseBaselines, SkipNote, Verdict, join_skip_notes};
use super::probe::RunnerState;
use super::scenario::Expectation;

/// One expectation's progress through the eval loop.
#[derive(Clone, Debug, Default)]
pub(crate) struct ExpState {
    pub(crate) exp: Expectation,
    /// Offset from t=0 of the tick that started the hold that passed.
    pub(crate) hit_at: Duration,
    /// Offset from t=0 at which the current hold started.
    pub(crate) held_since: Option<Duration>,
    pub(crate) passed: bool,
    /// `within_ms` elapsed without a pass.
    pub(crate) failed: bool,
    /// The rig cannot evaluate it (a whole-expression `server_metric`).
    pub(crate) skipped: bool,
    pub(crate) last_reason: String,
    pub(crate) skip_notes: Vec<SkipNote>,
    /// `sdkMetricRise` baselines of the current hold.
    pub(crate) rise: RiseBaselines,

    // Timeline rule 5 (not_applicable: no_client_object_while_init_pending).
    /// Ticks with no client object while init was pending.
    pub(crate) na_ticks: u32,
    /// Some tick held a client object while init was pending, which makes
    /// the expectation evaluate normally for the whole window.
    pub(crate) client_while_pending: bool,
    /// The terminal NOT_APPLICABLE status.
    pub(crate) not_applicable: bool,
}

impl ExpState {
    pub(crate) fn new(exp: Expectation) -> Self {
        Self {
            exp,
            ..Self::default()
        }
    }

    pub(crate) fn terminal(&self) -> bool {
        self.passed || self.failed || self.skipped || self.not_applicable
    }

    /// A finished expectation's reported status.
    pub(crate) fn verdict(&self) -> Verdict {
        if self.passed {
            Verdict::Pass
        } else if self.skipped {
            Verdict::Skipped
        } else if self.not_applicable {
            Verdict::NotApplicable
        } else {
            Verdict::Fail
        }
    }
}

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

/// Advances one non-terminal expectation by one tick. `elapsed` is the
/// tick's offset from t=0, `rs` the runner's state at the tick, and `eval`
/// evaluates the expectation's assert against the probe (handed the
/// expectation's `sdkMetricRise` baselines).
pub(crate) fn step(
    s: &mut ExpState,
    elapsed: Duration,
    rs: &RunnerState,
    eval: impl FnOnce(&mut RiseBaselines) -> ExprResult,
) {
    if s.terminal() {
        return;
    }
    // Rule 5: a tick with no client object while init is pending is not
    // applicable, unless some tick already held a client object while
    // pending (then the whole window is evaluated normally).
    let mut na_tick = false;
    if s.exp.not_applicable.is_some() && rs.init_state == "pending" {
        if rs.has_client {
            s.client_while_pending = true;
        } else if !s.client_while_pending {
            na_tick = true;
        }
    }
    s.rise.holding = s.held_since.is_some();
    // Rule 1: before after_ms there is no evaluation: no PASS, no hold
    // start, not terminal. SKIPPED is a property of the expression's shape,
    // not of time, so a skipped-shape row is still reported SKIPPED; that is
    // the only result honored before after_ms.
    if elapsed < ms(s.exp.after_ms) {
        if na_tick {
            return;
        }
        let r = eval(&mut s.rise);
        if r.verdict == Verdict::Skipped {
            s.last_reason = r.why;
            s.skip_notes = r.skipped;
            s.skipped = true;
        }
        return;
    }
    let past_within = elapsed > ms(s.exp.within_ms);
    if na_tick {
        // Neither starts nor resets the hold, and is not a failure.
        s.na_ticks += 1;
        if past_within {
            finish(s);
        }
        return;
    }
    let r = eval(&mut s.rise);
    s.last_reason = r.why;
    s.skip_notes = r.skipped;
    match r.verdict {
        Verdict::Skipped => {
            s.skipped = true;
            return;
        }
        Verdict::Pass => {
            let since = *s.held_since.get_or_insert(elapsed);
            if s.exp.must_hold_for_ms == 0 || elapsed - since >= ms(s.exp.must_hold_for_ms) {
                s.passed = true;
                s.hit_at = since;
            }
        }
        _ => s.held_since = None,
    }
    // Definitive result: within_ms has elapsed and we either never hit, or
    // hit but never held long enough.
    if !s.passed && past_within {
        finish(s);
    }
}

/// Closes an expectation that has not passed or been skipped:
/// NOT_APPLICABLE when it declares `not_applicable`, the declared state
/// occurred and no tick ever held a client object while pending;
/// otherwise FAIL. A no-op on a terminal expectation.
pub(crate) fn finish(s: &mut ExpState) {
    if s.terminal() {
        return;
    }
    if s.exp.not_applicable.is_some() && s.na_ticks > 0 && !s.client_while_pending {
        s.not_applicable = true;
        return;
    }
    s.failed = true;
}

/// The run's output: report lines, and whether any expectation failed.
#[derive(Clone, Debug, Default)]
pub(crate) struct Report {
    pub(crate) lines: Vec<String>,
    pub(crate) failed: bool,
}

/// Every skipped leaf across one chaos run, for one summary at the end.
#[derive(Clone, Debug, Default)]
pub(crate) struct SkipTally {
    order: Vec<String>,
    counts: std::collections::HashMap<String, usize>,
    reasons: std::collections::HashMap<String, String>,
    /// Expectations that finished NOT_APPLICABLE, reported on their own.
    pub(crate) not_applicable: usize,
}

impl SkipTally {
    pub(crate) fn record(&mut self, notes: &[SkipNote]) {
        for n in notes {
            if !self.counts.contains_key(&n.expr) {
                self.order.push(n.expr.clone());
                self.reasons.insert(n.expr.clone(), n.reason.clone());
            }
            *self.counts.entry(n.expr.clone()).or_default() += 1;
        }
    }

    pub(crate) fn count(&self, expr: &str) -> usize {
        self.counts.get(expr).copied().unwrap_or_default()
    }

    /// The run-end tally. Always printed, so "no skips" is visible too.
    pub(crate) fn report(&self, out: &mut Report) {
        let total: usize = self.counts.values().sum();
        out.lines.push(format!(
            "skipped expressions: {total} occurrence(s) of {} distinct expression(s)",
            self.order.len()
        ));
        for e in &self.order {
            out.lines.push(format!(
                "  SKIPPED x{}  {e} — {}",
                self.counts[e], self.reasons[e]
            ));
        }
        out.lines
            .push(format!("not applicable: {}", self.not_applicable));
    }
}

/// Reports one finished expectation and records its skipped leaves. FAIL
/// marks the report failed; SKIP is logged with its reason and never counts
/// as PASS; NOT_APPLICABLE is logged with the scenario's reason and counted
/// on its own.
pub(crate) fn report_expectation(
    out: &mut Report,
    tally: &mut SkipTally,
    idx: usize,
    s: &ExpState,
) {
    tally.record(&s.skip_notes);
    let e = &s.exp;
    let head = format!(
        "exp[{idx}] within={}ms hold={}ms: {}",
        e.within_ms, e.must_hold_for_ms, e.assert
    );
    match s.verdict() {
        Verdict::NotApplicable => {
            tally.not_applicable += 1;
            let (when, reason) = e
                .not_applicable
                .as_ref()
                .map_or(("", ""), |n| (n.when.as_str(), n.reason.as_str()));
            out.lines
                .push(format!("NOT_APPLICABLE  {head}  — {when}: {reason}"));
        }
        Verdict::Pass => {
            let suffix = if s.skip_notes.is_empty() {
                String::new()
            } else {
                format!("  [skipped leaf: {}]", join_skip_notes(&s.skip_notes))
            };
            out.lines
                .push(format!("PASS  {head}  (hit at {:?}){suffix}", s.hit_at));
        }
        Verdict::Skipped => out.lines.push(format!("SKIP  {head}  — {}", s.last_reason)),
        Verdict::Fail => {
            out.failed = true;
            out.lines
                .push(format!("FAIL  {head}  — last reason: {}", s.last_reason));
        }
    }
}

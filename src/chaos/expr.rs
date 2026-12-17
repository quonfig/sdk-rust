//! The chaos assertion vocabulary (ITD chaos/README.md), ported from sdk-go
//! `chaos_helpers_test.go` `evaluate`/`evalLeaf`.
//!
//! No full parser: a fixed set of leaf shapes joined by ` OR ` (lowest
//! precedence) and ` AND `. No shipped scenario uses parentheses.

use std::collections::HashMap;
use std::sync::LazyLock;
use std::time::{SystemTime, UNIX_EPOCH};

use regex::Regex;

use super::probe::Probe;

/// The tri-state outcome of an assert expression, plus the finished-only
/// `NotApplicable` status.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    Fail,
    Pass,
    /// The rig cannot evaluate the expression, for a stated reason. A
    /// standalone skipped expectation is reported SKIPPED, never PASS.
    /// Inside AND/OR a skipped leaf is neutral: it neither satisfies nor
    /// fails the compound, and the other leaves are still enforced.
    Skipped,
    /// A finished expectation's status only, never an expression's: the
    /// declared `not_applicable` state held for its whole window (Timeline
    /// rule 5). Never counted as PASS, never labelled SKIPPED.
    NotApplicable,
}

impl std::fmt::Display for Verdict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Fail => "fail",
            Self::Pass => "pass",
            Self::Skipped => "skipped",
            Self::NotApplicable => "not applicable",
        })
    }
}

/// One leaf the rig skipped, and why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SkipNote {
    pub(crate) expr: String,
    pub(crate) reason: String,
}

impl std::fmt::Display for SkipNote {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} — SKIPPED: {}", self.expr, self.reason)
    }
}

/// What [`evaluate`] returns: the verdict, a reason for FAIL/SKIP logging,
/// and every skipped leaf met (also on a PASS of a compound, so the report
/// can show which leaves were not checked).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ExprResult {
    pub(crate) verdict: Verdict,
    pub(crate) why: String,
    pub(crate) skipped: Vec<SkipNote>,
}

impl ExprResult {
    pub(crate) fn pass() -> Self {
        Self::leaf(true, String::new())
    }

    pub(crate) fn fail(why: impl Into<String>) -> Self {
        Self::leaf(false, why.into())
    }

    fn leaf(ok: bool, why: String) -> Self {
        Self {
            verdict: if ok { Verdict::Pass } else { Verdict::Fail },
            why,
            skipped: Vec::new(),
        }
    }

    fn skip(expr: &str, reason: &str) -> Self {
        let note = SkipNote {
            expr: expr.to_owned(),
            reason: reason.to_owned(),
        };
        Self {
            verdict: Verdict::Skipped,
            why: note.to_string(),
            skipped: vec![note],
        }
    }
}

/// Why `server_metric(...)` is skipped rather than evaluated (Go
/// `serverMetricSkipReason`, qfg-goi1.1.1). It used to be stubbed to 0,
/// which made every `server_metric(...) == 0` pass without checking.
pub(crate) const SERVER_METRIC_SKIP_REASON: &str = "server-side metric; api-delivery exports metrics via OTLP push only, \
     no scrape endpoint in the rig; server lag is covered by the staging drill qfg-47c2.19 \
     and the QuonfigSubscriberLagHigh alert";

/// Baselines for `client.sdkMetricRise(name)`: the metric's value when the
/// expectation's current hold started. The step owns one per expectation.
#[derive(Clone, Debug, Default)]
pub(crate) struct RiseBaselines {
    /// A hold is running: rises are measured from `base`. Otherwise every
    /// rise leaf re-takes its baseline (and so reads 0).
    pub(crate) holding: bool,
    pub(crate) base: HashMap<String, f64>,
}

/// What an expression is evaluated against.
pub(crate) struct EvalCtx<'a> {
    pub(crate) probe: &'a Probe,
    pub(crate) rise: Option<&'a mut RiseBaselines>,
}

impl<'a> EvalCtx<'a> {
    pub(crate) fn new(probe: &'a Probe) -> Self {
        Self { probe, rise: None }
    }
}

/// Evaluates one assert string against the probe's current state.
pub(crate) fn evaluate(expr: &str, ec: &mut EvalCtx<'_>) -> ExprResult {
    let expr = expr.trim();
    if expr.is_empty() {
        return ExprResult::pass();
    }
    let ors = split_outside_literals(expr, " OR ");
    if ors.len() > 1 {
        let (mut reasons, mut skipped, mut any_fail) = (Vec::new(), Vec::new(), false);
        for part in ors {
            let r = evaluate(part, ec);
            skipped.extend(r.skipped);
            match r.verdict {
                Verdict::Pass => {
                    return ExprResult {
                        verdict: Verdict::Pass,
                        why: String::new(),
                        skipped,
                    };
                }
                Verdict::Fail => {
                    any_fail = true;
                    reasons.push(r.why);
                }
                _ => {}
            }
        }
        if any_fail {
            return ExprResult {
                verdict: Verdict::Fail,
                why: format!("OR: {}", reasons.join(" | ")),
                skipped,
            };
        }
        return ExprResult {
            verdict: Verdict::Skipped,
            why: join_skip_notes(&skipped),
            skipped,
        };
    }
    let ands = split_outside_literals(expr, " AND ");
    if ands.len() > 1 {
        let (mut skipped, mut any_pass) = (Vec::new(), false);
        for part in ands {
            let r = evaluate(part, ec);
            skipped.extend(r.skipped);
            match r.verdict {
                Verdict::Fail => {
                    return ExprResult {
                        verdict: Verdict::Fail,
                        why: format!("AND: {}", r.why),
                        skipped,
                    };
                }
                Verdict::Pass => any_pass = true,
                _ => {}
            }
        }
        if any_pass {
            return ExprResult {
                verdict: Verdict::Pass,
                why: String::new(),
                skipped,
            };
        }
        return ExprResult {
            verdict: Verdict::Skipped,
            why: join_skip_notes(&skipped),
            skipped,
        };
    }
    eval_leaf(expr, ec)
}

pub(crate) fn join_skip_notes(notes: &[SkipNote]) -> String {
    notes
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(" | ")
}

/// Splits `expr` on `sep`, ignoring occurrences inside a single-quoted
/// string or a `/regex/` literal (Go `splitOutsideQuotesAndRegex`).
pub(crate) fn split_outside_literals<'e>(expr: &'e str, sep: &str) -> Vec<&'e str> {
    let b = expr.as_bytes();
    let (mut out, mut in_sq, mut in_re, mut start, mut i) = (Vec::new(), false, false, 0, 0);
    while i < b.len() {
        match b[i] {
            b'\'' if !in_re => in_sq = !in_sq,
            b'/' if !in_sq => in_re = !in_re,
            _ => {}
        }
        if !in_sq && !in_re && expr[i..].starts_with(sep) {
            out.push(&expr[start..i]);
            start = i + sep.len();
            i += sep.len();
            continue;
        }
        i += 1;
    }
    out.push(&expr[start..]);
    out
}

fn re(src: &str) -> Regex {
    Regex::new(src).expect("chaos vocabulary regex")
}

const CMP: &str = r"(>=|<=|==|!=|<|>)";

static CONN_STATE: LazyLock<Regex> =
    LazyLock::new(|| re(r"^client\.connectionState\(\)\s*(==|!=)\s*'([^']+)'$"));
static FALLBACK: LazyLock<Regex> =
    LazyLock::new(|| re(r"^client\.fallbackPollerActive\(\)\s*==\s*(true|false)$"));
static PROC_ALIVE: LazyLock<Regex> =
    LazyLock::new(|| re(r"^client\.processStillAlive\(\)\s*==\s*(true|false)$"));
static LAST_REFRESH: LazyLock<Regex> = LazyLock::new(|| {
    re(r"^client\.lastSuccessfulRefresh\(\)\s*(>=|>|<=|<|==)\s*\(now\(\)\s*-\s*(\d+)\)$")
});
static SDK_METRIC: LazyLock<Regex> = LazyLock::new(|| {
    re(&format!(
        r"^client\.sdkMetric\(\s*'([^']+)'\s*(?:,\s*(layer|callback)=\s*'([^']+)'\s*)?\)\s*{CMP}\s*(\d+)$"
    ))
});
static SDK_METRIC_RISE: LazyLock<Regex> = LazyLock::new(|| {
    re(&format!(
        r"^client\.sdkMetricRise\(\s*'([^']+)'\s*\)\s*{CMP}\s*(\d+)$"
    ))
});
static SERVER_METRIC: LazyLock<Regex> = LazyLock::new(|| {
    re(&format!(
        r"^server_metric\(\s*'([^']+)'\s*\)\s*{CMP}\s*(\d+)$"
    ))
});
static SDK_LOG: LazyLock<Regex> = LazyLock::new(|| {
    re(&format!(
        r"^client\.sdkLog\(\s*'([^']+)'\s*,\s*/(.+)/(i?)\s*\)\s*{CMP}\s*(\d+)$"
    ))
});
static INIT_STATE: LazyLock<Regex> =
    LazyLock::new(|| re(r"^client\.initState\(\)\s*(==|!=)\s*'([^']*)'$"));
static GET_STRING: LazyLock<Regex> = LazyLock::new(|| {
    re(r"^client\.getString\(\s*'([^']*)'\s*,\s*'([^']*)'\s*\)\s*(==|!=)\s*'([^']*)'$")
});
static READY_EVENTS: LazyLock<Regex> =
    LazyLock::new(|| re(&format!(r"^client\.readyEventCount\(\)\s*{CMP}\s*(\d+)$")));
static READY: LazyLock<Regex> = LazyLock::new(|| re(r"^client\.ready\(\)\s*==\s*(true|false)$"));
static RESOLVED_FROM: LazyLock<Regex> =
    LazyLock::new(|| re(r"^client\.resolvedFrom\(\)\s*(==|!=)\s*'([^']+)'$"));
static HELD_GEN: LazyLock<Regex> =
    LazyLock::new(|| re(&format!(r"^client\.heldGeneration\(\)\s*{CMP}\s*(-?\d+)$")));
static INSTALL_COUNT: LazyLock<Regex> = LazyLock::new(|| {
    re(&format!(
        r"^client\.configInstallCount\(\)\s*{CMP}\s*(-?\d+)$"
    ))
});
static SSE_FAILOVER: LazyLock<Regex> =
    LazyLock::new(|| re(r"^client\.sseFailedOverToSecondary\(\)\s*==\s*(true|false)$"));

fn cmp<T: PartialOrd>(op: &str, a: T, b: T) -> bool {
    match op {
        "==" => a == b,
        "!=" => a != b,
        "<" => a < b,
        "<=" => a <= b,
        ">" => a > b,
        ">=" => a >= b,
        _ => false,
    }
}

fn eq_op(op: &str, equal: bool) -> bool {
    equal == (op == "==")
}

/// A number literal from the expression, or the leaf's failure: an
/// out-of-range literal must never read as 0 and pass vacuously.
macro_rules! int {
    ($s:expr) => {
        match ($s).parse::<i64>() {
            Ok(n) => n,
            Err(_) => {
                return ExprResult::fail(format!("number {:?} is out of range", $s));
            }
        }
    };
}

#[allow(clippy::too_many_lines)] // one arm per vocabulary shape, as in Go
fn eval_leaf(expr: &str, ec: &mut EvalCtx<'_>) -> ExprResult {
    let expr = expr.trim();
    let p = ec.probe;
    let no_client = |e: &dyn std::fmt::Display| ExprResult::fail(format!("{expr}: {e}"));

    if let Some(m) = CONN_STATE.captures(expr) {
        return match p.connection_state() {
            Ok(got) => {
                let ok = eq_op(&m[1], got == &m[2]);
                ExprResult::leaf(ok, format!("connectionState={got} {} {}", &m[1], &m[2]))
            }
            Err(e) => no_client(&e),
        };
    }
    if let Some(m) = READY.captures(expr) {
        return match p.ready() {
            Ok(got) => ExprResult::leaf(
                got == (&m[1] == "true"),
                format!("ready={got} want {}", &m[1]),
            ),
            Err(e) => no_client(&e),
        };
    }
    if let Some(m) = RESOLVED_FROM.captures(expr) {
        return match p.resolved_from() {
            Ok(got) => ExprResult::leaf(
                eq_op(&m[1], got == &m[2]),
                format!("resolvedFrom={got:?} {} {:?}", &m[1], &m[2]),
            ),
            Err(e) => no_client(&e),
        };
    }
    if let Some(m) = HELD_GEN.captures(expr) {
        return match p.held_generation() {
            Ok(got) => ExprResult::leaf(
                cmp(&m[1], got, int!(&m[2])),
                format!("heldGeneration={got} {} {}", &m[1], &m[2]),
            ),
            Err(e) => no_client(&e),
        };
    }
    if let Some(m) = INSTALL_COUNT.captures(expr) {
        return match p.config_install_count() {
            Ok(got) => ExprResult::leaf(
                cmp(&m[1], got, int!(&m[2])),
                format!("configInstallCount={got} {} {}", &m[1], &m[2]),
            ),
            Err(e) => no_client(&e),
        };
    }
    if let Some(m) = SSE_FAILOVER.captures(expr) {
        return match p.sse_failed_over_to_secondary() {
            Ok(got) => ExprResult::leaf(
                got == (&m[1] == "true"),
                format!("sseFailedOverToSecondary={got} want {}", &m[1]),
            ),
            Err(e) => no_client(&e),
        };
    }
    if let Some(m) = FALLBACK.captures(expr) {
        return match p.fallback_poller_active() {
            Ok(got) => ExprResult::leaf(
                got == (&m[1] == "true"),
                format!("fallbackPollerActive={got} want {}", &m[1]),
            ),
            Err(e) => no_client(&e),
        };
    }
    if let Some(m) = PROC_ALIVE.captures(expr) {
        return match p.process_still_alive() {
            Ok(got) => ExprResult::leaf(
                got == (&m[1] == "true"),
                format!("processStillAlive={got} want {}", &m[1]),
            ),
            Err(e) => no_client(&e),
        };
    }
    if let Some(m) = LAST_REFRESH.captures(expr) {
        return match p.last_successful_refresh_ms() {
            Ok(last) => {
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
                let threshold = now - int!(&m[2]);
                ExprResult::leaf(
                    cmp(&m[1], last, threshold),
                    format!(
                        "lastSuccessfulRefresh={last} {} (now()-{})={threshold}",
                        &m[1], &m[2]
                    ),
                )
            }
            Err(e) => no_client(&e),
        };
    }
    if let Some(m) = SDK_METRIC.captures(expr) {
        let (label, value) = (
            m.get(2).map_or("", |x| x.as_str()),
            m.get(3).map_or("", |x| x.as_str()),
        );
        return match p.sdk_metric(&m[1], label, value) {
            Err(e) => no_client(&e),
            Ok(None) => ExprResult::fail(format!(
                "unknown sdkMetric {:?}: the chaos probe does not implement it",
                &m[1]
            )),
            Ok(Some(got)) => {
                let want = int!(&m[5]) as f64;
                ExprResult::leaf(
                    cmp(&m[4], got, want),
                    format!(
                        "sdkMetric({},{label}={value})={got} {} {want}",
                        &m[1], &m[4]
                    ),
                )
            }
        };
    }
    if let Some(m) = SDK_METRIC_RISE.captures(expr) {
        return eval_rise(expr, &m[1], &m[2], int!(&m[3]) as f64, ec);
    }
    if SERVER_METRIC.is_match(expr) {
        return ExprResult::skip(expr, SERVER_METRIC_SKIP_REASON);
    }
    if let Some(m) = SDK_LOG.captures(expr) {
        let (level, pattern, flags) = (&m[1], &m[2], &m[3]);
        let src = if flags == "i" {
            format!("(?i){pattern}")
        } else {
            pattern.to_owned()
        };
        let Ok(rx) = Regex::new(&src) else {
            return ExprResult::fail(format!("bad regex {pattern:?}"));
        };
        let Some(lvl) = log_level(level) else {
            return ExprResult::fail(format!("unknown log level {level:?}"));
        };
        let n = i64::try_from(p.sdk_log_matches(lvl, &rx)).unwrap_or(i64::MAX);
        return ExprResult::leaf(
            cmp(&m[4], n, int!(&m[5])),
            format!("sdkLog({level},/{pattern}/{flags})={n} {} {}", &m[4], &m[5]),
        );
    }
    if let Some(m) = INIT_STATE.captures(expr) {
        let got = p.init_state();
        return ExprResult::leaf(
            eq_op(&m[1], got == m[2]),
            format!("initState={got:?} {} {:?}", &m[1], &m[2]),
        );
    }
    if let Some(m) = GET_STRING.captures(expr) {
        return match p.get_string(&m[1], &m[2]) {
            Ok(got) => ExprResult::leaf(
                eq_op(&m[3], got == m[4]),
                format!("getString({})={got:?} {} {:?}", &m[1], &m[3], &m[4]),
            ),
            Err(e) => no_client(&e),
        };
    }
    if let Some(m) = READY_EVENTS.captures(expr) {
        let got = i64::try_from(p.ready_event_count()).unwrap_or(i64::MAX);
        return ExprResult::leaf(
            cmp(&m[1], got, int!(&m[2])),
            format!("readyEventCount={got} {} {}", &m[1], &m[2]),
        );
    }
    ExprResult::fail(format!("unrecognized expression: {expr}"))
}

/// `client.sdkMetricRise(name) <op> n`: the rise of `name` since the
/// expectation's current hold started (ITD chaos/README.md). Outside a hold
/// the leaf re-takes its baseline, so it reads 0; a hold then measures from
/// the value at its first tick. Evaluated with no step (no baselines) it
/// also reads 0. A metric the SDK does not count is SKIPPED with the
/// reason, as the README asks, never compared against a silent 0.
fn eval_rise(expr: &str, name: &str, op: &str, want: f64, ec: &mut EvalCtx<'_>) -> ExprResult {
    let current = match ec.probe.sdk_metric(name, "", "") {
        Err(e) => return ExprResult::fail(format!("{expr}: {e}")),
        Ok(None) => {
            return ExprResult::skip(
                expr,
                &format!("sdk-rust does not count {name}, so its rise cannot be measured"),
            );
        }
        Ok(Some(v)) => v,
    };
    let rise = match ec.rise.as_deref_mut() {
        Some(b) if b.holding => current - *b.base.entry(name.to_owned()).or_insert(current),
        Some(b) => {
            b.base.insert(name.to_owned(), current);
            0.0
        }
        None => 0.0,
    };
    ExprResult::leaf(
        cmp(op, rise, want),
        format!("sdkMetricRise({name})={rise} {op} {want}"),
    )
}

/// A scenario log level (`'warn'`, `'error'`, ...) as a `log::Level`.
fn log_level(level: &str) -> Option<log::Level> {
    match level.to_ascii_lowercase().as_str() {
        "error" => Some(log::Level::Error),
        "warn" | "warning" => Some(log::Level::Warn),
        "info" => Some(log::Level::Info),
        "debug" => Some(log::Level::Debug),
        "trace" => Some(log::Level::Trace),
        _ => None,
    }
}

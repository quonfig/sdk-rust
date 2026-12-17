//! Pure harness unit tests: the expression evaluator, the per-tick step,
//! the scenario loader and event validation. Ported from sdk-go
//! `chaos_expr_test.go`, `chaos_step_test.go`, `chaos_event_validate_test.go`,
//! `chaos_init_vocab_test.go` and `chaos_not_applicable_test.go`. They need
//! no toxiproxy or api-delivery; a probe that needs a client object gets a
//! datadir client.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use super::events::{validate_events, validate_failover_events};
use super::expr::{
    EvalCtx, ExprResult, RiseBaselines, SERVER_METRIC_SKIP_REASON, SkipNote, Verdict, evaluate,
    split_outside_literals,
};
use super::probe::{Probe, RunnerState};
use super::scenario::{
    Event, Expectation, Inject, NaWhen, NotApplicable, Process, Toxic, parse_scenario,
};
use super::step::{ExpState, Report, SkipTally, finish, report_expectation, step};
use crate::Client;
use crate::delivery::supervisor::{Supervisor, SupervisorConfig};
use crate::workspace::tests::{TempDir, write_workspace};

const TICK: Duration = Duration::from_millis(200);
const LAG_EXPR: &str = "server_metric('quonfig_subscriber_lag_seconds') == 0";

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

/// A datadir client (Go uses a zero `&Client{}`) holding
/// `config.with.only.default.env.row`, with an optional `on_config_update`.
fn datadir_client(cb: Option<Box<dyn Fn() + Send + Sync>>) -> (TempDir, Client) {
    client_holding("config.with.only.default.env.row", cb)
}

/// A datadir client whose only config is `key`.
fn client_holding(key: &str, cb: Option<Box<dyn Fn() + Send + Sync>>) -> (TempDir, Client) {
    let doc = format!(
        r#"{{"id":"1","key":"{key}","type":"config","valueType":"string","default":{{"rules":[{{"criteria":[{{"operator":"ALWAYS_TRUE"}}],"value":{{"type":"string","value":"hello from no env row"}}}}]}}}}"#
    );
    let dir = write_workspace(&[(&format!("configs/{key}.json"), &doc)]);
    let mut b = Client::builder()
        .with_bootstrap_env(crate::env::BootstrapEnv::Map(Arc::default()))
        .datadir(dir.path())
        .environment("Production");
    if let Some(cb) = cb {
        b = b.on_config_update(cb);
    }
    (dir, b.build().expect("datadir client"))
}

fn eval(expr: &str, p: &Probe) -> ExprResult {
    evaluate(expr, &mut EvalCtx::new(p))
}

fn exp(after: u64, within: u64, hold: u64) -> Expectation {
    Expectation {
        after_ms: after,
        within_ms: within,
        must_hold_for_ms: hold,
        assert: "x".into(),
        ..Expectation::default()
    }
}

// --- expression evaluator (chaos_expr_test.go) ----------------------------

/// server_metric used to be stubbed to 0, so `== 0` passed without checking
/// anything. It must be SKIPPED, with the reason.
#[test]
fn server_metric_is_skipped_not_silent_zero() {
    let p = Probe::new();
    for expr in [
        LAG_EXPR,
        "server_metric('quonfig_subscriber_lag_seconds') > 60",
    ] {
        let r = eval(expr, &p);
        assert_eq!(r.verdict, Verdict::Skipped, "{expr}: {}", r.why);
        for want in ["SKIPPED", "OTLP", "qfg-47c2.19"] {
            assert!(r.why.contains(want), "{expr}: skip reason {:?}", r.why);
        }
        assert_eq!(
            r.skipped,
            vec![SkipNote {
                expr: expr.into(),
                reason: SERVER_METRIC_SKIP_REASON.into()
            }]
        );
    }
}

/// In a compound (scenario 02), the skipped leaf is neutral and the other
/// leaf is still enforced.
#[test]
fn skipped_leaf_is_neutral_in_and() {
    let (_d, c) = datadir_client(None);
    let p = Probe::new();
    p.set_client(Some(c));
    let pass = eval(
        &format!("client.processStillAlive() == true AND {LAG_EXPR}"),
        &p,
    );
    assert_eq!(pass.verdict, Verdict::Pass, "{}", pass.why);
    assert_eq!(pass.skipped.len(), 1);
    let fail = eval(
        &format!("client.processStillAlive() == false AND {LAG_EXPR}"),
        &p,
    );
    assert_eq!(fail.verdict, Verdict::Fail);
    let all = eval(&format!("{LAG_EXPR} AND {LAG_EXPR}"), &p);
    assert_eq!(all.verdict, Verdict::Skipped);
}

#[test]
fn skipped_leaf_is_neutral_in_or() {
    let (_d, c) = datadir_client(None);
    let p = Probe::new();
    p.set_client(Some(c));
    let r = eval(
        &format!("client.processStillAlive() == false OR {LAG_EXPR}"),
        &p,
    );
    assert_eq!(
        r.verdict,
        Verdict::Fail,
        "a skipped leaf must not satisfy OR"
    );
    let r = eval(
        &format!("client.processStillAlive() == true OR {LAG_EXPR}"),
        &p,
    );
    assert_eq!(r.verdict, Verdict::Pass);
    let r = eval(&format!("{LAG_EXPR} OR {LAG_EXPR}"), &p);
    assert_eq!(r.verdict, Verdict::Skipped);
}

/// An SDK metric the probe does not implement fails loudly, not against a
/// silent 0.
#[test]
fn unknown_sdk_metric_fails_loudly() {
    let (_d, c) = datadir_client(None);
    let p = Probe::new();
    p.set_client(Some(c));
    let r = eval("client.sdkMetric('quonfig_no_such_metric_total') == 0", &p);
    assert_eq!(r.verdict, Verdict::Fail);
    assert!(r.why.contains("unknown sdkMetric"), "{}", r.why);
    let r = eval(
        "client.sdkMetric('quonfig_sse_connect_attempts_total') == 0",
        &p,
    );
    assert_eq!(r.verdict, Verdict::Pass, "known metric: {}", r.why);
    let r = eval(
        "client.sdkMetric('quonfig_sdk_worker_restart_total', layer='3') == 0",
        &p,
    );
    assert_eq!(r.verdict, Verdict::Fail, "an unknown layer is unknown too");
}

/// Scenario 10 exp[0]: the probe reads `callback_errors_total{callback}`
/// from the SDK's callback thread. The build-time delivery panics once.
#[test]
fn callback_errors_metric_comes_from_the_callback_thread() {
    let (_d, c) = datadir_client(Some(Box::new(|| panic!("chaos: callback throws"))));
    let p = Probe::new();
    p.set_client(Some(c));
    for (expr, want) in [
        (
            "client.sdkMetric('quonfig_sdk_callback_errors_total', callback='on_config_update') >= 1",
            Verdict::Pass,
        ),
        (
            "client.sdkMetric('quonfig_sdk_callback_errors_total', callback='on_connection_state_change') == 0",
            Verdict::Pass,
        ),
        (
            "client.sdkMetric('quonfig_sdk_callback_errors_total') == 1",
            Verdict::Pass,
        ),
        (
            "client.sdkMetric('quonfig_sdk_worker_restart_total', layer='1') == 0",
            Verdict::Pass,
        ),
    ] {
        let r = eval(expr, &p);
        assert_eq!(r.verdict, want, "{expr}: {}", r.why);
    }
}

/// worker_restart_total{layer="2"} comes from the supervisor's counter. A
/// probe that hard-codes 0 lets scenario 11's "layer 2 == 0" pass while the
/// fallback poller crash-loops (chaos_probe_test.go).
#[test]
fn layer2_restarts_come_from_the_supervisor() {
    let (_d, c) = datadir_client(None);
    let sup = Supervisor::new(SupervisorConfig::default(), Vec::new());
    sup.inc_restart_total(2);
    sup.inc_restart_total(2);
    c.shared().set_supervisor(sup);
    let p = Probe::new();
    p.set_client(Some(c));
    assert_eq!(
        p.sdk_metric("quonfig_sdk_worker_restart_total", "layer", "2"),
        Ok(Some(2.0))
    );
    let r = eval(
        "client.sdkMetric('quonfig_sdk_worker_restart_total', layer='2') == 0",
        &p,
    );
    assert_eq!(r.verdict, Verdict::Fail, "{}", r.why);
}

/// A number literal out of i64 range fails the leaf instead of reading as
/// 0 (which would pass `== 0` vacuously).
#[test]
fn out_of_range_number_fails_the_leaf() {
    let p = Probe::new();
    p.set_init_state("returned");
    let r = eval("client.readyEventCount() == 99999999999999999999", &p);
    assert_eq!(r.verdict, Verdict::Fail);
    assert!(r.why.contains("out of range"), "{}", r.why);
}

#[test]
fn unrecognized_expression_fails() {
    let r = eval("client.somethingNew() == 1", &Probe::new());
    assert_eq!(r.verdict, Verdict::Fail);
    assert!(r.why.contains("unrecognized expression"), "{}", r.why);
}

#[test]
fn skip_tally_counts_occurrences() {
    let mut tally = SkipTally::default();
    let note = SkipNote {
        expr: LAG_EXPR.into(),
        reason: SERVER_METRIC_SKIP_REASON.into(),
    };
    tally.record(std::slice::from_ref(&note));
    tally.record(std::slice::from_ref(&note));
    assert_eq!(tally.count(LAG_EXPR), 2);
    let mut out = Report::default();
    tally.report(&mut out);
    assert!(
        out.lines[0].contains("2 occurrence(s) of 1 distinct"),
        "{:?}",
        out.lines
    );
}

/// A connective inside a quoted string or a regex literal is not split on.
#[test]
fn split_ignores_connectives_in_literals() {
    assert_eq!(
        split_outside_literals(
            "client.sdkLog('error', /a AND b/) == 0 AND client.getString('x OR y', 'd') == 'd'",
            " AND "
        ),
        vec![
            "client.sdkLog('error', /a AND b/) == 0",
            "client.getString('x OR y', 'd') == 'd'"
        ]
    );
    assert_eq!(
        split_outside_literals("client.getString('x OR y', 'd') == 'd'", " OR ").len(),
        1
    );
}

// --- init-failure vocabulary (chaos_init_vocab_test.go) --------------------

#[test]
fn init_failure_vocabulary() {
    let p = Probe::new();
    p.set_init_state("pending");
    let get =
        "client.getString('config.with.only.default.env.row', 'CODE-DEFAULT') == 'CODE-DEFAULT'";
    for (expr, want) in [
        ("client.initState() == 'pending'", Verdict::Pass),
        ("client.initState() == 'returned'", Verdict::Fail),
        // No client object yet: nothing to ask (Timeline rule 5).
        (get, Verdict::Fail),
        ("client.readyEventCount() >= 1", Verdict::Fail),
        ("client.readyEventCount() == 0", Verdict::Pass),
    ] {
        let r = eval(expr, &p);
        assert_eq!(r.verdict, want, "{expr}: {}", r.why);
    }
    // An update before the init call returned is not a ready event.
    p.record_ready_event();
    assert_eq!(p.ready_event_count(), 0);

    p.set_init_state("returned");
    p.record_ready_event();
    let r = eval(
        "client.initState() == 'returned' AND client.readyEventCount() >= 1",
        &p,
    );
    assert_eq!(r.verdict, Verdict::Pass, "{}", r.why);
}

/// getString with a client object asks the SDK: the live value, or the
/// caller default for a key the SDK has no value for.
#[test]
fn get_string_reads_the_client() {
    let (_d, c) = datadir_client(None);
    let p = Probe::new();
    p.bind_returned_client(c);
    for (expr, want) in [
        (
            "client.getString('config.with.only.default.env.row', 'CODE-DEFAULT') == 'hello from no env row'",
            Verdict::Pass,
        ),
        (
            "client.getString('no.such.key', 'CODE-DEFAULT') == 'CODE-DEFAULT'",
            Verdict::Pass,
        ),
        (
            "client.getString('no.such.key', 'CODE-DEFAULT') != 'CODE-DEFAULT'",
            Verdict::Fail,
        ),
    ] {
        let r = eval(expr, &p);
        assert_eq!(r.verdict, want, "{expr}: {}", r.why);
    }
}

/// Without the `not_applicable` key, a getString leaf with no client object
/// fails the leaf. The Go probe used to return the caller default, which
/// passed case 7 vacuously.
#[test]
fn get_string_with_no_client_fails() {
    let p = Probe::new();
    p.set_init_state("pending");
    let r = eval(CASE7, &p);
    assert_eq!(r.verdict, Verdict::Fail);
    assert!(r.why.contains("no client object"), "{}", r.why);
}

/// Every client.<getter> leaf fails with no client object, naming it; none
/// answers a default. `processStillAlive()` is the exception (next test).
#[test]
fn every_client_leaf_fails_with_no_client() {
    let p = Probe::new();
    for expr in [
        "client.connectionState() == 'initializing'",
        "client.ready() == false",
        "client.resolvedFrom() != 'primary'",
        "client.heldGeneration() == 0",
        "client.configInstallCount() == 0",
        "client.sseFailedOverToSecondary() == false",
        "client.fallbackPollerActive() == false",
        "client.lastSuccessfulRefresh() >= (now() - 70000)",
        "client.sdkMetric('quonfig_sse_connect_attempts_total') == 0",
        "client.sdkMetricRise('quonfig_sse_connect_attempts_total') == 0",
    ] {
        let r = eval(expr, &p);
        assert_eq!(r.verdict, Verdict::Fail, "{expr}");
        assert!(r.why.contains("no client object"), "{expr}: {}", r.why);
    }
}

/// sdk-go `processStillAlive()` takes no client and is always true. With
/// no client object there are no SDK threads, so none has died: the leaf
/// answers true, so an init-failure row such as `initState() == 'raised'
/// AND processStillAlive() == true` passes as it does on Go.
#[test]
fn process_still_alive_is_true_with_no_client() {
    let p = Probe::new();
    p.set_init_state("raised");
    let r = eval(
        "client.initState() == 'raised' AND client.processStillAlive() == true",
        &p,
    );
    assert_eq!(r.verdict, Verdict::Pass, "{}", r.why);
    let r = eval("client.processStillAlive() == false", &p);
    assert_eq!(r.verdict, Verdict::Fail, "{}", r.why);
}

/// The `on_config_update` hook must not keep the probe alive: the probe
/// holds the client, and a strong probe inside the client's own callback
/// would be a cycle that keeps the client (and its threads) alive after
/// every other handle is dropped.
#[test]
fn config_update_hook_holds_the_probe_weakly() {
    let p = Probe::new();
    let hook = p.config_update_hook();
    assert_eq!(Arc::strong_count(&p), 1, "the hook holds a strong probe");
    p.set_init_state("returned");
    hook();
    assert_eq!(p.ready_event_count(), 1, "the hook no longer records");
    let w = Arc::downgrade(&p);
    drop(p);
    assert!(w.upgrade().is_none());
    hook(); // a hook outliving its probe is a no-op
}

/// Splits an assert into its leaves (through every OR and AND), so a
/// vocabulary check sees each one: `evaluate` stops an AND at the first
/// FAIL and would never parse the leaves after it.
fn leaves(expr: &str) -> Vec<&str> {
    split_outside_literals(expr.trim(), " OR ")
        .into_iter()
        .flat_map(|o| split_outside_literals(o.trim(), " AND "))
        .map(str::trim)
        .collect()
}

/// The vocabulary errors among `expr`'s leaves, each evaluated on its own.
fn vocabulary_gaps(expr: &str, p: &Probe) -> Vec<String> {
    leaves(expr)
        .into_iter()
        .map(|leaf| eval(leaf, p).why)
        .filter(|why| {
            [
                "unrecognized expression",
                "unknown sdkMetric",
                "bad regex",
                "unknown log level",
            ]
            .iter()
            .any(|m| why.contains(m))
        })
        .collect()
}

/// The vocabulary check reaches a leaf behind a failing one, and an
/// unknown sdkMetric name (which needs a client object to be looked up).
#[test]
fn vocabulary_check_sees_every_leaf() {
    let (_dir, c) = datadir_client(None);
    let p = Probe::new();
    p.bind_returned_client(c.clone());
    for (expr, want) in [
        (
            "client.connectionState() == 'nope' AND client.bogus() == 1",
            "unrecognized expression",
        ),
        (
            "client.ready() == false OR client.connectionState() == 'x' AND client.sdkMetric('quonfig_nope_total') == 0",
            "unknown sdkMetric",
        ),
        ("client.sdkLog('loud', /x/) == 0", "unknown log level"),
    ] {
        let gaps = vocabulary_gaps(expr, &p);
        assert!(
            gaps.iter().any(|g| g.contains(want)),
            "{expr}: gaps {gaps:?}"
        );
    }
    assert_eq!(
        vocabulary_gaps(
            "client.connectionState() == 'disconnected' AND client.fallbackPollerActive() == false",
            &p
        ),
        Vec::<String>::new()
    );
    c.close();
}

// --- sdkMetricRise (ITD chaos/README.md) -----------------------------------

/// The rise is measured from the value at the hold's first tick; a rise
/// fails the sample and the next tick re-takes the baseline.
#[test]
fn sdk_metric_rise_measures_from_the_hold_start() {
    let (_d, c) = datadir_client(None);
    let sup = Supervisor::new(SupervisorConfig::default(), Vec::new());
    sup.inc_restart_total(2);
    c.shared().set_supervisor(sup);
    let p = Probe::new();
    p.set_client(Some(c.clone()));
    let bump = || {
        c.shared().with_supervisor(|s| s.inc_restart_total(2));
    };
    let expr = "client.sdkMetricRise('quonfig_sdk_worker_restart_total') == 0";
    let mut base = RiseBaselines::default();
    let at = |holding: bool, b: &mut RiseBaselines| {
        b.holding = holding;
        evaluate(
            expr,
            &mut EvalCtx {
                probe: &p,
                rise: Some(b),
            },
        )
        .verdict
    };
    assert_eq!(at(false, &mut base), Verdict::Pass, "hold start reads 0");
    assert_eq!(at(true, &mut base), Verdict::Pass, "no rise yet");
    bump();
    assert_eq!(
        at(true, &mut base),
        Verdict::Fail,
        "it rose during the hold"
    );
    assert_eq!(
        at(false, &mut base),
        Verdict::Pass,
        "a new hold re-baselines"
    );
    assert_eq!(at(true, &mut base), Verdict::Pass);

    // Driven by the step: the rise at 400ms fails that tick and resets the
    // hold; the next tick re-baselines and starts a new one, which passes a
    // full second later.
    let mut s = ExpState::new(Expectation {
        within_ms: 5000,
        must_hold_for_ms: 1000,
        assert: expr.into(),
        ..Expectation::default()
    });
    let rs = RunnerState {
        has_client: true,
        init_state: String::new(),
    };
    let mut el = Duration::ZERO;
    while !s.terminal() && el <= ms(5000) {
        if el == ms(400) {
            bump();
        }
        step(&mut s, el, &rs, |b| {
            evaluate(
                expr,
                &mut EvalCtx {
                    probe: &p,
                    rise: Some(b),
                },
            )
        });
        el += TICK;
    }
    assert!(s.passed, "{s:?}");
    assert_eq!(
        s.hit_at,
        ms(600),
        "the hold restarted after the bump's tick"
    );
}

/// A metric sdk-rust does not count is SKIPPED with the reason (README:
/// "A runner whose SDK lacks the metric reports that expectation as an
/// explicit SKIPPED").
#[test]
fn sdk_metric_rise_of_an_uncounted_metric_is_skipped() {
    let (_d, c) = datadir_client(None);
    let p = Probe::new();
    p.set_client(Some(c));
    let r = eval(
        "client.sdkMetricRise('quonfig_fallback_poll_requests_total') == 0",
        &p,
    );
    assert_eq!(r.verdict, Verdict::Skipped, "{}", r.why);
    assert!(r.why.contains("does not count"), "{}", r.why);
}

// --- the per-tick step (chaos_step_test.go) --------------------------------

/// Steps one expectation from t=0 to `until` on the chaos tick, with
/// `truth(elapsed)` deciding each sample. Returns the state and the elapsed
/// time at which it became terminal.
fn drive(
    e: Expectation,
    until: Duration,
    truth: impl Fn(Duration) -> ExprResult,
) -> (ExpState, Option<Duration>) {
    let mut s = ExpState::new(e);
    let rs = RunnerState {
        has_client: true,
        init_state: String::new(),
    };
    let mut el = Duration::ZERO;
    while el <= until {
        step(&mut s, el, &rs, |_| truth(el));
        if s.terminal() {
            return (s, Some(el));
        }
        el += TICK;
    }
    (s, None)
}

/// Rule 1: an expectation already true at t=0 must not pass before
/// after_ms.
#[test]
fn step_after_ms_gates_pass() {
    let (s, at) = drive(exp(1000, 5000, 0), ms(5000), |_| ExprResult::pass());
    assert!(s.passed, "{s:?}");
    assert!(
        at.unwrap() >= ms(1000) && s.hit_at >= ms(1000),
        "{at:?} {s:?}"
    );
}

/// Before after_ms nothing happens, even on a false sample.
#[test]
fn step_pending_before_after_ms() {
    let (s, at) = drive(exp(1000, 5000, 500), ms(800), |_| ExprResult::pass());
    assert!(
        at.is_none() && !s.terminal() && s.held_since.is_none(),
        "{s:?}"
    );
    let (s, _) = drive(exp(1000, 5000, 500), ms(800), |_| ExprResult::fail("no"));
    assert!(!s.terminal(), "{s:?}");
}

/// The hold starts at or after after_ms and must complete by within_ms.
#[test]
fn step_after_ms_hold_then_pass() {
    let (s, at) = drive(exp(1000, 5000, 2000), ms(6000), |_| ExprResult::pass());
    assert!(s.passed);
    assert_eq!((s.hit_at, at), (ms(1000), Some(ms(3000))));
}

/// Rule 3: a false sample resets the hold, and a hold that cannot complete
/// by within_ms fails.
#[test]
fn step_false_sample_resets_hold_and_fails_past_within() {
    let (s, at) = drive(exp(1000, 4000, 2000), ms(6000), |el| {
        if el == ms(2600) {
            ExprResult::fail("false")
        } else {
            ExprResult::pass()
        }
    });
    assert!(s.failed && !s.passed, "{s:?}");
    assert!(at.unwrap() > ms(4000), "{at:?}");
}

/// Without after_ms: PASS on the first true tick.
#[test]
fn step_no_after_ms_passes_at_first_true() {
    let (s, at) = drive(exp(0, 5000, 0), ms(5000), |_| ExprResult::pass());
    assert!(s.passed);
    assert_eq!(at, Some(Duration::ZERO));
}

/// SKIPPED depends on shape, not time: a whole-expression server_metric row
/// with after_ms still reports SKIPPED.
#[test]
fn step_server_metric_with_after_ms_is_skipped() {
    let p = Probe::new();
    let mut e = exp(1000, 5000, 0);
    e.assert = LAG_EXPR.into();
    let mut s = ExpState::new(e);
    let mut el = Duration::ZERO;
    while el <= ms(5000) && !s.terminal() {
        step(&mut s, el, &RunnerState::default(), |_| eval(LAG_EXPR, &p));
        el += TICK;
    }
    assert!(s.skipped && !s.passed && !s.failed, "{s:?}");
    assert_eq!(s.verdict(), Verdict::Skipped);
}

// --- the scenario loader (chaos_step_test.go, chaos_not_applicable_test.go) -

/// Rule 4: the loader rejects an unknown expectation key, naming it.
#[test]
fn loader_rejects_unknown_expectation_key() {
    let doc = r#"
function: chaos
tests:
  - name: t
    setup: {sdk: any}
    expectations:
      - within_ms: 1000
        not_before_ms: 500
        assert: "client.connectionState() == 'connected'"
"#;
    let err = parse_scenario(doc).expect_err("unknown key not_before_ms");
    assert!(err.contains("not_before_ms"), "{err}");
}

/// Unknown keys at the other levels fail too, naming the key (the schema's
/// additionalProperties: false at every level).
#[test]
fn loader_rejects_unknown_keys_at_every_level() {
    for (doc, key) in [
        ("function: f\nbogus_top: 1\ntests: []\n", "bogus_top"),
        (
            "function: f\ntests:\n  - name: t\n    bogus_test: 1\n    expectations: []\n",
            "bogus_test",
        ),
        (
            "function: f\ntests:\n  - name: t\n    setup: {sdk: any, bogus_setup: 1}\n    expectations: []\n",
            "bogus_setup",
        ),
        (
            "function: f\ntests:\n  - name: t\n    chaos:\n      - {at_ms: 0, bogus_step: 1}\n    expectations: []\n",
            "bogus_step",
        ),
        (
            "function: f\ntests:\n  - name: t\n    chaos:\n      - inject: {sse_down_ms: 1, bogus_inject: 1}\n    expectations: []\n",
            "bogus_inject",
        ),
    ] {
        let err = parse_scenario(doc).expect_err(key);
        assert!(err.contains(key), "{key}: {err}");
    }
}

#[test]
fn loader_accepts_known_expectation_keys() {
    let doc = r#"
function: chaos
tests:
  - name: t
    expectations:
      - within_ms: 1000
        after_ms: 200
        must_hold_for_ms: 300
        assert: "client.connectionState() == 'connected'"
"#;
    let s = parse_scenario(doc).unwrap();
    let e = &s.tests[0].expectations[0];
    assert_eq!(
        (e.after_ms, e.within_ms, e.must_hold_for_ms),
        (200, 1000, 300)
    );
}

#[test]
fn loader_accepts_and_decodes_not_applicable() {
    let doc = r#"
function: init_failure
tests:
  - name: t
    expectations:
      - within_ms: 5000
        must_hold_for_ms: 4500
        assert: "client.initState() == 'pending'"
        not_applicable:
          when: no_client_object_while_init_pending
          reason: "because"
"#;
    let s = parse_scenario(doc).unwrap();
    let na = s.tests[0].expectations[0].not_applicable.as_ref().unwrap();
    assert_eq!(na.when, NaWhen::NoClientObjectWhileInitPending);
    assert_eq!(na.reason, "because");
}

/// A not_applicable object with an unknown key, an unknown `when`, or a
/// missing or blank reason is rejected, naming the problem.
#[test]
fn loader_rejects_bad_not_applicable() {
    for (name, body, want) in [
        (
            "unknown when",
            "when: client_is_sad\n          reason: \"r\"",
            "client_is_sad",
        ),
        (
            "extra key",
            "when: no_client_object_while_init_pending\n          reason: \"r\"\n          until_ms: 5",
            "until_ms",
        ),
        (
            "missing reason",
            "when: no_client_object_while_init_pending",
            "reason",
        ),
        (
            "blank reason",
            "when: no_client_object_while_init_pending\n          reason: \"   \"",
            "reason",
        ),
        ("missing when", "reason: \"r\"", "when"),
    ] {
        let doc = format!(
            "
function: init_failure
tests:
  - name: t
    expectations:
      - within_ms: 5000
        assert: \"client.initState() == 'pending'\"
        not_applicable:
          {body}
"
        );
        let err = parse_scenario(&doc).expect_err(name);
        assert!(err.contains(want), "{name}: {err:?} does not name {want:?}");
    }
    let doc = r#"
function: init_failure
tests:
  - name: t
    expectations:
      - within_ms: 5000
        assert: "x"
        not_applicable_when: no_client_object_while_init_pending
"#;
    let err = parse_scenario(doc).expect_err("sibling key");
    assert!(err.contains("not_applicable_when"), "{err}");
}

/// Every scenario in the pinned ITD loads under the strict loader, its
/// events pass the rig's validation, and every leaf of every assert is in
/// the vocabulary (each leaf evaluated on its own against a probe holding a
/// datadir client, so a leaf after a failing one is still parsed and an
/// unknown sdkMetric name is reported). At least one carries after_ms and
/// one not_applicable, so those fields are really decoded.
#[test]
fn loader_parses_pinned_scenarios() {
    let root = crate::testitd::itd_path(&["chaos"]);
    let (_dir, c) = datadir_client(None);
    let p = Probe::new();
    p.bind_returned_client(c.clone());
    let (mut saw_after, mut saw_na, mut files) = (false, false, 0);
    for dir in [
        "scenarios",
        "scenarios-failover",
        "scenarios-ordering",
        "scenarios-http-proxy",
    ] {
        let mut paths: Vec<_> = std::fs::read_dir(root.join(dir))
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|x| x == "yaml"))
            .collect();
        paths.sort();
        for path in paths {
            files += 1;
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            let s = parse_scenario(&std::fs::read_to_string(&path).unwrap())
                .unwrap_or_else(|e| panic!("{name}: {e}"));
            for run in &s.tests {
                match dir {
                    "scenarios" | "scenarios-http-proxy" => {
                        let skip = validate_events(&run.chaos)
                            .unwrap_or_else(|e| panic!("{name} / {}: {e}", run.name));
                        assert_eq!(
                            skip.is_some(),
                            dir == "scenarios-http-proxy",
                            "{name} / {}: skip {skip:?}",
                            run.name
                        );
                    }
                    "scenarios-failover" => validate_failover_events(&run.chaos)
                        .unwrap_or_else(|e| panic!("{name} / {}: {e}", run.name)),
                    // The ordering rig's events are its upstream generations
                    // and primary latency, validated by its runner (10c).
                    _ => {}
                }
                for e in &run.expectations {
                    saw_after |= e.after_ms > 0;
                    saw_na |= e.not_applicable.is_some();
                    let gaps = vocabulary_gaps(&e.assert, &p);
                    assert!(
                        gaps.is_empty(),
                        "{name}: {:?} is outside the vocabulary: {gaps:?}",
                        e.assert
                    );
                }
            }
        }
    }
    assert!(
        files >= 20,
        "only {files} scenario files under {}",
        root.display()
    );
    assert!(saw_after, "no pinned scenario carries after_ms");
    assert!(saw_na, "no pinned scenario carries not_applicable");
    c.close();
}

// --- event validation (chaos_event_validate_test.go) -----------------------

fn inject(f: impl FnOnce(&mut Inject)) -> Event {
    let mut i = Inject {
        name: "s".into(),
        ..Inject::default()
    };
    f(&mut i);
    Event {
        inject: Some(i),
        ..Event::default()
    }
}

#[test]
fn event_validation() {
    let process = |action: &str| Event {
        process: Some(Process {
            action: action.into(),
            ..Process::default()
        }),
        ..Event::default()
    };
    let clear = |name: &str| Event {
        clear: Some(name.into()),
        ..Event::default()
    };
    // (name, event, want error, want skip)
    let cases = [
        (
            "known inject",
            inject(|i| i.sse_down_ms = Some(1000)),
            false,
            false,
        ),
        ("unknown inject shape", inject(|_| {}), true, false),
        (
            "failover-only inject in main rig",
            inject(|i| i.primary_refused_ms = Some(1000)),
            true,
            false,
        ),
        (
            "two aliases in one inject",
            inject(|i| {
                i.sse_down_ms = Some(1);
                i.sse_latency_ms = Some(1);
            }),
            true,
            false,
        ),
        (
            "low-level toxic",
            inject(|i| {
                i.proxy = "sse".into();
                i.toxic = Some(Toxic {
                    kind: "latency".into(),
                    ..Toxic::default()
                });
            }),
            false,
            false,
        ),
        (
            "sse_http_status needs HTTP proxy",
            inject(|i| i.sse_http_status = Some(401)),
            false,
            true,
        ),
        (
            "http_status needs HTTP proxy",
            inject(|i| i.http_status = Some(401)),
            false,
            true,
        ),
        (
            "sse_http_status with a second fault key",
            inject(|i| {
                i.sse_http_status = Some(401);
                i.sse_down_ms = Some(1000);
            }),
            true,
            false,
        ),
        (
            "http_status with a toxic",
            inject(|i| {
                i.http_status = Some(401);
                i.proxy = "http".into();
                i.toxic = Some(Toxic {
                    kind: "latency".into(),
                    ..Toxic::default()
                });
            }),
            true,
            false,
        ),
        (
            "both status keys in one inject",
            inject(|i| {
                i.sse_http_status = Some(401);
                i.http_status = Some(401);
            }),
            true,
            false,
        ),
        ("known process", process("kill_sse_proxy"), false, false),
        (
            "unknown process",
            process("restart_api_delivery"),
            true,
            false,
        ),
        (
            "clear of unknown inject",
            clear("never_injected"),
            true,
            false,
        ),
        ("empty event", Event::default(), true, false),
    ];
    for (name, ev, want_err, want_skip) in cases {
        let got = validate_events(std::slice::from_ref(&ev));
        assert_eq!(got.is_err(), want_err, "{name}: {got:?}");
        assert_eq!(
            got.as_ref().is_ok_and(Option::is_some),
            want_skip,
            "{name}: {got:?}"
        );
    }
    // A clear naming an earlier inject is fine.
    let stall = inject(|i| {
        i.name = "stall".into();
        i.sse_down_ms = Some(1000);
    });
    assert_eq!(validate_events(&[stall, clear("stall")]), Ok(None));
    // The failover rig handles only its self-restoring primary/SSE aliases.
    assert!(validate_failover_events(&[inject(|i| i.sse_latency_ms = Some(1))]).is_err());
    assert!(validate_failover_events(&[clear("x")]).is_err());
    assert!(validate_failover_events(&[inject(|i| i.primary_hang_ms = Some(1))]).is_ok());
}

// --- Timeline rule 5 (chaos_not_applicable_test.go) ------------------------

const CASE7: &str = "client.initState() == 'pending' AND client.getString('config.with.only.default.env.row', 'CODE-DEFAULT') == 'CODE-DEFAULT'";

/// Case 7 of 00-boot-both-down-then-restore as ITD v2026.12.14 ships it.
fn case7(with_key: bool) -> Expectation {
    Expectation {
        within_ms: 5000,
        must_hold_for_ms: 4500,
        assert: CASE7.into(),
        not_applicable: with_key.then(|| NotApplicable {
            when: NaWhen::NoClientObjectWhileInitPending,
            reason: "no object until init decides".into(),
        }),
        ..Expectation::default()
    }
}

/// Steps one expectation from t=0 to `until`, with `rs(elapsed)` giving
/// whether the runner holds a client object and its initState at each
/// tick, evaluated against a probe that mirrors it. The client object
/// holds no value for case 7's key, so getString answers the caller
/// default, as a pre-ready client does.
fn drive_runner(
    e: Expectation,
    until: Duration,
    rs: impl Fn(Duration) -> (bool, &'static str),
) -> ExpState {
    let (_d, c) = client_holding("some.other.key", None);
    let p = Probe::new();
    let assert = e.assert.clone();
    let mut s = ExpState::new(e);
    let mut el = Duration::ZERO;
    while el <= until && !s.terminal() {
        let (has, st) = rs(el);
        p.set_client(has.then(|| c.clone()));
        p.set_init_state(st);
        step(&mut s, el, &p.runner_state(), |_| eval(&assert, &p));
        el += TICK;
    }
    finish(&mut s);
    s
}

/// Go NewClient's shape: no client object for the whole pending window.
fn go_blocking_init(el: Duration) -> (bool, &'static str) {
    if el < ms(5200) {
        (false, "pending")
    } else {
        (true, "returned")
    }
}

/// Key present, never a client while pending: NOT_APPLICABLE at
/// within_ms, never PASS, never SKIPPED.
#[test]
fn step_not_applicable_when_no_client_while_pending() {
    let s = drive_runner(case7(true), ms(8000), go_blocking_init);
    assert!(
        s.not_applicable && !s.passed && !s.failed && !s.skipped,
        "{s:?}"
    );
    assert_eq!(s.verdict(), Verdict::NotApplicable);
}

/// The N/A ticks neither pass nor fail before within_ms.
#[test]
fn step_not_applicable_ticks_are_not_terminal_before_within() {
    let p = Probe::new();
    p.set_init_state("pending");
    let mut s = ExpState::new(case7(true));
    let mut el = Duration::ZERO;
    while el <= ms(4800) {
        step(&mut s, el, &p.runner_state(), |_| eval(CASE7, &p));
        el += TICK;
    }
    assert!(!s.terminal() && s.held_since.is_none(), "{s:?}");
}

/// Key present, a client object exists while pending (the node, python,
/// net and Rust shape): evaluated normally. The getter returns the default:
/// PASS.
#[test]
fn step_not_applicable_key_inert_with_client_pass() {
    let s = drive_runner(case7(true), ms(8000), |el| {
        (true, if el < ms(5200) { "pending" } else { "returned" })
    });
    assert!(s.passed && !s.not_applicable && !s.failed, "{s:?}");
}

/// Same shape, false assertion: FAIL, not NOT_APPLICABLE.
#[test]
fn step_not_applicable_key_inert_with_client_fail() {
    let mut e = case7(true);
    e.assert = e.assert.replace("== 'CODE-DEFAULT'", "== 'SOMETHING-ELSE'");
    let s = drive_runner(e, ms(8000), |el| {
        (true, if el < ms(5200) { "pending" } else { "returned" })
    });
    assert!(s.failed && !s.passed && !s.not_applicable, "{s:?}");
}

/// One tick with a client while pending is enough: the whole window is
/// evaluated normally, so a hold that cannot complete FAILS.
#[test]
fn step_one_client_tick_while_pending_forces_normal_evaluation() {
    let s = drive_runner(case7(true), ms(8000), |el| {
        if el < ms(1000) {
            (false, "pending")
        } else if el < ms(5200) {
            (true, "pending")
        } else {
            (true, "returned")
        }
    });
    assert!(s.failed && !s.passed && !s.not_applicable, "{s:?}");
}

/// Key absent, no client object: the getString leaf fails, so the
/// expectation FAILS, naming the missing client.
#[test]
fn step_no_key_no_client_fails() {
    let s = drive_runner(case7(false), ms(8000), |_| (false, "pending"));
    assert!(s.failed && !s.passed && !s.not_applicable, "{s:?}");
    assert!(
        s.last_reason.contains("no client object"),
        "{}",
        s.last_reason
    );
}

/// Key present but the declared state never occurred: evaluated, FAILS.
#[test]
fn step_not_applicable_needs_the_declared_state() {
    let s = drive_runner(case7(true), ms(8000), |_| (true, "returned"));
    assert!(s.failed && !s.not_applicable, "{s:?}");
}

/// The run summary counts NOT_APPLICABLE on its own and prints the YAML
/// reason; it never reads as PASS or SKIP and never fails the run.
#[test]
fn report_counts_not_applicable() {
    let mut s = ExpState::new(case7(true));
    s.not_applicable = true;
    let (mut out, mut tally) = (Report::default(), SkipTally::default());
    report_expectation(&mut out, &mut tally, 1, &s);
    tally.report(&mut out);
    let text = out.lines.join("\n");
    for want in [
        "NOT_APPLICABLE",
        "no object until init decides",
        "not applicable: 1",
    ] {
        assert!(text.contains(want), "missing {want:?}:\n{text}");
    }
    assert!(!text.contains("PASS") && !text.contains("SKIP "), "{text}");
    assert!(!out.failed);
}

/// FAIL marks the run failed; PASS and SKIP do not.
#[test]
fn report_fails_only_on_fail() {
    let mut out = Report::default();
    let mut tally = SkipTally::default();
    let mut s = ExpState::new(exp(0, 1, 0));
    s.passed = true;
    report_expectation(&mut out, &mut tally, 0, &s);
    let mut s = ExpState::new(exp(0, 1, 0));
    s.skipped = true;
    report_expectation(&mut out, &mut tally, 1, &s);
    assert!(!out.failed, "{:?}", out.lines);
    let mut s = ExpState::new(exp(0, 1, 0));
    s.failed = true;
    s.last_reason = "why".into();
    report_expectation(&mut out, &mut tally, 2, &s);
    assert!(out.failed);
    assert!(out.lines[2].starts_with("FAIL  exp[2]"), "{:?}", out.lines);
}

/// The init thread binds the client and flips initState to 'returned' in
/// one step, and runner_state reads both together, so no tick sees a
/// client object while init is still 'pending'.
#[test]
fn bind_returned_client_is_atomic() {
    let (_d, c) = datadir_client(None);
    for i in 0..2000 {
        let p = Probe::new();
        p.set_init_state("pending");
        let done = Arc::new(AtomicBool::new(false));
        let (p2, d2) = (Arc::clone(&p), Arc::clone(&done));
        let watcher = std::thread::spawn(move || {
            let mut bad = false;
            while !d2.load(Ordering::Acquire) {
                let rs = p2.runner_state();
                bad |= rs.has_client && rs.init_state == "pending";
            }
            bad
        });
        p.bind_returned_client(c.clone());
        for _ in 0..50 {
            p.runner_state();
        }
        done.store(true, Ordering::Release);
        assert!(
            !watcher.join().unwrap(),
            "iteration {i}: a tick saw a client object while initState was 'pending'"
        );
    }
}

//! The probe against real clients (sdk-go `chaos_probe_test.go`, plus the
//! `sdkLog` self-test): every value it reports must be what the SDK itself
//! counted or logged, never the probe's bookkeeping (qfg-6vno.1). Each test
//! forces the real condition on a client talking to a local stub and checks
//! the probe sees it. No toxiproxy needed.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use super::expr::{EvalCtx, Verdict, evaluate};
use super::probe::Probe;
use crate::test_stub::{HttpStub, StubReply, StubStream};
use crate::wait::{WaitHook, WaitKind};
use crate::{Client, ClientBuilder, OnInitFailure};

fn envelope(generation: i64, value: &str) -> String {
    format!(
        r#"{{"configs":[{{"key":"ff.value","type":"config","valueType":"string","default":{{"rules":[{{"criteria":[{{"operator":"ALWAYS_TRUE"}}],"value":{{"type":"string","value":"{value}"}}}}]}}}}],"meta":{{"version":"gen-{generation}","environment":"Production","generation":{generation}}}}}"#
    )
}

fn is_config(line: &str) -> bool {
    line.contains("/api/v2/configs")
}

/// A delivery client on `url` whose log lines go to the probe (the hooks
/// every chaos rig passes) and whose SSE reconnect sleeps are 1ms.
fn builder(p: &Probe, url: &str) -> ClientBuilder {
    let mut b = Client::builder()
        .sdk_key("test-key")
        .api_urls([url])
        .all_telemetry_disabled()
        .quonfig_user_context(false)
        .fallback_poll(false, Duration::ZERO)
        .init_timeout(Duration::from_secs(5))
        .with_bootstrap_env(crate::env::BootstrapEnv::Map(Arc::default()));
    b.delivery_hooks = p.delivery_hooks();
    b.delivery_hooks.stream_url = Some(url.to_owned());
    b.delivery_hooks.wait = WaitHook::default().mapped(Arc::new(|k, d| {
        if k == WaitKind::SseBackoff {
            Duration::from_millis(1)
        } else {
            d
        }
    }));
    b
}

fn poll_until(within: Duration, f: impl Fn() -> bool) -> bool {
    let until = Instant::now() + within;
    while Instant::now() < until {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    f()
}

fn eval(expr: &str, p: &Probe) -> (Verdict, String) {
    let r = evaluate(expr, &mut EvalCtx::new(p));
    (r.verdict, r.why)
}

/// Go `failingStreamClient`: the config fetch succeeds and every SSE
/// attempt gets a 503, so no connection ever delivers a frame. Returns once
/// the server has seen `attempts` SSE requests.
fn failing_stream_client(p: &Probe, attempts: usize) -> (HttpStub, Client) {
    let hits = Arc::new(AtomicUsize::new(0));
    let h = Arc::clone(&hits);
    let srv = HttpStub::start(move |r| {
        if is_config(&r.line) {
            return StubReply::json(envelope(1, "v1"));
        }
        h.fetch_add(1, Ordering::SeqCst);
        StubReply::status(503)
    });
    let c = builder(p, srv.url()).build().expect("build");
    p.bind_returned_client(c.clone());
    assert!(
        poll_until(Duration::from_secs(5), || hits.load(Ordering::SeqCst)
            >= attempts),
        "server saw {} SSE attempts, want >= {attempts}",
        hits.load(Ordering::SeqCst)
    );
    (srv, c)
}

/// `quonfig_sse_connect_attempts_total` counts attempts, not connected
/// edges: under the first-frame rule a failed-attempt storm has no
/// connected edge at all, so scenario 09's "< 100" could never see it.
#[test]
fn connect_attempts_count_failed_attempts() {
    let p = Probe::new();
    let (_srv, c) = failing_stream_client(&p, 5);
    let got = p
        .sdk_metric("quonfig_sse_connect_attempts_total", "", "")
        .unwrap()
        .unwrap();
    assert!(got >= 5.0, "connect attempts = {got}, want >= 5");
    c.close();
}

/// Layer 1 restarts come from the SSE worker: every reconnect after a
/// failed attempt is one, though no connection ever reached "connected".
#[test]
fn layer1_restarts_come_from_the_sse_worker() {
    let p = Probe::new();
    let (_srv, c) = failing_stream_client(&p, 5);
    assert!(
        poll_until(Duration::from_secs(2), || {
            p.sdk_metric("quonfig_sdk_worker_restart_total", "layer", "1")
                .unwrap()
                .unwrap()
                >= 4.0
        }),
        "layer=1 restarts after >= 5 failed attempts: {:?}",
        p.sdk_metric("quonfig_sdk_worker_restart_total", "layer", "1")
    );
    let (v, why) = eval(
        "client.sdkMetric('quonfig_sdk_worker_restart_total', layer='1') >= 4",
        &p,
    );
    assert_eq!(v, Verdict::Pass, "{why}");
    c.close();
}

/// The probe reports only a supervisor-contract connectionState value, and
/// here (a stream that never connects) not `connected`.
#[test]
fn connection_state_is_contract_vocabulary() {
    let p = Probe::new();
    let (_srv, c) = failing_stream_client(&p, 2);
    let s = p.connection_state().unwrap();
    assert!(
        ["initializing", "disconnected", "falling_back"].contains(&s),
        "connectionState() = {s:?}"
    );
    let (v, _) = eval("client.connectionState() != 'connected'", &p);
    assert_eq!(v, Verdict::Pass);
    c.close();
}

/// The failover accessors read the client: a primary-served install is
/// ready, resolved from the primary at its generation, installed once, and
/// the stream never moved to the secondary.
#[test]
fn failover_vocabulary_reads_the_client() {
    let p = Probe::new();
    let (_srv, c) = failing_stream_client(&p, 1);
    for expr in [
        "client.ready() == true",
        "client.resolvedFrom() == 'primary'",
        "client.heldGeneration() == 1",
        "client.configInstallCount() == 1",
        "client.sseFailedOverToSecondary() == false",
        "client.fallbackPollerActive() == false",
        "client.lastSuccessfulRefresh() >= (now() - 70000)",
    ] {
        let (v, why) = eval(expr, &p);
        assert_eq!(v, Verdict::Pass, "{expr}: {why}");
    }
    let summary = p.summary();
    for want in [
        "ready=true",
        "resolvedFrom=\"primary\"",
        "heldGeneration=1",
        "installs=1",
    ] {
        assert!(summary.contains(want), "{want} missing from {summary}");
    }
    p.set_client(None);
    assert!(
        p.summary().starts_with("client=none (no client object"),
        "{}",
        p.summary()
    );
    c.close();
}

/// `readyEventCount()` counts the SDK's `on_config_update` deliveries after
/// the init call returned: a later install over the stream counts. (The
/// gate on the init call is in `tests::init_failure_vocabulary`.)
#[test]
fn ready_events_count_updates_after_init_returned() {
    let p = Probe::new();
    let srv = HttpStub::start(|r| {
        if is_config(&r.line) {
            return StubReply::json(envelope(1, "v1"));
        }
        StubReply::stream(|s: &mut StubStream| {
            if s.sleep(Duration::from_millis(300)) {
                s.write(format!("data: {}\n\n", envelope(2, "v2")).as_bytes());
                s.hold();
            }
        })
    });
    p.set_init_state("pending");
    let c = builder(&p, srv.url())
        .on_config_update(p.config_update_hook())
        .build()
        .expect("build");
    p.bind_returned_client(c.clone());
    assert!(
        poll_until(Duration::from_secs(5), || p.ready_event_count() >= 1
            && c.get_string_or("ff.value", None, "") == "v2"),
        "no ready event after the stream install"
    );
    let (v, why) = eval(
        "client.initState() == 'returned' AND client.readyEventCount() >= 1 AND client.getString('ff.value', 'CODE-DEFAULT') == 'v2'",
        &p,
    );
    assert_eq!(v, Verdict::Pass, "{why}");
    c.close();
}

/// `processStillAlive()` asks the SDK threads: a callback panic is caught
/// and leaves them running; after close they are gone, so the probe is not
/// true by construction.
#[test]
fn process_still_alive_reads_the_sdk_threads() {
    let p = Probe::new();
    let srv = HttpStub::start(|r| {
        if is_config(&r.line) {
            return StubReply::json(envelope(1, "v1"));
        }
        StubReply::stream(|s: &mut StubStream| s.hold())
    });
    let c = builder(&p, srv.url())
        .on_config_update(|| panic!("chaos: callback throws"))
        .build()
        .expect("build");
    p.bind_returned_client(c.clone());
    // build() does not wait for the delivery of a delivery-mode install.
    assert!(
        poll_until(Duration::from_secs(5), || {
            crate::test_hooks::config_update_counts(&c).1 >= 1
        }),
        "the callback never ran"
    );
    for expr in [
        "client.processStillAlive() == true",
        "client.sdkMetric('quonfig_sdk_callback_errors_total', callback='on_config_update') >= 1",
    ] {
        let (v, why) = eval(expr, &p);
        assert_eq!(v, Verdict::Pass, "{expr}: {why}");
    }
    c.close();
    let (v, why) = eval("client.processStillAlive() == true", &p);
    assert_eq!(v, Verdict::Fail, "after close: {why}");
}

// --- sdkLog self-test -------------------------------------------------------
//
// Every sdkLog regex in the pinned scenarios must match the line sdk-rust
// really logs for the condition it targets, at the level it asks for.
// Otherwise f01/f04's "== 0" rows would pass against any output and
// scenario 10's ">= 1" could never pass.

/// f01/f04: `client.sdkLog('warn', /\[quonfig\] init/) == 0 AND
/// client.sdkLog('error', /\[quonfig\] init/) == 0` — a boot the secondary
/// rescues logs no init WARN or ERROR. A boot nothing rescues does log
/// both, so the row is not vacuous; and a healthy boot logs neither.
#[test]
fn sdk_log_init_regex_matches_real_init_lines() {
    const F01: &str = r"client.sdkLog('warn', /\[quonfig\] init/) == 0 AND client.sdkLog('error', /\[quonfig\] init/) == 0";

    let down = HttpStub::start(|_| StubReply::status(503));
    let p = Probe::new();
    let c = builder(&p, down.url())
        .init_timeout(Duration::from_millis(300))
        .on_init_failure(OnInitFailure::Continue)
        .build()
        .expect("continue builds");
    p.bind_returned_client(c.clone());
    for expr in [
        r"client.sdkLog('warn', /\[quonfig\] init/) >= 1",
        r"client.sdkLog('error', /\[quonfig\] init/) >= 1",
        // Case-sensitive without /i; the flag makes it insensitive.
        r"client.sdkLog('error', /\[QUONFIG\] INIT/) == 0",
        r"client.sdkLog('error', /\[QUONFIG\] INIT/i) >= 1",
        // Exactly the level asked for.
        r"client.sdkLog('debug', /\[quonfig\] init: fetching config/) == 1",
        r"client.sdkLog('warn', /\[quonfig\] init: fetching config/) == 0",
    ] {
        let (v, why) = eval(expr, &p);
        assert_eq!(
            v,
            Verdict::Pass,
            "{expr}: {why}\nlines: {:#?}",
            p.log_lines()
        );
    }
    let (v, _) = eval(F01, &p);
    assert_eq!(v, Verdict::Fail, "f01's row passed against a failed boot");
    c.close();

    let up = HttpStub::start(|r| {
        if is_config(&r.line) {
            return StubReply::json(envelope(1, "v1"));
        }
        StubReply::stream(|s: &mut StubStream| s.hold())
    });
    let p = Probe::new();
    let c = builder(&p, up.url()).build().expect("build");
    p.bind_returned_client(c.clone());
    let (v, why) = eval(F01, &p);
    assert_eq!(v, Verdict::Pass, "{why}\nlines: {:#?}", p.log_lines());
    assert!(
        !p.log_lines().is_empty(),
        "the probe saw no SDK log line at all"
    );
    c.close();
}

/// Scenario 10: `client.sdkLog('error', /callback|onConfigUpdate/i) >= 1`
/// after a panicking `on_config_update`. The callback thread's ERROR must
/// reach the probe.
#[test]
fn sdk_log_callback_regex_matches_the_callback_panic_line() {
    let p = Probe::new();
    let srv = HttpStub::start(|r| {
        if is_config(&r.line) {
            return StubReply::json(envelope(1, "v1"));
        }
        StubReply::stream(|s: &mut StubStream| s.hold())
    });
    let c = builder(&p, srv.url())
        .on_config_update(|| panic!("chaos: callback throws"))
        .build()
        .expect("build");
    p.bind_returned_client(c.clone());
    let expr = "client.sdkLog('error', /callback|onConfigUpdate/i) >= 1";
    // build() does not wait for the delivery of a delivery-mode install.
    poll_until(Duration::from_secs(5), || eval(expr, &p).0 == Verdict::Pass);
    let (v, why) = eval(expr, &p);
    assert_eq!(v, Verdict::Pass, "{why}\nlines: {:#?}", p.log_lines());
    c.close();
}

/// `client.sdkLog('error', /401|unauthor/i) == 1` against the init path
/// only: a key rejected at boot logs exactly one ERROR naming the 401 (the
/// init `SDK key rejected` line). Scenario 08's mid-life revocation is a
/// different code path; see the next test.
#[test]
fn sdk_log_auth_regex_matches_the_init_rejected_key_line() {
    let p = Probe::new();
    let srv = HttpStub::start(|_| StubReply::status(401));
    let c = builder(&p, srv.url())
        .init_timeout(Duration::from_millis(300))
        .on_init_failure(OnInitFailure::Continue)
        .build()
        .expect("continue builds");
    p.bind_returned_client(c.clone());
    let expr = "client.sdkLog('error', /401|unauthor/i) == 1";
    let (v, why) = eval(expr, &p);
    assert_eq!(v, Verdict::Pass, "{why}\nlines: {:#?}", p.log_lines());
    c.close();
}

/// 08-auth-failure (not run by any rig yet: it needs an HTTP-aware fault
/// proxy), its mid-life path: the client boots on a 200, then the key is
/// revoked and both the config fetch and SSE answer 401. The fallback
/// poller engages, its cycle is rejected, the client enters auth-failed,
/// and the probe sees exactly one matching ERROR, held across several
/// auth-failed probes. Background waits run at 1/2000 (the auth rig's
/// clock), so the 120s engage and the 150-300s probes take milliseconds.
#[test]
fn sdk_log_auth_regex_matches_one_error_after_a_mid_life_revocation() {
    use std::sync::atomic::AtomicBool;
    let revoked = Arc::new(AtomicBool::new(false));
    let r = Arc::clone(&revoked);
    let srv = HttpStub::start(move |req| {
        if r.load(Ordering::Acquire) {
            return StubReply::status(401);
        }
        if is_config(&req.line) {
            return StubReply::json(envelope(1, "v1"));
        }
        let r = Arc::clone(&r);
        StubReply::stream(move |s: &mut StubStream| {
            // A frame makes the stream connected (the SSE connected edge).
            s.write(format!("data: {}\n\n", envelope(1, "v1")).as_bytes());
            while !s.done() && !r.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(5));
            }
        })
    });
    let p = Probe::new();
    let mut b = builder(&p, srv.url()).fallback_poll(true, Duration::from_secs(60));
    b.delivery_hooks.wait = WaitHook::default().mapped(Arc::new(|_, d| d / 2000));
    let c = b.build().expect("build");
    p.bind_returned_client(c.clone());
    let connected = "client.connectionState() == 'connected'";
    assert!(
        poll_until(Duration::from_secs(5), || eval(connected, &p).0
            == Verdict::Pass),
        "never connected: {}",
        eval(connected, &p).1
    );
    let expr = "client.sdkLog('error', /401|unauthor/i) == 1";
    let none = "client.sdkLog('error', /401|unauthor/i) == 0";
    let (v, why) = eval(none, &p);
    assert_eq!(v, Verdict::Pass, "ERROR before the revocation: {why}");

    revoked.store(true, Ordering::Release);
    let entered =
        "client.connectionState() == 'disconnected' AND client.fallbackPollerActive() == false";
    assert!(
        poll_until(Duration::from_secs(10), || {
            eval(entered, &p).0 == Verdict::Pass && eval(expr, &p).0 == Verdict::Pass
        }),
        "never entered auth-failed with one ERROR: {} / {}\nlines: {:#?}",
        eval(entered, &p).1,
        eval(expr, &p).1,
        p.log_lines()
    );
    let hits = srv.hits();
    // Hold: 1s is several auth-failed probes (75-150ms each here).
    let until = Instant::now() + Duration::from_secs(1);
    while Instant::now() < until {
        let (v, why) = eval(expr, &p);
        assert_eq!(v, Verdict::Pass, "{why}\nlines: {:#?}", p.log_lines());
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        srv.hits() > hits,
        "no auth-failed probe reached the server during the hold"
    );
    let (v, why) = eval(entered, &p);
    assert_eq!(v, Verdict::Pass, "left auth-failed: {why}");
    c.close();
}

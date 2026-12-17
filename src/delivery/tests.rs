//! Delivery tests, ported from sdk-go: `quonfig_hedge_test.go`,
//! `ordering_guard_test.go`, `guard_rejected_counting_test.go` (HTTP and SSE
//! paths),
//! `refresh_liveness_test.go`, `init_conformance_test.go`,
//! `init_failure_test.go`, and supervisor contract Test 11 from
//! `envelope_validation_test.go`. Real time against local stub servers;
//! the hedge timings are scaled down from Go's defaults.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use log::Level;

use super::init::Cadence;
use super::redact_url;
use crate::client::DeliveryTestHooks;
use crate::env::BootstrapEnv;
use crate::error::{BuildError, InitErrorReason, WaitError};
use crate::test_stub::{HttpStub, StubReply, StubRequest, StubStep, TelemetryStub};
use crate::{Client, ClientBuilder, OnInitFailure, ResolvedFrom};

type Logs = Arc<Mutex<Vec<(Level, String)>>>;

fn envelope(generation: i64) -> String {
    format!(
        r#"{{"configs":[],"meta":{{"version":"gen-{generation}","environment":"Production","generation":{generation}}}}}"#
    )
}

fn content_envelope(generation: i64, value: bool) -> String {
    format!(
        r#"{{"configs":[{{"id":"1","key":"flag.content","type":"feature_flag","valueType":"bool","default":{{"rules":[{{"criteria":[{{"operator":"ALWAYS_TRUE"}}],"value":{{"type":"bool","value":{value}}}}}]}}}}],"meta":{{"version":"gen-{generation}-{value}","environment":"Production","generation":{generation}}}}}"#
    )
}

fn live_envelope() -> String {
    r#"{"configs":[{"key":"app.name","type":"config","valueType":"string","default":{"rules":[{"criteria":[{"operator":"ALWAYS_TRUE"}],"value":{"type":"string","value":"live"}}]}}],"meta":{"version":"v-live","environment":"Production","generation":3}}"#.into()
}

/// A server pinned to `generation`, answering after `delay`.
fn upstream(generation: i64, delay: Duration) -> HttpStub {
    HttpStub::start(move |_| {
        StubReply::json(envelope(generation))
            .header("ETag", &format!("\"gen-{generation}\""))
            .delayed(delay)
    })
}

/// Go `baseInitOpts`: no telemetry, no dev context, an empty bootstrap
/// environment, logs captured.
fn base(urls: &[&str], logs: &Logs) -> ClientBuilder {
    let mut b = Client::builder()
        .sdk_key("secret-sdk-key-123")
        .api_urls(urls.iter().copied())
        .all_telemetry_disabled()
        .quonfig_user_context(false)
        .sse(false)
        // Refresh is driven by hand: no fallback poller cycles.
        .fallback_poll(false, Duration::ZERO)
        .with_bootstrap_env(BootstrapEnv::Map(Arc::new(HashMap::new())));
    b.delivery_hooks = DeliveryTestHooks {
        log: Some(Arc::clone(logs)),
        ..DeliveryTestHooks::default()
    };
    b
}

/// Go `shrinkInitCadence`.
fn fast(mut b: ClientBuilder) -> ClientBuilder {
    let ms = Duration::from_millis;
    b.delivery_hooks.cadence = Some(Cadence {
        backoff_base: ms(20),
        backoff_max: ms(50),
        progress: ms(100),
        wait_progress: ms(100),
        background: ms(100),
        ..Cadence::default()
    });
    b
}

fn logs() -> Logs {
    Arc::new(Mutex::new(Vec::new()))
}

fn text(logs: &Logs) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    for (l, m) in crate::sync::lock(logs).iter() {
        let _ = writeln!(out, "level={l} msg={m}");
    }
    out
}

fn hedge_client(primary: &HttpStub, secondary: &HttpStub) -> Client {
    base(&[primary.url(), secondary.url()], &logs())
        .init_timeout(Duration::from_secs(8))
        .config_fetch_hedge_delay(Duration::from_millis(1000))
        .build()
        .expect("build")
}

fn poll_until(within: Duration, f: impl Fn() -> bool) -> bool {
    let until = Instant::now() + within;
    while Instant::now() < until {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    f()
}

fn content_flag(c: &Client) -> bool {
    c.get_bool("flag.content", None)
        .expect("flag.content")
        .expect("a value")
}

// --- quonfig_hedge_test.go ----------------------------------------------

/// o01: a fast primary never triggers the hedge (cold standby).
#[test]
fn hedge_fast_primary_never_contacts_secondary() {
    let primary = upstream(41, Duration::ZERO);
    let secondary = upstream(42, Duration::ZERO);
    let c = hedge_client(&primary, &secondary);
    assert_eq!(c.held_generation(), 41);
    assert_eq!(c.resolved_from(), Some(ResolvedFrom::Primary));
    assert_eq!(
        secondary.hits(),
        0,
        "a fast primary must never trigger the hedge"
    );
    assert!(primary.hits() > 0);
}

/// o05: a slow older primary loses to a fast newer secondary, and its late
/// answer is dropped by the guard.
#[test]
fn hedge_secondary_newer_wins() {
    let primary = upstream(41, Duration::from_millis(1500));
    let secondary = upstream(42, Duration::ZERO);
    let c = hedge_client(&primary, &secondary);
    assert!(poll_until(Duration::from_secs(5), || c.held_generation() == 42));
    assert!(secondary.hits() > 0, "the hedge did not fire");
    assert_eq!(c.resolved_from(), Some(ResolvedFrom::Secondary));
    for _ in 0..3 {
        let _ = c.refresh();
    }
    assert_eq!(
        c.held_generation(),
        42,
        "reject-older must drop the slow 41"
    );
}

/// o03: seed off the fast older secondary, then heal forward to the slow
/// newer primary.
#[test]
fn hedge_heals_forward_to_slow_newer_primary() {
    let primary = upstream(42, Duration::from_millis(1500));
    let secondary = upstream(41, Duration::ZERO);
    let c = hedge_client(&primary, &secondary);
    assert!(secondary.hits() > 0, "the hedge did not fire");
    assert!(poll_until(Duration::from_secs(5), || c.held_generation() == 42));
}

/// A fast primary failure fires the secondary at once, without waiting
/// out the hedge delay.
#[test]
fn hedge_fires_at_once_on_fast_primary_failure() {
    let primary = HttpStub::start(|_| StubReply::status(503));
    let secondary = upstream(7, Duration::ZERO);
    let start = Instant::now();
    let c = base(&[primary.url(), secondary.url()], &logs())
        .config_fetch_hedge_delay(Duration::from_secs(5))
        .build()
        .expect("build");
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "{:?}",
        start.elapsed()
    );
    assert_eq!(c.held_generation(), 7);
}

/// The hedge abort bounds a hung leg.
#[test]
fn hedge_abort_bounds_each_leg() {
    let primary = HttpStub::start(|_| StubReply::hang());
    let c = base(&[primary.url()], &logs())
        .init_timeout(Duration::from_secs(5))
        .config_fetch_hedge_abort(Duration::from_millis(150))
        .on_init_failure(OnInitFailure::Continue)
        .build()
        .expect("build");
    let start = Instant::now();
    let err = c.refresh().expect_err("hung leg");
    assert!(
        start.elapsed() < Duration::from_secs(4),
        "{:?}",
        start.elapsed()
    );
    assert!(err.to_string().contains("timed out"), "{err}");
}

// --- ordering_guard_test.go -------------------------------------------

#[test]
fn reject_older_install_guard() {
    let dead = Arc::new(AtomicBool::new(false));
    let d = Arc::clone(&dead);
    let primary = HttpStub::start(move |_| {
        if d.load(Ordering::SeqCst) {
            StubReply::status(503).body("primary refused")
        } else {
            StubReply::json(envelope(42)).header("ETag", "\"primary-42\"")
        }
    });
    let secondary =
        HttpStub::start(|_| StubReply::json(envelope(41)).header("ETag", "\"secondary-41\""));
    let c = base(&[primary.url(), secondary.url()], &logs())
        .build()
        .expect("build");
    assert_eq!(c.held_generation(), 42, "must establish on primary");
    dead.store(true, Ordering::SeqCst);
    for _ in 0..5 {
        let _ = c.refresh();
    }
    assert!(secondary.hits() > 0);
    assert_eq!(c.held_generation(), 42, "reject-older must drop gen 41");
}

/// A server whose body can be swapped, with a fresh ETag per request.
fn swappable(body: &Arc<Mutex<String>>) -> HttpStub {
    let body = Arc::clone(body);
    let reqs = AtomicI64::new(0);
    HttpStub::start(move |_| {
        let n = reqs.fetch_add(1, Ordering::SeqCst) + 1;
        StubReply::json(crate::sync::lock(&body).clone()).header("ETag", &format!("\"req-{n}\""))
    })
}

#[test]
fn install_guard_unversioned_does_not_override_held_generation() {
    let body = Arc::new(Mutex::new(content_envelope(42, true)));
    let server = swappable(&body);
    let c = base(&[server.url()], &logs()).build().expect("build");
    assert_eq!(c.held_generation(), 42);
    assert!(content_flag(&c));

    *crate::sync::lock(&body) = content_envelope(0, false);
    let installs = c.config_install_count();
    c.refresh().expect("refresh");
    assert_eq!(
        c.config_install_count(),
        installs,
        "gen<=0 must not override a held generation"
    );
    assert!(content_flag(&c));
    assert_eq!(c.held_generation(), 42);

    *crate::sync::lock(&body) = content_envelope(42, true);
    c.refresh().expect("refresh");
    assert!(content_flag(&c));
    assert_eq!(c.held_generation(), 42);
}

#[test]
fn install_guard_unversioned_only_client_keeps_installing() {
    let body = Arc::new(Mutex::new(content_envelope(0, true)));
    let server = swappable(&body);
    let c = base(&[server.url()], &logs()).build().expect("build");
    assert!(content_flag(&c));
    for want in [false, true, false] {
        *crate::sync::lock(&body) = content_envelope(0, want);
        let installs = c.config_install_count();
        c.refresh().expect("refresh");
        assert_eq!(c.config_install_count(), installs + 1);
        assert_eq!(content_flag(&c), want);
        assert_eq!(c.held_generation(), 0);
    }
}

#[test]
fn install_guard_heals_forward_and_seeds() {
    let generation = Arc::new(AtomicI64::new(41));
    let g = Arc::clone(&generation);
    let server = HttpStub::start(move |_| {
        let g = g.load(Ordering::SeqCst);
        StubReply::json(envelope(g)).header("ETag", &format!("\"gen-{g}\""))
    });
    let c = base(&[server.url()], &logs()).build().expect("build");
    assert_eq!(c.held_generation(), 41);
    let seed = c.config_install_count();
    for _ in 0..3 {
        let _ = c.refresh();
    }
    assert_eq!(
        c.config_install_count(),
        seed,
        "same-generation refresh flapped"
    );
    assert_eq!(c.held_generation(), 41);
    generation.store(42, Ordering::SeqCst);
    let _ = c.refresh();
    assert_eq!(c.held_generation(), 42);
}

// --- guard_rejected_counting_test.go (HTTP path) ------------------------

/// An upstream pinned to `generation` with a new ETag per request, so a
/// same-generation refresh is a 200, not a 304.
fn cold_etag_upstream(generation: &Arc<AtomicI64>) -> HttpStub {
    let g = Arc::clone(generation);
    let reqs = AtomicI64::new(0);
    HttpStub::start(move |_| {
        let g = g.load(Ordering::SeqCst);
        let n = reqs.fetch_add(1, Ordering::SeqCst) + 1;
        StubReply::json(envelope(g)).header("ETag", &format!("\"gen-{g}-req-{n}\""))
    })
}

fn counting_client(upstream: &HttpStub, telemetry: &TelemetryStub) -> Client {
    let mut b = Client::builder()
        .sdk_key("test-backend-key")
        .api_urls([upstream.url()])
        .telemetry_url(telemetry.url())
        .telemetry_sync_interval(Duration::from_secs(60))
        .quonfig_user_context(false)
        .sse(false)
        // Refresh is driven by hand: no fallback poller cycles.
        .fallback_poll(false, Duration::ZERO)
        .with_bootstrap_env(BootstrapEnv::Map(Arc::new(HashMap::new())));
    b.delivery_hooks.log = Some(logs());
    b.build().expect("build")
}

/// The failover counters summed over every telemetry POST:
/// (events, hedgeFired, guardRejected, fromPrimary, fromSecondary).
fn failover_totals(t: &TelemetryStub) -> (i64, i64, i64, i64, i64) {
    let mut out = (0, 0, 0, 0, 0);
    for i in 0..t.post_count() {
        let v: serde_json::Value = serde_json::from_slice(&t.body(i)).unwrap_or_default();
        for ev in v["events"].as_array().into_iter().flatten() {
            let f = &ev["failover"];
            if f.is_object() {
                out.0 += 1;
                out.1 += f["hedgeFired"].as_i64().unwrap_or(0);
                out.2 += f["guardRejected"].as_i64().unwrap_or(0);
                out.3 += f["resolvedFromPrimary"].as_i64().unwrap_or(0);
                out.4 += f["resolvedFromSecondary"].as_i64().unwrap_or(0);
            }
        }
    }
    out
}

#[test]
fn same_generation_redelivery_on_http_path_is_not_counted_as_guard_rejected() {
    let telemetry = TelemetryStub::start();
    telemetry.set_default(StubStep::status(200));
    let generation = Arc::new(AtomicI64::new(42));
    let up = cold_etag_upstream(&generation);
    let c = counting_client(&up, &telemetry);
    assert_eq!(c.held_generation(), 42);
    let installs = c.config_install_count();
    let before = c.last_successful_refresh().expect("stamped");
    std::thread::sleep(Duration::from_millis(5));
    c.refresh().expect("refresh");
    assert_eq!(c.held_generation(), 42);
    assert_eq!(c.config_install_count(), installs);
    assert!(c.last_successful_refresh().expect("stamped") > before);
    c.close();
    let (events, _, rejected, primary, _) = failover_totals(&telemetry);
    assert!(
        events > 0,
        "no failover event arrived: the check below would be vacuous"
    );
    assert_eq!(
        rejected, 0,
        "an equal-generation 200 must not be counted (qfg-rr5b)"
    );
    assert!(primary >= 1, "init installed from the primary");
}

#[test]
fn strictly_older_redelivery_on_http_path_is_counted_as_guard_rejected() {
    let telemetry = TelemetryStub::start();
    telemetry.set_default(StubStep::status(200));
    let generation = Arc::new(AtomicI64::new(42));
    let up = cold_etag_upstream(&generation);
    let c = counting_client(&up, &telemetry);
    assert_eq!(c.held_generation(), 42);
    let installs = c.config_install_count();
    generation.store(41, Ordering::SeqCst);
    c.refresh().expect("refresh");
    assert_eq!(c.held_generation(), 42);
    assert_eq!(c.config_install_count(), installs);
    c.close();
    assert_eq!(failover_totals(&telemetry).2, 1, "one strictly older 200");
}

#[test]
fn unversioned_redelivery_on_http_path_is_not_counted_as_guard_rejected() {
    let telemetry = TelemetryStub::start();
    telemetry.set_default(StubStep::status(200));
    let generation = Arc::new(AtomicI64::new(42));
    let up = cold_etag_upstream(&generation);
    let c = counting_client(&up, &telemetry);
    let installs = c.config_install_count();
    generation.store(0, Ordering::SeqCst);
    c.refresh().expect("refresh");
    assert_eq!(c.config_install_count(), installs);
    assert_eq!(c.held_generation(), 42);
    c.close();
    let (events, _, rejected, ..) = failover_totals(&telemetry);
    assert!(events > 0);
    assert_eq!(rejected, 0, "gen<=0 is not a strictly-older drop");
}

/// Go `handleSSEEnvelope` for an SSE message.
fn sse_envelope(generation: i64) -> crate::config::ConfigEnvelope {
    crate::config::decode_envelope(envelope(generation).as_bytes()).expect("envelope")
}

#[test]
fn same_generation_redelivery_on_sse_path_is_not_counted_as_guard_rejected() {
    let telemetry = TelemetryStub::start();
    telemetry.set_default(StubStep::status(200));
    let generation = Arc::new(AtomicI64::new(42));
    let up = cold_etag_upstream(&generation);
    let c = counting_client(&up, &telemetry);
    assert_eq!(c.held_generation(), 42);
    let installs = c.config_install_count();
    let before = c.last_successful_refresh().expect("stamped");
    // The SSE reconnect resend: same generation, already held.
    std::thread::sleep(Duration::from_millis(5));
    c.shared().install_sse(sse_envelope(42));
    assert_eq!(
        c.held_generation(),
        42,
        "a same-generation message installed"
    );
    assert_eq!(c.config_install_count(), installs);
    assert!(
        c.last_successful_refresh().expect("stamped") > before,
        "a received-and-processed SSE message still proves liveness"
    );
    c.close();
    let (events, _, rejected, primary, _) = failover_totals(&telemetry);
    assert!(
        events > 0,
        "no failover event arrived: the check below would be vacuous"
    );
    assert_eq!(
        rejected, 0,
        "an equal-generation SSE re-delivery must not be counted (qfg-rr5b)"
    );
    assert!(primary >= 1, "init installed from the primary");
}

#[test]
fn strictly_older_redelivery_on_sse_path_is_counted_as_guard_rejected() {
    let telemetry = TelemetryStub::start();
    telemetry.set_default(StubStep::status(200));
    let generation = Arc::new(AtomicI64::new(42));
    let up = cold_etag_upstream(&generation);
    let c = counting_client(&up, &telemetry);
    assert_eq!(c.held_generation(), 42);
    let installs = c.config_install_count();
    c.shared().install_sse(sse_envelope(41));
    assert_eq!(
        c.held_generation(),
        42,
        "the guard must still reject an older message"
    );
    assert_eq!(c.config_install_count(), installs);
    c.close();
    assert_eq!(
        failover_totals(&telemetry).2,
        1,
        "one strictly older SSE message"
    );
}

#[test]
fn unversioned_redelivery_on_sse_path_is_not_counted_as_guard_rejected() {
    let telemetry = TelemetryStub::start();
    telemetry.set_default(StubStep::status(200));
    let generation = Arc::new(AtomicI64::new(42));
    let up = cold_etag_upstream(&generation);
    let c = counting_client(&up, &telemetry);
    let installs = c.config_install_count();
    c.shared().install_sse(sse_envelope(0));
    assert_eq!(c.held_generation(), 42);
    assert_eq!(
        c.config_install_count(),
        installs,
        "gen<=0 must not install over a held generation"
    );
    c.close();
    let (events, _, rejected, ..) = failover_totals(&telemetry);
    assert!(events > 0);
    assert_eq!(rejected, 0, "gen<=0 is not a strictly-older drop");
}

/// The hedge counter: a cycle that fired both legs counts once.
#[test]
fn hedge_fired_and_resolved_from_secondary_are_counted() {
    let telemetry = TelemetryStub::start();
    telemetry.set_default(StubStep::status(200));
    let primary = HttpStub::start(|_| StubReply::status(503));
    let secondary = upstream(5, Duration::ZERO);
    let mut b = Client::builder()
        .sdk_key("test-backend-key")
        .api_urls([primary.url(), secondary.url()])
        .telemetry_url(telemetry.url())
        .telemetry_sync_interval(Duration::from_secs(60))
        .quonfig_user_context(false)
        .sse(false)
        // Refresh is driven by hand: no fallback poller cycles.
        .fallback_poll(false, Duration::ZERO)
        .with_bootstrap_env(BootstrapEnv::Map(Arc::new(HashMap::new())));
    b.delivery_hooks.log = Some(logs());
    let c = b.build().expect("build");
    // build() returns at the first install, before the cycle that made it
    // has finished counting. Wait for the counts in the open window, then
    // close (which sends them).
    assert!(
        poll_until(Duration::from_secs(5), || {
            let t = c.shared().telemetry.as_ref().expect("telemetry is on");
            let (hedge, _, _, sec) = t.failover.peek();
            hedge == 1 && sec == 1
        }),
        "the cycle never recorded its counts"
    );
    c.close();
    let (_, hedge, _, prim, sec) = failover_totals(&telemetry);
    assert_eq!((hedge, prim, sec), (1, 0, 1));
}

// --- refresh_liveness_test.go -------------------------------------------

#[test]
fn last_successful_refresh_stamps_init_and_304() {
    let server = HttpStub::start(|r: &StubRequest| {
        if r.header("If-None-Match") == Some("\"gen-42\"") {
            StubReply::status(304)
        } else {
            StubReply::json(envelope(42)).header("ETag", "\"gen-42\"")
        }
    });
    let c = base(&[server.url()], &logs()).build().expect("build");
    let first = c.last_successful_refresh().expect("init install stamps");
    std::thread::sleep(Duration::from_millis(5));
    c.refresh().expect("refresh");
    assert!(
        c.last_successful_refresh().unwrap() > first,
        "a 304 is a successful refresh"
    );
    assert_eq!(c.held_generation(), 42);
    assert_eq!(server.hits(), 2);
}

#[test]
fn last_successful_refresh_stamps_guard_rejected_200() {
    let dead = Arc::new(AtomicBool::new(false));
    let d = Arc::clone(&dead);
    let primary = HttpStub::start(move |_| {
        if d.load(Ordering::SeqCst) {
            StubReply::status(503)
        } else {
            StubReply::json(envelope(42)).header("ETag", "\"gen-42\"")
        }
    });
    let reqs = AtomicI64::new(0);
    let secondary = HttpStub::start(move |_| {
        let n = reqs.fetch_add(1, Ordering::SeqCst) + 1;
        StubReply::json(envelope(41)).header("ETag", &format!("\"gen-41-{n}\""))
    });
    let c = base(&[primary.url(), secondary.url()], &logs())
        .build()
        .expect("build");
    assert_eq!(c.held_generation(), 42);
    let installs = c.config_install_count();
    let first = c.last_successful_refresh().unwrap();
    dead.store(true, Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(5));
    c.refresh().expect("refresh");
    assert!(c.last_successful_refresh().unwrap() > first);
    assert_eq!(c.held_generation(), 42);
    assert_eq!(c.config_install_count(), installs);
}

#[test]
fn last_successful_refresh_not_stamped_on_error() {
    let dead = Arc::new(AtomicBool::new(false));
    let d = Arc::clone(&dead);
    let server = HttpStub::start(move |_| {
        if d.load(Ordering::SeqCst) {
            StubReply::status(503).body("gone")
        } else {
            StubReply::json(envelope(42)).header("ETag", "\"gen-42\"")
        }
    });
    let c = base(&[server.url()], &logs()).build().expect("build");
    let first = c.last_successful_refresh().unwrap();
    dead.store(true, Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(5));
    let err = c.refresh().expect_err("every leg failed");
    assert_eq!(err.status(), Some(503));
    assert!(!err.to_string().contains("gone"), "{err}");
    assert_eq!(
        c.last_successful_refresh(),
        Some(first),
        "errors must not stamp"
    );
}

// --- envelope_validation_test.go: supervisor contract Test 11 -----------

/// A 200 the guard drops as strictly older must not keep its ETag, or a
/// repaired same-sha response would 304 until the next commit.
#[test]
fn rejected_older_200_does_not_pin_its_etag() {
    let phase = Arc::new(AtomicI64::new(0));
    let last_inm = Arc::new(Mutex::new(String::new()));
    let (p, l) = (Arc::clone(&phase), Arc::clone(&last_inm));
    let srv = HttpStub::start(move |r: &StubRequest| {
        let inm = r.header("If-None-Match").unwrap_or_default().to_owned();
        *crate::sync::lock(&l) = inm.clone();
        match p.load(Ordering::SeqCst) {
            0 => StubReply::json(content_envelope(10, true)).header("ETag", "\"shaA\""),
            1 => StubReply::json(content_envelope(3, false)).header("ETag", "\"shaB\""),
            _ if inm == "\"shaB\"" => StubReply::status(304),
            _ => StubReply::json(content_envelope(11, false)).header("ETag", "\"shaB\""),
        }
    });
    let c = base(&[srv.url()], &logs()).build().expect("build");
    assert!(content_flag(&c));
    assert_eq!(c.held_generation(), 10);

    phase.store(1, Ordering::SeqCst);
    c.refresh().expect("refresh gen 3");
    assert!(content_flag(&c), "gen-3 200 must be rejected as older");
    assert_eq!(c.held_generation(), 10);

    phase.store(2, Ordering::SeqCst);
    c.refresh().expect("refresh gen 11");
    assert_ne!(
        *crate::sync::lock(&last_inm),
        "\"shaB\"",
        "the rejected-older response's ETag was sent as If-None-Match"
    );
    assert!(!content_flag(&c));
    assert_eq!(c.held_generation(), 11);
}

/// The same for a dropped gen<=0 payload; a same-generation 200 keeps its
/// ETag.
#[test]
fn dropped_unversioned_200_does_not_pin_its_etag() {
    let phase = Arc::new(AtomicI64::new(0));
    let p = Arc::clone(&phase);
    let srv = HttpStub::start(move |r: &StubRequest| {
        let inm = r.header("If-None-Match").unwrap_or_default();
        match p.load(Ordering::SeqCst) {
            0 => StubReply::json(content_envelope(5, true)).header("ETag", "\"a\""),
            1 => StubReply::json(content_envelope(0, false)).header("ETag", "\"b\""),
            _ if inm == "\"b\"" => StubReply::status(304),
            _ => StubReply::json(content_envelope(6, false)).header("ETag", "\"b\""),
        }
    });
    let c = base(&[srv.url()], &logs()).build().expect("build");
    phase.store(1, Ordering::SeqCst);
    c.refresh().expect("refresh");
    assert!(content_flag(&c));
    phase.store(2, Ordering::SeqCst);
    c.refresh().expect("refresh");
    assert!(!content_flag(&c));
    assert_eq!(c.held_generation(), 6);
}

// --- init_failure_test.go -------------------------------------------------

#[test]
fn init_failure_default_fails_and_logs_at_warn_plus() {
    let logs = logs();
    let start = Instant::now();
    // Go uses 600ms. A first attempt slower than ~100ms (a loaded CI
    // runner) lets the 400-600ms backoff overrun that deadline, leaving one
    // attempt; 900ms keeps room for a second one.
    let err = base(&["http://127.0.0.1:1", "http://127.0.0.1:2"], &logs)
        .init_timeout(Duration::from_millis(900))
        .build()
        .expect_err("fail");
    let elapsed = start.elapsed();
    let ie = err.init_error().expect("init error");
    assert_eq!(ie.reason(), InitErrorReason::Unavailable);
    assert!(!ie.is_timeout());
    assert!(ie.attempts() >= 2, "fail retries until the timeout");
    assert!(elapsed >= Duration::from_millis(850), "{elapsed:?}");
    assert!(elapsed < Duration::from_secs(3), "{elapsed:?}");

    let out = text(&logs);
    assert!(out.contains("level=WARN msg=[quonfig] init: config not loaded yet, retrying until initTimeout (900ms). primary=127.0.0.1:1: "), "{out}");
    assert!(out.contains("secondary=127.0.0.1:2: "), "{out}");
    assert!(
        out.contains("level=ERROR msg=[quonfig] init FAILED: no config after "),
        "{out}"
    );
    assert!(out.contains("onInitFailure=fail"));
    assert!(out.contains("event=quonfig.init.failed"));
    assert!(
        !out.contains("secret-sdk-key-123"),
        "the SDK key is never logged"
    );
    assert!(!err.to_string().contains("secret-sdk-key-123"));
}

#[test]
fn init_failure_hang_is_timeout_reason() {
    let hang = HttpStub::start(|_| StubReply::hang());
    let hang2 = HttpStub::start(|_| StubReply::hang());
    let err = base(&[hang.url(), hang2.url()], &logs())
        .init_timeout(Duration::from_millis(150))
        .build()
        .expect_err("fail");
    let ie = err.init_error().expect("init error");
    assert!(
        ie.is_timeout(),
        "a hang keeps the initialization_timeout contract"
    );
    assert_eq!(ie.reason(), InitErrorReason::Timeout);
    assert!(
        err.to_string().starts_with("initialization_timeout: "),
        "{err}"
    );
    let cause = std::error::Error::source(ie)
        .expect("the cause")
        .to_string();
    assert!(cause.contains("timed out"), "{cause}");
}

#[test]
fn init_failure_unauthorized_fails_at_once() {
    let logs = logs();
    let srv = HttpStub::start(|_| StubReply::status(401));
    let start = Instant::now();
    let err = base(&[srv.url(), srv.url()], &logs)
        .init_timeout(Duration::from_secs(5))
        .build()
        .expect_err("fail");
    assert!(start.elapsed() < Duration::from_secs(1));
    assert_eq!(
        err.init_error().unwrap().reason(),
        InitErrorReason::Unauthorized
    );
    assert!(
        text(&logs)
            .contains("[quonfig] init FAILED: SDK key rejected (401) by primary and secondary."),
        "{}",
        text(&logs)
    );
    assert!(
        err.to_string()
            .starts_with("quonfig: init failed: SDK key rejected by every delivery leg")
    );
}

/// A switchable delivery server: 503 until `up`, then the live envelope.
fn switchable(up: &Arc<AtomicBool>) -> HttpStub {
    let up = Arc::clone(up);
    HttpStub::start(move |_| {
        if up.load(Ordering::SeqCst) {
            StubReply::json(live_envelope())
        } else {
            StubReply::status(503)
        }
    })
}

#[test]
fn init_failure_continue_returns_then_heals() {
    let up = Arc::new(AtomicBool::new(false));
    let d = switchable(&up);
    let logs = logs();
    let c = fast(base(&[d.url(), d.url()], &logs))
        .init_timeout(Duration::from_millis(150))
        .on_init_failure(OnInitFailure::Continue)
        .build()
        .expect("continue returns a client");
    assert!(!c.is_ready());
    assert!(c.get_string("app.name", None).unwrap_err().is_not_found());
    let det = c.evaluate_details("app.name", None);
    assert_eq!(
        det.error_code(),
        Some(crate::ErrorCode::ProviderNotReady),
        "{det:?}"
    );
    let out = text(&logs);
    assert!(
        out.contains("level=ERROR msg=[quonfig] init: no config after 0."),
        "{out}"
    );
    assert!(out.contains("onInitFailure=continue: STARTING ON CODE DEFAULTS."));

    up.store(true, Ordering::SeqCst);
    c.wait_for_ready(Some(Duration::from_secs(3)))
        .expect("heals");
    assert!(c.is_ready());
    assert_eq!(
        c.get_string("app.name", None).unwrap().as_deref(),
        Some("live")
    );
    assert!(poll_until(Duration::from_secs(2), || {
        let t = text(&logs);
        t.contains("level=WARN msg=[quonfig] init recovered: config loaded after ")
            && t.contains("(version v-live). Now serving live config.")
    }));
}

#[test]
fn init_failure_continue_background_warns() {
    let up = Arc::new(AtomicBool::new(false));
    let d = switchable(&up);
    let logs = logs();
    let _c = fast(base(&[d.url()], &logs))
        .init_timeout(Duration::from_millis(50))
        .on_init_failure(OnInitFailure::Continue)
        .build()
        .expect("build");
    assert!(poll_until(Duration::from_secs(2), || text(&logs).contains(
        "[quonfig] still not connected to Quonfig delivery ("
    )));
    assert!(text(&logs).contains("serving defaults. primary="));
}

#[test]
fn init_failure_wait_blocks_until_delivery_returns() {
    let up = Arc::new(AtomicBool::new(false));
    let d = switchable(&up);
    let logs = logs();
    let u = Arc::clone(&up);
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(400));
        u.store(true, Ordering::SeqCst);
    });
    let start = Instant::now();
    let c = fast(base(&[d.url(), d.url()], &logs))
        .init_timeout(Duration::from_millis(100))
        .on_init_failure(OnInitFailure::Wait)
        .build()
        .expect("wait returns once delivery is back");
    assert!(start.elapsed() >= Duration::from_millis(350));
    assert!(c.is_ready());
    assert_eq!(
        c.get_string("app.name", None).unwrap().as_deref(),
        Some("live")
    );
    assert!(
        text(&logs)
            .contains("onInitFailure=wait: still blocking startup and retrying indefinitely.")
    );
}

#[test]
fn init_success_is_ready_and_quiet_at_warn() {
    let up = Arc::new(AtomicBool::new(true));
    let d = switchable(&up);
    let logs = logs();
    let c = base(&[d.url(), d.url()], &logs).build().expect("build");
    assert!(c.is_ready());
    c.wait_for_ready(None).expect("ready");
    let loud: Vec<_> = crate::sync::lock(&logs)
        .iter()
        .filter(|(l, _)| *l <= Level::Warn)
        .cloned()
        .collect();
    assert!(
        loud.is_empty(),
        "a healthy boot never logs above DEBUG: {loud:?}"
    );
    assert_eq!(d.hits(), 1);
}

#[test]
#[allow(deprecated)]
fn init_failure_deprecated_alias_warns_once() {
    let _serial = crate::sync::lock(&crate::options::DEPRECATION_TEST_LOCK);
    crate::options::reset_deprecation_warnings();
    let logs = logs();
    for _ in 0..2 {
        let c = base(&["http://127.0.0.1:1"], &logs)
            .init_timeout(Duration::from_millis(10))
            .on_init_failure(OnInitFailure::Return)
            .build()
            .expect("Return is an alias of Continue");
        c.close();
    }
    let n = text(&logs)
        .matches(
            "on_init_failure(OnInitFailure::Return) is deprecated; use OnInitFailure::Continue",
        )
        .count();
    assert_eq!(n, 1, "exactly one warning across two builds");
}

#[test]
fn wait_for_ready_honors_timeout_and_close() {
    let c = base(&["http://127.0.0.1:1"], &logs())
        .init_timeout(Duration::from_millis(10))
        .on_init_failure(OnInitFailure::Continue)
        .build()
        .expect("build");
    assert_eq!(
        c.wait_for_ready(Some(Duration::from_millis(30))),
        Err(WaitError::Timeout)
    );
    c.close();
    assert_eq!(c.wait_for_ready(None), Err(WaitError::Closed));
}

#[test]
fn wait_for_ready_async_works_on_another_executor() {
    let up = Arc::new(AtomicBool::new(false));
    let d = switchable(&up);
    let c = fast(base(&[d.url()], &logs()))
        .init_timeout(Duration::from_millis(10))
        .on_init_failure(OnInitFailure::Continue)
        .build()
        .expect("build");
    let r = futures::executor::block_on(c.wait_for_ready_async(Some(Duration::from_millis(30))));
    assert_eq!(r, Err(WaitError::Timeout));
    up.store(true, Ordering::SeqCst);
    futures::executor::block_on(c.wait_for_ready_async(Some(Duration::from_secs(3))))
        .expect("heals");
    c.close();
    let r = futures::executor::block_on(c.wait_for_ready_async(None));
    assert_eq!(r, Ok(()), "already ready");
}

/// `build_async` is executor-neutral: `futures::executor::block_on`, no
/// tokio runtime on the caller's side.
#[test]
fn build_async_runs_under_futures_block_on() {
    let srv = upstream(9, Duration::from_millis(50));
    let c = futures::executor::block_on(base(&[srv.url()], &logs()).build_async())
        .expect("build_async");
    assert_eq!(c.held_generation(), 9);
    let err = futures::executor::block_on(
        base(&["http://127.0.0.1:1"], &logs())
            .init_timeout(Duration::from_millis(50))
            .build_async(),
    )
    .expect_err("fail");
    assert!(matches!(err, BuildError::Init(_)));
}

/// `init_timeout(0)` makes exactly one attempt, then decides.
#[test]
fn zero_init_timeout_makes_one_attempt() {
    let srv = HttpStub::start(|_| StubReply::status(503));
    let err = base(&[srv.url()], &logs())
        .init_timeout(Duration::ZERO)
        .build()
        .expect_err("fail");
    assert_eq!(err.init_error().unwrap().attempts(), 1);
    assert_eq!(srv.hits(), 1);
}

/// The delivery request carries the SDK key as Basic `1:<key>` and the SDK
/// version header.
#[test]
fn request_carries_auth_and_version() {
    let srv = upstream(1, Duration::ZERO);
    let _c = base(&[srv.url()], &logs()).build().expect("build");
    let r = &srv.requests()[0];
    assert!(r.line.starts_with("GET /api/v2/configs"), "{}", r.line);
    use base64::Engine as _;
    let want = format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode("1:secret-sdk-key-123")
    );
    assert_eq!(r.header("Authorization"), Some(want.as_str()));
    assert!(r.header("X-Quonfig-SDK-Version").is_some());
}

/// URL userinfo never becomes a second Authorization header: the SDK key
/// is the only credential sent (Go: `SetBasicAuth` wins over userinfo),
/// on the delivery request and on the telemetry POST.
#[test]
fn userinfo_url_sends_only_the_sdk_key() {
    use base64::Engine as _;
    let srv = upstream(1, Duration::ZERO);
    let telemetry = TelemetryStub::start();
    telemetry.set_default(StubStep::status(200));
    let mut b = Client::builder()
        .sdk_key("secret-sdk-key-123")
        .api_urls([with_userinfo(srv.url(), "u:p")])
        .telemetry_url(with_userinfo(telemetry.url(), "u:p"))
        .telemetry_sync_interval(Duration::from_secs(60))
        .quonfig_user_context(false)
        .sse(false)
        // Refresh is driven by hand: no fallback poller cycles.
        .fallback_poll(false, Duration::ZERO)
        .with_bootstrap_env(BootstrapEnv::Map(Arc::new(HashMap::new())));
    b.delivery_hooks.log = Some(logs());
    let c = b.build().expect("build");
    c.close();
    let want = format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode("1:secret-sdk-key-123")
    );
    let auths = |r: &StubRequest| -> Vec<String> {
        r.headers
            .iter()
            .filter(|(k, _)| k == "authorization")
            .map(|(_, v)| v.clone())
            .collect()
    };
    assert_eq!(auths(&srv.requests()[0]), vec![want.clone()], "delivery");
    assert!(
        telemetry.post_count() >= 1,
        "the close sent the failover window"
    );
    assert_eq!(auths(&telemetry.requests()[0]), vec![want], "telemetry");
}

/// `refresh()` waits for the `on_config_update` delivery it caused.
#[test]
fn refresh_waits_for_the_callback() {
    let generation = Arc::new(AtomicI64::new(1));
    let g = Arc::clone(&generation);
    let srv = HttpStub::start(move |_| StubReply::json(envelope(g.load(Ordering::SeqCst))));
    let calls = Arc::new(AtomicI64::new(0));
    let k = Arc::clone(&calls);
    let mut b = base(&[srv.url()], &logs()).on_config_update(move || {
        std::thread::sleep(Duration::from_millis(50));
        k.fetch_add(1, Ordering::SeqCst);
    });
    b = b.init_timeout(Duration::from_secs(5));
    let c = b.build().expect("build");
    generation.store(2, Ordering::SeqCst);
    c.refresh().expect("refresh");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "the init delivery and the refresh's"
    );
}

/// An environment set in delivery mode is ignored with a WARN; one URL
/// turns failover off with a WARN.
#[test]
fn delivery_mode_config_warnings() {
    let srv = upstream(1, Duration::ZERO);
    let logs = logs();
    let _c = base(&[srv.url()], &logs)
        .environment("Production")
        .init_timeout(Duration::from_secs(3))
        .build()
        .expect("build");
    let out = text(&logs);
    assert!(
        out.contains("the active environment is determined by the SDK key"),
        "{out}"
    );
    assert!(
        out.contains("explicit apiUrls disables automatic failover"),
        "{out}"
    );
    assert!(
        out.contains("InitTimeout <= config-fetch hedge abort"),
        "{out}"
    );
}

#[test]
fn empty_api_urls_are_rejected() {
    let empty: [&str; 0] = [];
    let err = base(&empty, &logs()).build().expect_err("config");
    assert!(matches!(err, BuildError::Config(_)), "{err}");
}

// --- init_conformance_test.go --------------------------------------------

fn with_userinfo(url: &str, userinfo: &str) -> String {
    url.replacen("://", &format!("://{userinfo}@"), 1)
}

fn assert_redacted(err: &BuildError, logs: &Logs, extra: &[&str]) {
    let cause = std::error::Error::source(err.init_error().unwrap())
        .map(ToString::to_string)
        .unwrap_or_default();
    for (name, s) in [
        ("Display", err.to_string()),
        ("source", cause),
        ("logs", text(logs)),
    ] {
        for needle in ["hunter2", "alice"].iter().chain(extra) {
            assert!(!s.contains(needle), "{name} leaks {needle}: {s}");
        }
    }
}

#[test]
fn init_error_redacts_userinfo_and_body() {
    let srv = HttpStub::start(|_| StubReply::status(503).body("UPSTREAM-SECRET-BODY"));
    let logs = logs();
    let err = base(&[&with_userinfo(srv.url(), "alice:hunter2")], &logs)
        .init_timeout(Duration::from_millis(150))
        .build()
        .expect_err("fail");
    assert_eq!(
        err.init_error().unwrap().reason(),
        InitErrorReason::Unavailable
    );
    assert_redacted(&err, &logs, &["UPSTREAM-SECRET-BODY"]);
    let cause = std::error::Error::source(err.init_error().unwrap())
        .unwrap()
        .to_string();
    assert!(cause.contains("503"), "the status is kept: {cause}");
}

#[test]
fn init_transport_error_redacts_userinfo() {
    let logs = logs();
    let err = base(&["http://alice:hunter2@127.0.0.1:1"], &logs)
        .init_timeout(Duration::from_millis(100))
        .build()
        .expect_err("fail");
    assert_redacted(&err, &logs, &[]);
    let cause = std::error::Error::source(err.init_error().unwrap())
        .unwrap()
        .to_string();
    assert!(cause.contains("127.0.0.1:1"), "the host is kept: {cause}");
}

#[test]
fn init_hang_with_userinfo_is_still_timeout() {
    let hang = HttpStub::start(|_| StubReply::hang());
    let logs = logs();
    let err = base(&[&with_userinfo(hang.url(), "alice:hunter2")], &logs)
        .init_timeout(Duration::from_millis(150))
        .build()
        .expect_err("fail");
    assert!(err.init_error().unwrap().is_timeout());
    assert_redacted(&err, &logs, &[]);
}

#[test]
fn init_unauthorized_single_url_wording() {
    let srv = HttpStub::start(|_| StubReply::status(401));
    let logs = logs();
    let _ = base(&[srv.url()], &logs)
        .init_timeout(Duration::from_secs(5))
        .build()
        .expect_err("fail");
    let out = text(&logs);
    assert!(
        out.contains("[quonfig] init FAILED: SDK key rejected (401) by primary. Check the key"),
        "{out}"
    );
    assert!(!out.contains("rejected (401) by primary and secondary"));
}

#[test]
fn init_wait_auth_error_fires_on_later_attempt() {
    let n = AtomicI64::new(0);
    let up = Arc::new(AtomicBool::new(false));
    let u = Arc::clone(&up);
    let srv = HttpStub::start(move |_| {
        if u.load(Ordering::SeqCst) {
            StubReply::json(live_envelope())
        } else if n.fetch_add(1, Ordering::SeqCst) == 0 {
            StubReply::status(503)
        } else {
            StubReply::status(401)
        }
    });
    let u = Arc::clone(&up);
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        u.store(true, Ordering::SeqCst);
    });
    let logs = logs();
    let _c = fast(base(&[srv.url()], &logs))
        .init_timeout(Duration::from_secs(5))
        .on_init_failure(OnInitFailure::Wait)
        .build()
        .expect("wait heals");
    let out = text(&logs);
    assert!(out.contains("level=ERROR msg=[quonfig] init: SDK key rejected (401) by primary. Check the key and environment. onInitFailure=wait"), "{out}");
    assert_eq!(
        out.matches("event=quonfig.init.unauthorized").count(),
        1,
        "logged once"
    );
}

#[test]
fn init_malformed_url_redacts_userinfo() {
    let logs = logs();
    let err = base(&["http://alice:hunter2@127.0.0.1:bad"], &logs)
        .init_timeout(Duration::from_millis(100))
        .build()
        .expect_err("fail");
    assert_redacted(&err, &logs, &[]);
    assert!(
        err.to_string().contains("127.0.0.1:bad"),
        "the host is kept: {err}"
    );
}

#[test]
fn redact_url_table() {
    for (input, want) in [
        (
            "https://alice:hunter2@p.example.test/x",
            "https://p.example.test/x",
        ),
        (
            "http://alice:hunter2@127.0.0.1:bad/a?b",
            "http://127.0.0.1:bad/a?b",
        ),
        ("http://alice@h:bad", "http://h:bad"),
        ("https://p.example.test/a@b", "https://p.example.test/a@b"),
        ("https://p.example.test", "https://p.example.test"),
    ] {
        assert_eq!(redact_url(input), want, "{input}");
    }
}

/// A failed `build_async` closes the half-built client without parking
/// the caller's executor: the final telemetry send (here to a hanging
/// host) runs on the SDK thread while the caller's other tasks keep
/// running. On a `current_thread` runtime a blocking close would stall
/// the ticker below for the whole send.
#[test]
fn failed_build_async_does_not_block_the_callers_executor() {
    let telemetry = TelemetryStub::start();
    telemetry.set_default(StubStep::hang());
    // Two failing legs: the cycle fires both, so the failover window has a
    // hedge to send at close.
    let primary = HttpStub::start(|_| StubReply::status(503));
    let secondary = HttpStub::start(|_| StubReply::status(503));
    let mut b = Client::builder()
        .sdk_key("secret-sdk-key-123")
        .api_urls([primary.url(), secondary.url()])
        .telemetry_url(telemetry.url())
        .telemetry_sync_interval(Duration::from_secs(60))
        .quonfig_user_context(false)
        .sse(false)
        // Refresh is driven by hand: no fallback poller cycles.
        .fallback_poll(false, Duration::ZERO)
        .with_bootstrap_env(BootstrapEnv::Map(Arc::new(HashMap::new())))
        .init_timeout(Duration::from_millis(50));
    b.delivery_hooks.log = Some(logs());
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .expect("runtime");
    let start = Instant::now();
    let (res, ticks) = rt.block_on(async {
        let done = std::cell::Cell::new(false);
        let build = async {
            let r = b.build_async().await;
            done.set(true);
            r
        };
        let ticker = async {
            let mut n = 0u64;
            while !done.get() {
                tokio::time::sleep(Duration::from_millis(10)).await;
                n += 1;
            }
            n
        };
        tokio::join!(build, ticker)
    });
    let elapsed = start.elapsed();
    assert!(matches!(res, Err(BuildError::Init(_))), "{res:?}");
    assert!(
        telemetry.requests().len() + telemetry.holding() >= 1,
        "the close made no telemetry send: the check below would be vacuous"
    );
    assert!(
        elapsed >= Duration::from_secs(1),
        "the hanging send should bound the close: {elapsed:?}"
    );
    // A free executor ticks roughly every 10ms; allow a wide margin for
    // slow runners (a parked one manages about init_timeout / 10ms).
    let expected = elapsed.as_millis() as u64 / 10;
    assert!(
        ticks * 10 >= expected,
        "the caller's executor was parked: {ticks} ticks in {elapsed:?}"
    );
}

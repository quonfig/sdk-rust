//! The fallback poller wired into the client: sdk-go
//! `fallback_poller_engage_test.go` (client rows), `polling_mode_test.go`,
//! the poller assertions of `sse_first_frame_test.go` 9a/9c/9d and
//! `sse_oversized_event_test.go`, and supervisor contract Test 6 (state and
//! liveness across a connect, drop, fallback and reconnect) at the client
//! level.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use log::Level;

use super::sse::tests::envelope_json;
use crate::client::DeliveryTestHooks;
use crate::env::BootstrapEnv;
use crate::sync::lock;
use crate::test_stub::{HttpStub, StubReply, StubStream};
use crate::{BuildError, Client, ClientBuilder, ConnectionState, OnInitFailure};

type Logs = Arc<Mutex<Vec<(Level, String)>>>;

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

fn builder(url: &str, logs: &Logs) -> ClientBuilder {
    let mut b = Client::builder()
        .sdk_key("test-key")
        .api_urls([url])
        .all_telemetry_disabled()
        .quonfig_user_context(false)
        .init_timeout(Duration::from_secs(5))
        .with_bootstrap_env(BootstrapEnv::Map(Arc::new(HashMap::new())));
    b.delivery_hooks = DeliveryTestHooks {
        log: Some(Arc::clone(logs)),
        stream_url: Some(format!("{url}/never-connects")),
        ..DeliveryTestHooks::default()
    };
    b
}

fn poll_until(within: Duration, f: impl Fn() -> bool) -> bool {
    let until = Instant::now() + within;
    while Instant::now() < until {
        if f() {
            return true;
        }
        std::thread::sleep(ms(2));
    }
    f()
}

/// Go `configCountingServer`: a valid envelope on the config path (hits
/// counted), 503 on every other path, so a stream there never connects.
fn config_counting_server() -> (HttpStub, Arc<AtomicUsize>) {
    let hits = Arc::new(AtomicUsize::new(0));
    let h = Arc::clone(&hits);
    let srv = HttpStub::start(move |r| {
        if r.line.contains("/api/v2/configs") {
            h.fetch_add(1, Ordering::SeqCst);
            return StubReply::json(envelope_json(1, "v1"));
        }
        StubReply::status(503)
    });
    (srv, hits)
}

#[test]
fn engages_when_sse_never_connects() {
    let (srv, hits) = config_counting_server();
    let logs = Logs::default();
    let mut b = builder(srv.url(), &logs).fallback_poll(true, ms(20));
    b.delivery_hooks.fallback_threshold = Some(ms(50));
    let c = b.build().expect("build");
    assert!(
        poll_until(Duration::from_secs(3), || c.fallback_poller_active()
            && hits.load(Ordering::SeqCst) >= 3),
        "the fallback poller never engaged although SSE never connected"
    );
    assert_eq!(c.connection_state(), ConnectionState::FallingBack);
    let warn = lock(&logs).iter().any(|(l, m)| {
        *l == Level::Warn
            && m.contains("Layer 2 fallback poller engaged (SSE not connected past threshold)")
    });
    assert!(warn, "{:?}", lock(&logs));
    c.close();
}

#[test]
fn engages_immediately_when_sse_disabled() {
    let (srv, hits) = config_counting_server();
    let logs = Logs::default();
    // The threshold stays at its 120s default: with no stream there is
    // nothing to wait for.
    let c = builder(srv.url(), &logs)
        .sse(false)
        .fallback_poll(true, ms(20))
        .build()
        .expect("build");
    assert!(
        poll_until(Duration::from_secs(3), || c.fallback_poller_active()
            && hits.load(Ordering::SeqCst) >= 3),
        "the fallback poller never engaged with sse(false)"
    );
    assert_eq!(c.connection_state(), ConnectionState::FallingBack);
    let logs = lock(&logs);
    assert!(
        logs.iter()
            .any(|(l, m)| *l == Level::Info && m.contains("engaged (no SSE stream)")),
        "{logs:?}"
    );
    assert!(
        !logs
            .iter()
            .any(|(l, m)| *l == Level::Warn && m.contains("fallback poller")),
        "{logs:?}"
    );
    drop(logs);
    c.close();
}

#[test]
fn polling_mode_announced_at_startup() {
    let (srv, _) = config_counting_server();
    let logs = Logs::default();
    let c = builder(srv.url(), &logs)
        .fallback_poll(true, Duration::from_secs(30))
        .build()
        .expect("build");
    let line = lock(&logs)
        .iter()
        .find(|(l, m)| *l == Level::Info && m.contains("polling configuration"))
        .map(|(_, m)| m.clone())
        .expect("no polling-configuration line");
    assert_eq!(
        line,
        "quonfig: polling configuration mode=sse-with-fallback-poll sse_enabled=true fallback_poll_enabled=true fallback_poll_interval=30s fallback_poll_threshold=2m0s"
    );
    c.close();

    for (sse, poll, mode) in [
        (false, true, "fallback-poll-only"),
        (true, false, "sse-only"),
        (false, false, "no-background-refresh"),
    ] {
        let logs = Logs::default();
        let c = builder(srv.url(), &logs)
            .sse(sse)
            .fallback_poll(poll, if poll { ms(60_000) } else { Duration::ZERO })
            .build()
            .expect("build");
        assert!(
            lock(&logs)
                .iter()
                .any(|(_, m)| m.contains(&format!("mode={mode} "))),
            "{mode}: {:?}",
            lock(&logs)
        );
        c.close();
    }
}

#[test]
fn fallback_poll_rejects_zero_interval_when_enabled() {
    let err = Client::builder()
        .sdk_key("test-key")
        .api_urls(["http://127.0.0.1:9"])
        .fallback_poll(true, Duration::ZERO)
        .build()
        .expect_err("fallback_poll(true, 0) built");
    assert!(matches!(err, BuildError::Config(_)), "{err:?}");
    assert!(err.to_string().contains("fallback poll interval"), "{err}");
}

#[test]
fn disabled_poller_never_engages() {
    let (srv, hits) = config_counting_server();
    let logs = Logs::default();
    let mut b = builder(srv.url(), &logs).fallback_poll(false, Duration::ZERO);
    b.delivery_hooks.fallback_threshold = Some(ms(10));
    let c = b.build().expect("build");
    std::thread::sleep(ms(150));
    assert!(!c.fallback_poller_active());
    assert_eq!(hits.load(Ordering::SeqCst), 1, "init only");
    assert_ne!(c.connection_state(), ConnectionState::FallingBack);
    c.close();
}

/// Go `TestHandleSSEStateChangeEngagesFallbackPoller`: edges driven by hand
/// on a no-stream client move the poller and the state.
#[test]
fn sse_edges_drive_the_poller_and_the_state() {
    let (srv, _) = config_counting_server();
    let logs = Logs::default();
    let mut b = builder(srv.url(), &logs)
        .sse(false)
        .fallback_poll(true, ms(5));
    b.delivery_hooks.fallback_threshold = Some(ms(10));
    let c = b.build().expect("build");
    assert!(
        poll_until(Duration::from_secs(2), || c.fallback_poller_active()),
        "never engaged with sse(false)"
    );
    c.shared().sse_state_changed(true);
    assert!(poll_until(Duration::from_secs(2), || !c.fallback_poller_active()));
    assert_eq!(c.connection_state(), ConnectionState::Connected);

    c.shared().sse_state_changed(false);
    assert!(poll_until(Duration::from_secs(2), || c.fallback_poller_active()));
    assert!(poll_until(Duration::from_secs(1), || c.connection_state()
        == ConnectionState::FallingBack));

    c.shared().sse_state_changed(true);
    assert!(poll_until(Duration::from_secs(2), || !c.fallback_poller_active()));
    assert_eq!(c.connection_state(), ConnectionState::Connected);
    assert!(
        lock(&logs)
            .iter()
            .any(|(l, m)| *l == Level::Info && m.contains("disengaged (SSE recovered)"))
    );
    c.close();
}

/// Go `TestClientConnectionStateAndLastRefreshTransitions`: with the
/// poller off a disconnect edge lands on Disconnected.
#[test]
fn state_transitions_with_the_poller_off() {
    let srv = HttpStub::start(|_| StubReply::status(503));
    let logs = Logs::default();
    let c = builder(srv.url(), &logs)
        .sse(false)
        .fallback_poll(false, Duration::ZERO)
        .on_init_failure(OnInitFailure::Continue)
        .init_timeout(ms(50))
        .build()
        .expect("build");
    assert_eq!(c.connection_state(), ConnectionState::Initializing);
    assert!(c.last_successful_refresh().is_none());
    assert!(!c.fallback_poller_active());
    c.shared().sse_state_changed(true);
    assert_eq!(c.connection_state(), ConnectionState::Connected);
    c.shared().sse_state_changed(false);
    assert_eq!(c.connection_state(), ConnectionState::Disconnected);
    c.close();
}

/// Supervisor contract Test 6 at the client level: initializing until the
/// first frame, connected, disconnected when the stream ends, falling_back
/// once the poller engages, connected again on reconnect, disconnected
/// after close; `last_successful_refresh` advances with each install and
/// survives close.
#[test]
fn test6_state_and_liveness_across_the_lifecycle() {
    let conns = Arc::new(AtomicUsize::new(0));
    let cn = Arc::clone(&conns);
    let srv = HttpStub::start(move |r| {
        if r.line.contains("/api/v2/configs") {
            return StubReply::json(envelope_json(1, "v1"));
        }
        let n = cn.fetch_add(1, Ordering::SeqCst) + 1;
        match n {
            // Connect and deliver one envelope, then end the stream.
            1 => StubReply::stream(|s: &mut StubStream| {
                s.write(format!("data: {}\n\n", envelope_json(2, "v2")).as_bytes());
                s.sleep(ms(100));
            }),
            // Two failed attempts.
            2 | 3 => StubReply::status(503),
            // Then a second envelope on a healthy stream.
            _ => StubReply::stream(|s: &mut StubStream| {
                s.write(format!("data: {}\n\n", envelope_json(3, "v3")).as_bytes());
                s.hold();
            }),
        }
    });
    let logs = Logs::default();
    let mut b = builder(srv.url(), &logs).fallback_poll(true, Duration::from_secs(60));
    b.delivery_hooks.stream_url = Some(srv.url().to_owned());
    b.delivery_hooks.fallback_threshold = Some(ms(200));
    // Record every state seen, from before build returns.
    let seen: Arc<Mutex<Vec<ConnectionState>>> = Arc::default();
    let c = b.build().expect("build");
    let first_refresh = c.last_successful_refresh().expect("init install stamps");
    let stop = Arc::new(AtomicBool::new(false));
    let (cc, s, st) = (c.clone(), Arc::clone(&seen), Arc::clone(&stop));
    let sampler = std::thread::spawn(move || {
        while !st.load(Ordering::Acquire) {
            let v = cc.connection_state();
            let mut s = lock(&s);
            if s.last() != Some(&v) {
                s.push(v);
            }
            drop(s);
            std::thread::sleep(ms(1));
        }
    });
    assert!(
        poll_until(Duration::from_secs(10), || c.held_generation() == 3
            && c.connection_state() == ConnectionState::Connected),
        "never reconnected with v3; states {:?}",
        lock(&seen)
    );
    // Let the sampler see the reconnect too before it stops.
    assert!(poll_until(Duration::from_secs(2), || lock(&seen).last()
        == Some(&ConnectionState::Connected)));
    stop.store(true, Ordering::Release);
    sampler.join().unwrap();
    let states = lock(&seen).clone();
    let want = [
        ConnectionState::Connected,
        ConnectionState::Disconnected,
        ConnectionState::FallingBack,
        ConnectionState::Connected,
    ];
    let mut it = states.iter();
    for w in want {
        assert!(
            it.any(|s| *s == w),
            "states {states:?} do not run through {want:?}"
        );
    }
    let last = c.last_successful_refresh().expect("stamp");
    assert!(last > first_refresh, "liveness did not advance");
    assert!(SystemTime::now().duration_since(last).unwrap_or_default() < Duration::from_secs(5));
    assert!(
        !c.fallback_poller_active(),
        "poller still engaged after reconnect"
    );
    c.close();
    assert!(
        poll_until(Duration::from_secs(2), || c.connection_state()
            == ConnectionState::Disconnected),
        "state after close: {:?}",
        c.connection_state()
    );
    assert_eq!(
        c.last_successful_refresh(),
        Some(last),
        "close kept the stamp"
    );
}

/// Go `TestSSEOversizedEventEngagesFallbackPollerWithBackoff`: every event
/// is over the 4 MiB cap, so the stream never reports connected, the
/// poller engages and keeps config fresh, and the reconnects back off.
#[test]
fn oversized_events_engage_the_poller_with_backoff() {
    let conns = Arc::new(AtomicUsize::new(0));
    let hits = Arc::new(AtomicUsize::new(0));
    let (cn, h) = (Arc::clone(&conns), Arc::clone(&hits));
    let pad = "x".repeat(5 * 1024 * 1024);
    let srv = HttpStub::start(move |r| {
        if r.line.contains("/api/v2/configs") {
            h.fetch_add(1, Ordering::SeqCst);
            return StubReply::json(envelope_json(1, "v1"));
        }
        cn.fetch_add(1, Ordering::SeqCst);
        let ev = format!("id: gen-2\ndata: {{\"configs\":[],\"pad\":\"{pad}\"}}\n\n");
        StubReply::stream(move |s: &mut StubStream| {
            s.write(ev.as_bytes());
            s.hold();
        })
    });
    let logs = Logs::default();
    let start = Instant::now();
    let mut b = builder(srv.url(), &logs).fallback_poll(true, ms(20));
    b.delivery_hooks.stream_url = Some(srv.url().to_owned());
    b.delivery_hooks.fallback_threshold = Some(ms(300));
    let c = b.build().expect("build");
    assert!(
        poll_until(Duration::from_secs(3), || c.fallback_poller_active()
            && hits.load(Ordering::SeqCst) >= 3),
        "the fallback poller never engaged although every SSE event was oversized"
    );
    let el = start.elapsed();
    if el < ms(2500) {
        std::thread::sleep(ms(2500) - el);
    }
    let n = conns.load(Ordering::SeqCst);
    assert!(n <= 4, "{n} SSE attempts in 2.5s (backoff not applied)");
    assert!(
        c.fallback_poller_active(),
        "the poller disengaged: an oversized reconnect reported connected"
    );
    c.close();
}

/// Supervisor contract Test 5 over a live stream: an `on_config_update`
/// that panics once is caught and counted, is not a worker restart on
/// either layer, and the next envelope still installs and delivers. (The
/// `on_connection_state_change` half is N/A: v1 has no public state
/// callback, plan section 5.1.)
#[test]
fn test5_callback_panic_is_isolated_from_the_workers() {
    let srv = HttpStub::start(move |r| {
        if r.line.contains("/api/v2/configs") {
            return StubReply::json(envelope_json(1, "v1"));
        }
        StubReply::stream(|s: &mut StubStream| {
            s.write(format!("data: {}\n\n", envelope_json(2, "v2")).as_bytes());
            s.write(format!("data: {}\n\n", envelope_json(3, "v3")).as_bytes());
            s.hold();
        })
    });
    let logs = Logs::default();
    let calls = Arc::new(AtomicUsize::new(0));
    let cc = Arc::clone(&calls);
    let mut b = builder(srv.url(), &logs).on_config_update(move || {
        // The init install's delivery is the first: it panics.
        assert!(
            cc.fetch_add(1, Ordering::SeqCst) != 0,
            "user callback exploded"
        );
    });
    b.delivery_hooks.stream_url = Some(srv.url().to_owned());
    let c = b.build().expect("build");
    assert!(
        poll_until(Duration::from_secs(5), || c.held_generation() == 3
            && calls.load(Ordering::SeqCst) >= 3),
        "the later envelopes were not installed and delivered"
    );
    let stats = &c.shared().callbacks.as_ref().expect("callbacks").stats;
    let (deliveries, errors) = (
        stats.deliveries.load(Ordering::Relaxed),
        stats.errors.load(Ordering::Relaxed),
    );
    assert_eq!(errors, 1, "callback_errors_total{{on_config_update}}");
    assert!(deliveries >= 3);
    let m = &c.shared().sse_metrics;
    assert_eq!(
        m.restarts_stream_ended.load(Ordering::Relaxed),
        0,
        "layer 1"
    );
    assert_eq!(
        m.restarts_connect_failed.load(Ordering::Relaxed),
        0,
        "layer 1"
    );
    assert_eq!(c.shared().supervisor_restarts(2), 0, "layer 2");
    assert_eq!(c.connection_state(), ConnectionState::Connected);
    assert!(c.last_successful_refresh().is_some());
    c.close();
}

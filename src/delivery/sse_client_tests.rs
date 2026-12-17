//! The SSE stream wired into the client: supervisor contract Test 9
//! (`sse_first_frame_test.go` 9a-9d) and Test 10 (size caps) against a
//! local server, plus the client rows of `sse_client_test.go`,
//! `sse_state_order_test.go` and the SSE path of
//! `guard_rejected_counting_test.go` / `refresh_liveness_test.go`.
//!
//! As in Go's `firstFrameRig`, the fallback poller polls every 20ms once
//! engaged; its threshold is 10s unless a test shrinks it (9a, 9c: 1s).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use log::Level;

use super::sse::tests::envelope_json;
use crate::client::DeliveryTestHooks;
use crate::env::BootstrapEnv;
use crate::sync::lock;
use crate::test_stub::{HttpStub, StubReply, StubRequest, StubStream};
use crate::wait::{WaitHook, WaitKind};
use crate::{Client, ClientBuilder, ConnectionState, OnInitFailure};

type Logs = Arc<Mutex<Vec<(Level, String)>>>;
type StreamBody = Arc<dyn Fn(usize, &mut StubStream) + Send + Sync>;

/// Go `firstFrameRig`: the config endpoint serves v1 on the init fetch and
/// v2 after; every other path is the stream, with the 200 headers already
/// sent when `body` runs (with the 1-based attempt number).
struct Rig {
    _srv: HttpStub,
    client: Client,
    sse_conns: Arc<AtomicUsize>,
    config_hits: Arc<AtomicUsize>,
    start: Instant,
    edges: Arc<Mutex<Vec<(bool, Instant)>>>,
    sse_sleeps: Arc<Mutex<Vec<Duration>>>,
    saw_connected: Arc<Mutex<Option<Instant>>>,
    /// `fallback_poller_active()` was ever true.
    saw_poller: Arc<AtomicBool>,
    logs: Logs,
    stop_sampling: Arc<AtomicBool>,
}

fn builder(url: &str, logs: &Logs) -> ClientBuilder {
    let mut b = Client::builder()
        .sdk_key("test-key")
        .api_urls([url])
        .all_telemetry_disabled()
        .quonfig_user_context(false)
        .init_timeout(Duration::from_secs(5))
        .fallback_poll(true, Duration::from_millis(20))
        .with_bootstrap_env(BootstrapEnv::Map(Arc::new(HashMap::new())));
    b.delivery_hooks = DeliveryTestHooks {
        log: Some(Arc::clone(logs)),
        stream_url: Some(url.to_owned()),
        fallback_threshold: Some(Duration::from_secs(10)),
        ..DeliveryTestHooks::default()
    };
    b
}

fn is_config(r: &StubRequest) -> bool {
    r.line.contains("/api/v2/configs")
}

impl Rig {
    fn new(body: impl Fn(usize, &mut StubStream) + Send + Sync + 'static) -> Self {
        Self::with(body, |b| b)
    }

    fn with(
        body: impl Fn(usize, &mut StubStream) + Send + Sync + 'static,
        configure: impl FnOnce(ClientBuilder) -> ClientBuilder,
    ) -> Self {
        let sse_conns = Arc::new(AtomicUsize::new(0));
        let config_hits = Arc::new(AtomicUsize::new(0));
        let (sc, ch) = (Arc::clone(&sse_conns), Arc::clone(&config_hits));
        let body: StreamBody = Arc::new(body);
        let srv = HttpStub::start(move |r| {
            if is_config(r) {
                let v = if ch.fetch_add(1, Ordering::SeqCst) == 0 {
                    envelope_json(1, "v1")
                } else {
                    envelope_json(2, "v2")
                };
                return StubReply::json(v);
            }
            let n = sc.fetch_add(1, Ordering::SeqCst) + 1;
            let body = Arc::clone(&body);
            StubReply::stream(move |s: &mut StubStream| body(n, s))
        });
        let logs: Logs = Arc::default();
        let edges: Arc<Mutex<Vec<(bool, Instant)>>> = Arc::default();
        let sse_sleeps: Arc<Mutex<Vec<Duration>>> = Arc::default();
        let mut b = builder(srv.url(), &logs);
        let e = Arc::clone(&edges);
        b.delivery_hooks.sse_observer = Some(Arc::new(move |v| lock(&e).push((v, Instant::now()))));
        let s = Arc::clone(&sse_sleeps);
        b.delivery_hooks.wait = WaitHook::default().mapped(Arc::new(move |k, d| {
            if k == WaitKind::SseBackoff {
                lock(&s).push(d);
            }
            d
        }));
        let start = Instant::now();
        let client = configure(b).build().expect("build");
        assert_eq!(value(&client), "v1", "init value");

        // Sample the public state continuously, so a brief connected flap
        // between two observations still counts.
        let saw_connected: Arc<Mutex<Option<Instant>>> = Arc::default();
        let stop_sampling = Arc::new(AtomicBool::new(false));
        let saw_poller = Arc::new(AtomicBool::new(false));
        let (c, saw, stop, sp) = (
            client.clone(),
            Arc::clone(&saw_connected),
            Arc::clone(&stop_sampling),
            Arc::clone(&saw_poller),
        );
        std::thread::spawn(move || {
            while !stop.load(Ordering::Acquire) {
                if c.connection_state() == ConnectionState::Connected {
                    lock(&saw).get_or_insert_with(Instant::now);
                }
                if c.fallback_poller_active() {
                    sp.store(true, Ordering::Release);
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        });
        Self {
            _srv: srv,
            client,
            sse_conns,
            config_hits,
            start,
            edges,
            sse_sleeps,
            saw_connected,
            saw_poller,
            logs,
            stop_sampling,
        }
    }

    fn connected_edges(&self) -> Vec<Instant> {
        lock(&self.edges)
            .iter()
            .filter(|(v, _)| *v)
            .map(|(_, t)| *t)
            .collect()
    }

    fn sleeps(&self) -> Vec<Duration> {
        lock(&self.sse_sleeps).clone()
    }

    fn conns(&self) -> usize {
        self.sse_conns.load(Ordering::SeqCst)
    }

    fn sleep_until(&self, after_start: Duration) {
        let t = self.start + after_start;
        let now = Instant::now();
        if t > now {
            std::thread::sleep(t - now);
        }
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.stop_sampling.store(true, Ordering::Release);
        self.client.close();
    }
}

fn value(c: &Client) -> String {
    c.get_string("ff.value", None)
        .ok()
        .flatten()
        .unwrap_or_default()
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

// --- Test 9: the first-frame rule ----------------------------------------

/// 9a: every attempt is 200 + headers, then close.
#[test]
fn first_frame_9a_headers_only_is_a_failed_attempt() {
    // The threshold (1s) is longer than the longest reconnect sleep at the
    // initial delay (500ms). With the backoff reset and the engage timer
    // cancelled on every 200, the stream is never down that long, so the
    // poller never engages and config stays frozen at v1. Only treating
    // the frameless 200 as a failed attempt lets the timer run out.
    let rig = Rig::with(
        |_, _| {},
        |mut b| {
            b.delivery_hooks.fallback_threshold = Some(Duration::from_secs(1));
            b
        },
    );
    // Anti-vacuity: assert through the value the fallback poller delivers.
    assert!(
        poll_until(Duration::from_secs(3), || rig
            .client
            .fallback_poller_active()
            && value(&rig.client) == "v2"),
        "the fallback poller never delivered v2: frameless 200s kept cancelling the engage timer"
    );
    assert_eq!(rig.client.connection_state(), ConnectionState::FallingBack);
    rig.sleep_until(Duration::from_secs(3));
    // Requested sleeps are >= 250ms, 500ms, 1s, 2s (Test 2), so at most 4
    // attempts fit in 3s; a backoff reset on every 200 allows about 10.
    assert!(
        rig.conns() <= 4,
        "{} SSE attempts in 3s (backoff reset on a frameless 200)",
        rig.conns()
    );
    assert!(rig.conns() >= 2, "only {} attempts", rig.conns());
    for (i, s) in rig.sleeps().iter().enumerate() {
        let floor = (Duration::from_millis(250) * (1 << i)).min(Duration::from_secs(15));
        assert!(*s >= floor, "sleep #{i} = {s:?}, want >= {floor:?}");
    }
    assert!(
        rig.connected_edges().is_empty(),
        "a frameless 200 reported connected"
    );
    assert!(
        lock(&rig.saw_connected).is_none(),
        "connection_state() was Connected after frameless 200s"
    );
    assert_eq!(rig.client.connection_state(), ConnectionState::FallingBack);
}

/// 9b: headers early, the first frame (a keepalive) 1s later.
#[test]
fn first_frame_9b_connected_at_first_frame_not_headers() {
    let sent_at: Arc<Mutex<Option<Instant>>> = Arc::default();
    let sa = Arc::clone(&sent_at);
    let rig = Rig::new(move |_, s| {
        if !s.sleep(Duration::from_secs(1)) {
            return;
        }
        *lock(&sa) = Some(Instant::now());
        s.write(b": keepalive\n\n");
        s.hold();
    });
    assert!(poll_until(Duration::from_secs(3), || lock(&sent_at).is_some()));
    let sent = lock(&sent_at).expect("sent");
    assert!(poll_until(Duration::from_secs(2), || {
        rig.client.connection_state() == ConnectionState::Connected
    }));
    std::thread::sleep(Duration::from_millis(500));
    let edges = rig.connected_edges();
    assert_eq!(edges.len(), 1, "connected edges");
    let early = Duration::from_millis(50);
    assert!(
        edges[0] + early >= sent,
        "connected edge {:?} before the first frame",
        sent - edges[0]
    );
    let seen = lock(&rig.saw_connected).expect("saw connected");
    assert!(seen + early >= sent, "Connected before the first frame");
    assert_eq!(rig.conns(), 1);
}

/// 9c: one keepalive then close, every attempt.
#[test]
fn first_frame_9c_keepalive_then_close_resets_backoff() {
    let rig = Rig::with(
        |_, s| {
            s.write(b": keepalive\n\n");
        },
        |mut b| {
            b.delivery_hooks.fallback_threshold = Some(Duration::from_secs(1));
            b
        },
    );
    rig.sleep_until(Duration::from_millis(2500));
    let conns = rig.conns();
    let edges = rig.connected_edges().len();
    assert!(conns >= 3, "{conns} attempts in 2.5s, want >= 3");
    assert!(
        edges + 1 >= conns && edges <= conns,
        "{edges} connected edges for {conns} attempts"
    );
    for (i, s) in rig.sleeps().iter().enumerate() {
        assert!(
            *s <= Duration::from_millis(500),
            "sleep #{i} = {s:?}: a session with a frame must reset the backoff"
        );
    }
    assert!(
        !rig.saw_poller.load(Ordering::Acquire),
        "the fallback poller engaged although every attempt delivered a keepalive"
    );
    assert_eq!(value(&rig.client), "v1", "no poll should have run");
}

/// 9d: control, a snapshot envelope on a held stream.
#[test]
fn first_frame_9d_snapshot_connects() {
    let rig = Rig::new(|_, s| {
        s.write(format!("id: gen-2\ndata: {}\n\n", envelope_json(2, "v2")).as_bytes());
        s.hold();
    });
    assert!(
        poll_until(Duration::from_secs(3), || {
            rig.client.connection_state() == ConnectionState::Connected
                && value(&rig.client) == "v2"
        }),
        "the snapshot did not connect and install v2"
    );
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(rig.connected_edges().len(), 1);
    assert!(
        !rig.client.fallback_poller_active(),
        "the fallback poller engaged on a healthy stream"
    );
    assert_eq!(rig.config_hits.load(Ordering::SeqCst), 1, "init only");
    assert_eq!(rig.client.held_generation(), 2);
    assert!(!rig.client.sse_failed_over_to_secondary());
    let m = &rig.client.shared().sse_metrics;
    assert_eq!(m.connect_attempts.load(Ordering::Relaxed), 1);
    assert_eq!(m.restarts_connect_failed.load(Ordering::Relaxed), 0);
}

// --- Test 10: size caps ---------------------------------------------------

/// 10.1: an envelope padded past 4 MiB on a held stream.
#[test]
fn size_cap_oversized_snapshot_never_connects_and_warns_once() {
    let pad = "x".repeat(super::sse::SSE_MAX_LINE + 1);
    let rig = Rig::new(move |_, s| {
        let ev = format!(
            "id: g2\ndata: {{\"configs\":[],\"meta\":{{\"version\":\"g2\",\"generation\":2}},\"pad\":\"{pad}\"}}\n\n"
        );
        s.write(ev.as_bytes());
        s.hold();
    });
    assert!(
        poll_until(Duration::from_secs(10), || rig.conns() >= 2),
        "fewer than 2 SSE connects"
    );
    std::thread::sleep(Duration::from_millis(300));
    let sleeps = rig.sleeps();
    assert!(
        sleeps.len() >= 2 && sleeps[1] >= Duration::from_millis(500),
        "gaps did not grow: {sleeps:?}"
    );
    assert!(lock(&rig.saw_connected).is_none(), "reported Connected");
    assert!(rig.connected_edges().is_empty());
    let warns = lock(&rig.logs)
        .iter()
        .filter(|(l, m)| *l == Level::Warn && m.contains("4194304"))
        .count();
    assert_eq!(warns, 1, "{:?}", lock(&rig.logs));
    assert_eq!(
        rig.client.held_generation(),
        1,
        "the oversized event installed"
    );
}

/// 10.5: a 3 MiB envelope over SSE installs.
#[test]
fn size_cap_control_three_mib_envelope_installs() {
    let big = "b".repeat(3 * 1024 * 1024);
    let rig = Rig::new(move |_, s| {
        s.write(format!("data: {}\n\n", envelope_json(2, &big)).as_bytes());
        s.hold();
    });
    assert!(
        poll_until(Duration::from_secs(5), || rig.client.held_generation() == 2),
        "a 3 MiB envelope did not install"
    );
    assert_eq!(value(&rig.client).len(), 3 * 1024 * 1024);
}

// --- liveness, guard, lifecycle --------------------------------------------

/// A same-generation redelivery is a guard no-op that still stamps
/// liveness; a keepalive never does (contract vocabulary; Go
/// `handleSSEEnvelope`).
#[test]
fn sse_guard_noop_stamps_liveness_and_keepalive_does_not() {
    let go = Arc::new(AtomicBool::new(false));
    let g = Arc::clone(&go);
    let rig = Rig::new(move |_, s| {
        s.write(b": keepalive\n\n");
        while !g.load(Ordering::Acquire) {
            if !s.sleep(Duration::from_millis(10)) {
                return;
            }
        }
        s.write(format!("data: {}\n\n", envelope_json(1, "v1")).as_bytes());
        s.hold();
    });
    assert!(poll_until(Duration::from_secs(3), || {
        rig.client.connection_state() == ConnectionState::Connected
    }));
    let before = rig.client.last_successful_refresh().expect("init stamp");
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(
        rig.client.last_successful_refresh(),
        Some(before),
        "a keepalive stamped liveness"
    );
    go.store(true, Ordering::Release);
    assert!(
        poll_until(Duration::from_secs(3), || {
            rig.client.last_successful_refresh() > Some(before)
        }),
        "a same-generation SSE message did not stamp liveness"
    );
    assert_eq!(rig.client.config_install_count(), 1);
}

#[test]
fn sse_install_runs_on_config_update() {
    let calls = Arc::new(AtomicUsize::new(0));
    let c = Arc::clone(&calls);
    let rig = Rig::with(
        |_, s| {
            s.write(format!("data: {}\n\n", envelope_json(2, "v2")).as_bytes());
            s.hold();
        },
        move |b| {
            b.on_config_update(move || {
                c.fetch_add(1, Ordering::SeqCst);
            })
        },
    );
    assert!(poll_until(Duration::from_secs(3), || calls
        .load(Ordering::SeqCst)
        >= 2));
    assert_eq!(value(&rig.client), "v2");
}

#[test]
fn sse_disabled_never_connects() {
    let rig = Rig::with(
        |_, s| s.hold(),
        |b| b.sse(false).fallback_poll(false, Duration::ZERO),
    );
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(rig.conns(), 0);
    assert_eq!(rig.client.connection_state(), ConnectionState::Initializing);
}

#[test]
fn close_stops_the_stream() {
    let rig = Rig::new(|_, s| {
        s.write(b": keepalive\n\n");
        s.hold();
    });
    assert!(poll_until(Duration::from_secs(3), || {
        rig.client.connection_state() == ConnectionState::Connected
    }));
    rig.client.close();
    assert!(
        poll_until(Duration::from_secs(2), || {
            rig.client.connection_state() == ConnectionState::Disconnected
        }),
        "state after close: {}",
        rig.client.connection_state()
    );
    let n = rig.conns();
    std::thread::sleep(Duration::from_millis(1200));
    assert_eq!(rig.conns(), n, "the stream reconnected after close");
}

/// The stream starts only once init has a config, so the first HTTP fetch
/// always beats SSE; a failed init never starts it.
#[test]
fn failed_init_never_starts_the_stream() {
    let sse = Arc::new(AtomicUsize::new(0));
    let s2 = Arc::clone(&sse);
    let srv = HttpStub::start(move |r| {
        if is_config(r) {
            return StubReply::status(503);
        }
        s2.fetch_add(1, Ordering::SeqCst);
        StubReply::stream(|s: &mut StubStream| s.hold())
    });
    let logs: Logs = Arc::default();
    let err = builder(srv.url(), &logs)
        .init_timeout(Duration::from_millis(300))
        .build();
    assert!(err.is_err());
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(sse.load(Ordering::SeqCst), 0);
}

/// Under `Continue` the stream starts at the decision and heals the client.
#[test]
fn continue_client_heals_over_the_stream() {
    let srv = HttpStub::start(move |r| {
        if is_config(r) {
            return StubReply::status(503);
        }
        StubReply::stream(|s: &mut StubStream| {
            s.write(format!("data: {}\n\n", envelope_json(4, "healed")).as_bytes());
            s.hold();
        })
    });
    let logs: Logs = Arc::default();
    let c = builder(srv.url(), &logs)
        .init_timeout(Duration::from_millis(200))
        .on_init_failure(OnInitFailure::Continue)
        .build()
        .expect("continue builds");
    assert!(
        poll_until(Duration::from_secs(3), || c.is_ready()
            && value(&c) == "healed"),
        "the stream did not heal the continue client"
    );
    assert_eq!(c.resolved_from(), None, "an SSE install has no HTTP leg");
    c.close();
}

//! Ported from sdk-go `fallback_poller_test.go`,
//! `fallback_poller_engage_test.go` (unit rows) and
//! `fallback_poller_panic_test.go`.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::FutureExt as _;
use tokio::sync::watch;

use super::*;

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

/// A poller whose fetch counts calls and answers `answer(call)`.
fn poller(
    interval: Duration,
    threshold: Duration,
    answer: impl Fn(u32) -> Result<(), FetchError> + Send + Sync + 'static,
) -> (Arc<FallbackPoller>, Arc<AtomicU32>) {
    let fetches = Arc::new(AtomicU32::new(0));
    let f = Arc::clone(&fetches);
    let answer = Arc::new(answer);
    let mut cfg = PollerConfig::new(interval, threshold);
    cfg.fetch = Some(Arc::new(move || {
        let n = f.fetch_add(1, Ordering::SeqCst) + 1;
        let a = Arc::clone(&answer);
        async move { a(n) }.boxed()
    }));
    (Arc::new(FallbackPoller::new(cfg)), fetches)
}

fn ok(_: u32) -> Result<(), FetchError> {
    Ok(())
}

/// Runs the poller in a task; the returned sender stops it.
fn spawn(
    p: &Arc<FallbackPoller>,
) -> (
    watch::Sender<bool>,
    tokio::task::JoinHandle<Result<(), String>>,
) {
    let (tx, rx) = watch::channel(false);
    let h = tokio::spawn(Arc::clone(p).run(rx));
    (tx, h)
}

async fn wait_for(within: Duration, f: impl Fn() -> bool, msg: &str) {
    let until = Instant::now() + within;
    while Instant::now() < until {
        if f() {
            return;
        }
        tokio::time::sleep(ms(2)).await;
    }
    assert!(f(), "wait_for timed out: {msg}");
}

#[tokio::test]
async fn idle_while_connected() {
    let (p, fetches) = poller(ms(10), ms(10), ok);
    let (stop, h) = spawn(&p);
    p.set_sse_connected(true);
    tokio::time::sleep(ms(60)).await;
    assert_eq!(fetches.load(Ordering::SeqCst), 0);
    assert!(!p.active());
    stop.send_replace(true);
    assert_eq!(h.await.unwrap(), Ok(()));
}

#[tokio::test]
async fn engages_after_threshold() {
    let engaged = Arc::new(AtomicU32::new(0));
    let (fetches, p) = {
        let f = Arc::new(AtomicU32::new(0));
        let fc = Arc::clone(&f);
        let mut cfg = PollerConfig::new(ms(10), ms(20));
        cfg.fetch = Some(Arc::new(move || {
            fc.fetch_add(1, Ordering::SeqCst);
            async { Ok(()) }.boxed()
        }));
        let e = Arc::clone(&engaged);
        cfg.on_engage = Some(Arc::new(move || {
            e.fetch_add(1, Ordering::SeqCst);
        }));
        (f, Arc::new(FallbackPoller::new(cfg)))
    };
    let (stop, h) = spawn(&p);
    p.set_sse_connected(false);
    wait_for(
        Duration::from_secs(1),
        || fetches.load(Ordering::SeqCst) >= 2,
        "poller never engaged and fetched after the threshold",
    )
    .await;
    assert!(p.active());
    assert_eq!(engaged.load(Ordering::SeqCst), 1);
    stop.send_replace(true);
    h.await.unwrap().unwrap();
}

#[tokio::test]
async fn cancelled_by_reconnect_before_threshold() {
    let (p, fetches) = poller(ms(5), ms(100), ok);
    let (stop, h) = spawn(&p);
    p.set_sse_connected(false);
    tokio::time::sleep(ms(20)).await;
    p.set_sse_connected(true);
    tokio::time::sleep(ms(150)).await;
    assert_eq!(fetches.load(Ordering::SeqCst), 0);
    assert!(!p.active());
    stop.send_replace(true);
    h.await.unwrap().unwrap();
}

#[tokio::test]
async fn disengages_on_reconnect() {
    let disengaged = Arc::new(AtomicU32::new(0));
    let fetches = Arc::new(AtomicU32::new(0));
    let mut cfg = PollerConfig::new(ms(5), ms(5));
    let fc = Arc::clone(&fetches);
    cfg.fetch = Some(Arc::new(move || {
        fc.fetch_add(1, Ordering::SeqCst);
        async { Ok(()) }.boxed()
    }));
    let d = Arc::clone(&disengaged);
    cfg.on_disengage = Some(Arc::new(move || {
        d.fetch_add(1, Ordering::SeqCst);
    }));
    let p = Arc::new(FallbackPoller::new(cfg));
    let (stop, h) = spawn(&p);
    p.set_sse_connected(false);
    wait_for(ms(500), || p.active(), "poller never engaged").await;
    let at_engage = fetches.load(Ordering::SeqCst);
    p.set_sse_connected(true);
    wait_for(ms(500), || !p.active(), "poller never disengaged").await;
    wait_for(
        ms(500),
        || disengaged.load(Ordering::SeqCst) >= 1,
        "no disengage callback",
    )
    .await;
    assert_eq!(disengaged.load(Ordering::SeqCst), 1);
    tokio::time::sleep(ms(50)).await;
    assert!(
        fetches.load(Ordering::SeqCst) <= at_engage + 1,
        "fetches kept growing after disengage"
    );
    stop.send_replace(true);
    h.await.unwrap().unwrap();
}

#[tokio::test]
async fn stops_on_stop_signal() {
    let (p, _) = poller(ms(5), ms(5), ok);
    let (stop, h) = spawn(&p);
    p.set_sse_connected(false);
    wait_for(ms(200), || p.active(), "poller never engaged").await;
    stop.send_replace(true);
    tokio::time::timeout(Duration::from_secs(1), h)
        .await
        .expect("poller did not exit on stop")
        .unwrap()
        .unwrap();
}

/// Rapid flapping from several threads does not wedge the poller.
#[tokio::test]
async fn handles_rapid_state_flapping() {
    let (p, _) = poller(ms(1), ms(1), ok);
    let (stop, h) = spawn(&p);
    let threads: Vec<_> = (0..4)
        .map(|_| {
            let p = Arc::clone(&p);
            std::thread::spawn(move || {
                for j in 0..200 {
                    p.set_sse_connected(j % 2 == 0);
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    tokio::time::sleep(ms(20)).await;
    stop.send_replace(true);
    tokio::time::timeout(Duration::from_secs(2), h)
        .await
        .expect("poller wedged after rapid flapping")
        .unwrap()
        .unwrap();
}

/// Fetch errors do not stop the poller.
#[tokio::test]
async fn survives_fetch_errors() {
    let (p, fetches) = poller(ms(5), ms(5), |_| {
        Err(FetchError::new("simulated".into(), Some(503)))
    });
    let (stop, h) = spawn(&p);
    p.set_sse_connected(false);
    wait_for(
        ms(500),
        || fetches.load(Ordering::SeqCst) >= 3,
        "poller stopped fetching after an error",
    )
    .await;
    assert!(!p.auth_failed());
    stop.send_replace(true);
    h.await.unwrap().unwrap();
}

/// qfg-9dxb.2: with no edge at all the engage timer runs from start.
#[tokio::test]
async fn engages_without_any_state_edge() {
    let (p, fetches) = poller(ms(5), ms(10), ok);
    let (stop, h) = spawn(&p);
    wait_for(
        Duration::from_secs(1),
        || p.active() && fetches.load(Ordering::SeqCst) >= 2,
        "poller never engaged without a state edge",
    )
    .await;
    stop.send_replace(true);
    h.await.unwrap().unwrap();
}

/// No stream: engaged at once, threshold ignored.
#[tokio::test]
async fn no_stream_engages_immediately() {
    let fetches = Arc::new(AtomicU32::new(0));
    let fc = Arc::clone(&fetches);
    let mut cfg = PollerConfig::new(ms(5), Duration::ZERO);
    cfg.no_stream = true;
    cfg.fetch = Some(Arc::new(move || {
        fc.fetch_add(1, Ordering::SeqCst);
        async { Ok(()) }.boxed()
    }));
    let p = Arc::new(FallbackPoller::new(cfg));
    let (stop, h) = spawn(&p);
    wait_for(
        ms(500),
        || p.active() && fetches.load(Ordering::SeqCst) >= 3,
        "no-stream poller did not engage",
    )
    .await;
    stop.send_replace(true);
    h.await.unwrap().unwrap();
}

/// A restart while SSE is connected does not arm the engage timer.
#[tokio::test]
async fn restart_while_connected_stays_idle() {
    let (p, fetches) = poller(ms(5), ms(10), ok);
    p.set_sse_connected(true);
    let _ = p.take_pending(); // consumed by a previous run
    let (stop, h) = spawn(&p);
    tokio::time::sleep(ms(60)).await;
    stop.send_replace(true);
    h.await.unwrap().unwrap();
    assert!(!p.active());
    assert_eq!(fetches.load(Ordering::SeqCst), 0);
}

/// qfg-goi1.10.14: a run restarted after a panic while engaged must not
/// inherit the engaged flag, or it never polls again.
#[tokio::test]
async fn reengages_after_recovered_panic() {
    let engages = Arc::new(AtomicU32::new(0));
    let fetches = Arc::new(AtomicU32::new(0));
    let mut cfg = PollerConfig::new(ms(10), ms(10));
    let fc = Arc::clone(&fetches);
    cfg.fetch = Some(Arc::new(move || {
        let n = fc.fetch_add(1, Ordering::SeqCst) + 1;
        async move {
            assert!(n != 1, "fetch exploded while engaged");
            Ok(())
        }
        .boxed()
    }));
    let e = Arc::clone(&engages);
    cfg.on_engage = Some(Arc::new(move || {
        e.fetch_add(1, Ordering::SeqCst);
    }));
    let logs: crate::telemetry::transport::LogSink = Arc::default();
    cfg.log.capture = Some(Arc::clone(&logs));
    let p = Arc::new(FallbackPoller::new(cfg));
    let (stop, rx) = watch::channel(false);
    // A minimal supervisor: restart run after a panic.
    let pp = Arc::clone(&p);
    let sup = tokio::spawn(async move {
        loop {
            let r = tokio::spawn(Arc::clone(&pp).run(rx.clone())).await;
            if *rx.borrow() || r.is_ok() {
                return;
            }
        }
    });
    wait_for(
        Duration::from_secs(1),
        || fetches.load(Ordering::SeqCst) >= 3,
        "poller did not re-engage after a recovered panic",
    )
    .await;
    assert!(engages.load(Ordering::SeqCst) >= 2);
    assert!(p.active());
    assert!(
        lock(&logs)
            .iter()
            .any(|(l, m)| *l == log::Level::Warn && m.contains("restarted while engaged")),
    );
    stop.send_replace(true);
    sup.await.unwrap();
}

// --- The auth-failed state machine, unit level ----------------------------

fn auth_err(status: u16) -> FetchError {
    FetchError::auth_rejected(
        format!("unexpected status {status}"),
        status,
        "primary.example:443".into(),
    )
}

struct AuthRig {
    p: Arc<FallbackPoller>,
    fetches: Arc<AtomicU32>,
    waits: Arc<Mutex<Vec<(WaitKind, Duration)>>>,
    edges: Arc<Mutex<Vec<bool>>>,
    logs: crate::telemetry::transport::LogSink,
}

fn auth_rig(
    no_stream: bool,
    interval: Duration,
    answer: impl Fn(u32) -> Result<(), FetchError> + Send + Sync + 'static,
) -> AuthRig {
    let fetches = Arc::new(AtomicU32::new(0));
    let waits: Arc<Mutex<Vec<(WaitKind, Duration)>>> = Arc::default();
    let edges: Arc<Mutex<Vec<bool>>> = Arc::default();
    let logs: crate::telemetry::transport::LogSink = Arc::default();
    let mut cfg = PollerConfig::new(interval, DEFAULT_THRESHOLD);
    cfg.no_stream = no_stream;
    let (f, answer) = (Arc::clone(&fetches), Arc::new(answer));
    cfg.fetch = Some(Arc::new(move || {
        let n = f.fetch_add(1, Ordering::SeqCst) + 1;
        let a = Arc::clone(&answer);
        async move { a(n) }.boxed()
    }));
    let e = Arc::clone(&edges);
    cfg.on_auth_failed = Some(Arc::new(move |v| lock(&e).push(v)));
    let w = Arc::clone(&waits);
    // Record the request, wait 1/2000 of it.
    cfg.wait = WaitHook::default().mapped(Arc::new(move |k, d| {
        lock(&w).push((k, d));
        d / 2000
    }));
    cfg.log.capture = Some(Arc::clone(&logs));
    AuthRig {
        p: Arc::new(FallbackPoller::new(cfg)),
        fetches,
        waits,
        edges,
        logs,
    }
}

fn level_count(logs: &crate::telemetry::transport::LogSink, level: log::Level) -> usize {
    lock(logs).iter().filter(|(l, _)| *l == level).count()
}

/// Polling mode: the first rejected poll enters; probes wait max(T,
/// interval); the first accepted probe leaves and polling resumes.
#[tokio::test]
async fn auth_failed_enters_probes_and_exits_in_polling_mode() {
    for interval in [Duration::from_secs(60), Duration::from_secs(400)] {
        let r = auth_rig(true, interval, |n| {
            if n <= 3 { Err(auth_err(401)) } else { Ok(()) }
        });
        let (stop, h) = spawn(&r.p);
        let fetches = Arc::clone(&r.fetches);
        wait_for(
            Duration::from_secs(5),
            || fetches.load(Ordering::SeqCst) >= 5,
            "never left auth-failed",
        )
        .await;
        stop.send_replace(true);
        h.await.unwrap().unwrap();
        assert_eq!(*lock(&r.edges), vec![true, false]);
        let probes: Vec<Duration> = lock(&r.waits)
            .iter()
            .filter(|(k, _)| *k == WaitKind::Probe)
            .map(|(_, d)| *d)
            .collect();
        assert_eq!(probes.len(), 3, "{probes:?}");
        for w in probes {
            let (lo, hi) = if interval > AUTH_PROBE_MAX {
                (interval, interval)
            } else {
                (AUTH_PROBE_MIN, AUTH_PROBE_MAX)
            };
            assert!(
                w >= lo && w <= hi,
                "probe wait {w:?} outside [{lo:?}, {hi:?}]"
            );
        }
        assert_eq!(level_count(&r.logs, log::Level::Error), 1);
        assert_eq!(level_count(&r.logs, log::Level::Info), 1);
        assert_eq!(level_count(&r.logs, log::Level::Warn), 0);
        let err = lock(&r.logs)
            .iter()
            .find(|(l, _)| *l == log::Level::Error)
            .map(|(_, m)| m.clone())
            .unwrap();
        assert!(
            err.contains("status=401") && err.contains("primary.example:443"),
            "{err}"
        );
        assert!(r.p.active(), "polling did not resume");
        assert!(!r.p.auth_failed());
    }
}

/// R6: auth-failed survives a restart of run, which resumes probing.
#[tokio::test]
async fn auth_failed_survives_a_restart() {
    let r = auth_rig(true, Duration::from_secs(60), |_| Err(auth_err(403)));
    let (stop, h) = spawn(&r.p);
    let p = Arc::clone(&r.p);
    wait_for(Duration::from_secs(2), || p.auth_failed(), "never entered").await;
    stop.send_replace(true);
    h.await.unwrap().unwrap();
    lock(&r.waits).clear();
    let (stop, h) = spawn(&r.p);
    tokio::time::sleep(ms(30)).await;
    let kinds: Vec<WaitKind> = lock(&r.waits).iter().map(|(k, _)| *k).collect();
    assert_eq!(kinds.first(), Some(&WaitKind::Probe), "{kinds:?}");
    assert!(!kinds.contains(&WaitKind::Poll));
    assert!(!r.p.active());
    stop.send_replace(true);
    h.await.unwrap().unwrap();
}

/// An SSE edge while auth-failed changes nothing.
#[tokio::test]
async fn sse_edge_while_auth_failed_is_ignored() {
    let r = auth_rig(false, Duration::from_secs(60), |_| Err(auth_err(410)));
    let (stop, h) = spawn(&r.p);
    let p = Arc::clone(&r.p);
    // Engage after the (compressed) threshold, enter on the first fetch.
    wait_for(Duration::from_secs(2), || p.auth_failed(), "never entered").await;
    r.p.set_sse_connected(false);
    r.p.set_sse_connected(true);
    tokio::time::sleep(ms(20)).await;
    assert!(r.p.auth_failed());
    assert!(!r.p.active());
    let engages = lock(&r.waits)
        .iter()
        .filter(|(k, _)| *k == WaitKind::Engage)
        .count();
    assert_eq!(engages, 1, "only the start-up engage timer");
    stop.send_replace(true);
    h.await.unwrap().unwrap();
}

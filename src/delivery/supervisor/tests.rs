//! Supervisor contract Tests 1-4 at the unit level, ported from sdk-go
//! `supervisor_test.go`: a fake worker, the real supervisor, waits
//! compressed through the wait hook while the requested values are
//! recorded (anti-vacuity).

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::FutureExt as _;
use tokio::sync::watch;

use super::*;
use crate::wait::WaitHook;

type Requested = Arc<Mutex<Vec<Duration>>>;

/// Tiny real waits, with every requested restart backoff recorded.
fn fast_cfg() -> (SupervisorConfig, Requested) {
    let req: Requested = Arc::default();
    let r = Arc::clone(&req);
    let cfg = SupervisorConfig {
        wait: WaitHook::default().mapped(Arc::new(move |k, d| {
            if k == WaitKind::SupervisorRestart {
                lock(&r).push(d);
            }
            Duration::from_millis(1)
        })),
        ..SupervisorConfig::default()
    };
    (cfg, req)
}

/// A worker that blocks until stopped.
async fn until_stopped(mut stop: watch::Receiver<bool>) -> Result<(), String> {
    crate::delivery::sse::stopped(&mut stop).await;
    Ok(())
}

fn worker(
    layer: u8,
    f: impl Fn(u32, watch::Receiver<bool>) -> BoxFuture<'static, Result<(), String>>
    + Send
    + Sync
    + 'static,
) -> (Worker, Arc<AtomicU32>) {
    let calls = Arc::new(AtomicU32::new(0));
    let c = Arc::clone(&calls);
    let f = Arc::new(f);
    let run: RunFn = Arc::new(move |stop| {
        let n = c.fetch_add(1, Ordering::SeqCst) + 1;
        f(n, stop)
    });
    (Worker { layer, run }, calls)
}

async fn wait_until(within: Duration, f: impl Fn() -> bool) -> bool {
    let until = Instant::now() + within;
    while Instant::now() < until {
        if f() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    f()
}

/// Test 1: a worker that panics is running again within 1000ms.
#[tokio::test]
async fn test1_restarts_panicked_worker_within_1000ms() {
    let (w, calls) = worker(2, |n, stop| {
        async move {
            assert!(n != 1, "boom");
            until_stopped(stop).await
        }
        .boxed()
    });
    let (cfg, _) = fast_cfg();
    let s = Supervisor::new(cfg, vec![w]);
    s.start(&tokio::runtime::Handle::current());
    assert!(
        wait_until(Duration::from_secs(1), || calls.load(Ordering::SeqCst) >= 2).await,
        "worker not restarted within 1s; calls={}",
        calls.load(Ordering::SeqCst)
    );
    assert_eq!(s.restart_total(2), 1);
    assert!(s.stop().await);
}

/// Test 2: the backoff formula, 500ms doubling to the 30s cap.
#[test]
fn test2_exponential_backoff_formula() {
    let ms = Duration::from_millis;
    let want = [
        ms(500),
        ms(1000),
        ms(2000),
        ms(4000),
        ms(8000),
        ms(16000),
        ms(30000),
        ms(30000),
        ms(30000),
    ];
    for (i, w) in want.iter().enumerate() {
        let got = backoff_for(
            DEFAULT_INITIAL_DELAY,
            DEFAULT_MAX_DELAY,
            u32::try_from(i).unwrap(),
        );
        assert_eq!(got, *w, "backoff_for({i})");
    }
    assert_eq!(
        backoff_for(DEFAULT_INITIAL_DELAY, DEFAULT_MAX_DELAY, u32::MAX),
        ms(30000)
    );
}

/// Test 2 through the running supervisor: the requested waits of 8
/// restarts follow the ladder (no jitter).
#[tokio::test]
async fn test2_requested_restart_waits_follow_the_ladder() {
    let (w, calls) = worker(2, |_, _| async { Err("always fails".to_owned()) }.boxed());
    let (cfg, req) = fast_cfg();
    let s = Supervisor::new(cfg, vec![w]);
    s.start(&tokio::runtime::Handle::current());
    assert!(wait_until(Duration::from_secs(2), || lock(&req).len() >= 8).await);
    s.stop().await;
    let ms = Duration::from_millis;
    let want = [500, 1000, 2000, 4000, 8000, 16000, 30000, 30000].map(ms);
    assert_eq!(lock(&req)[..8], want);
    assert!(calls.load(Ordering::SeqCst) >= 8);
}

/// Test 3: stop joins a long-running worker well within 5s, and the
/// worker has returned.
#[tokio::test]
async fn test3_stop_joins_within_deadline() {
    let returned = Arc::new(AtomicU32::new(0));
    let r = Arc::clone(&returned);
    let (w, calls) = worker(2, move |_, stop| {
        let r = Arc::clone(&r);
        async move {
            let res = until_stopped(stop).await;
            r.fetch_add(1, Ordering::SeqCst);
            res
        }
        .boxed()
    });
    let (cfg, _) = fast_cfg();
    let s = Supervisor::new(cfg, vec![w]);
    s.start(&tokio::runtime::Handle::current());
    assert!(
        wait_until(Duration::from_millis(500), || calls.load(Ordering::SeqCst)
            == 1)
        .await
    );
    let t0 = Instant::now();
    assert!(s.stop().await, "stop timed out");
    assert!(t0.elapsed() < Duration::from_secs(5));
    assert_eq!(returned.load(Ordering::SeqCst), 1, "worker did not return");
    // A second stop is a no-op.
    assert!(s.stop().await);
    // A clean shutdown is not a restart.
    assert_eq!(s.restart_total(2), 0);
}

/// Test 3: a worker that ignores the stop does not wedge stop past its
/// deadline.
#[tokio::test]
async fn test3_wedged_worker_does_not_wedge_stop() {
    let (w, _) = worker(2, |_, _| std::future::pending().boxed());
    let (mut cfg, _) = fast_cfg();
    let logs: crate::telemetry::transport::LogSink = Arc::default();
    cfg.log.capture = Some(Arc::clone(&logs));
    cfg.stop_timeout = Duration::from_millis(50);
    let s = Supervisor::new(cfg, vec![w]);
    s.start(&tokio::runtime::Handle::current());
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert!(!s.stop().await);
    assert!(
        lock(&logs)
            .iter()
            .any(|(l, m)| *l == log::Level::Warn && m.contains("deadline exceeded"))
    );
}

/// Test 4: three crashes count exactly three restarts, on the worker's
/// layer only.
#[tokio::test]
async fn test4_restart_total_counts_each_restart() {
    let (w, calls) = worker(2, |n, stop| {
        async move {
            assert!(n > 3, "boom");
            until_stopped(stop).await
        }
        .boxed()
    });
    let (mut cfg, _) = fast_cfg();
    let logs: crate::telemetry::transport::LogSink = Arc::default();
    cfg.log.capture = Some(Arc::clone(&logs));
    let s = Supervisor::new(cfg, vec![w]);
    assert_eq!(s.restart_total(2), 0);
    s.start(&tokio::runtime::Handle::current());
    assert!(wait_until(Duration::from_secs(2), || calls.load(Ordering::SeqCst) >= 4).await);
    assert_eq!(s.restart_total(2), 3);
    assert_eq!(s.restart_total(1), 0, "untouched layer");
    let errors: Vec<String> = lock(&logs)
        .iter()
        .filter(|(l, _)| *l == log::Level::Error)
        .map(|(_, m)| m.clone())
        .collect();
    assert_eq!(errors.len(), 3, "{errors:?}");
    assert!(
        errors[0].contains("worker panicked; restarting layer=\"2\""),
        "{errors:?}"
    );
    s.stop().await;
}

/// A non-shutdown error return is a crash and a restart.
#[tokio::test]
async fn error_return_counts_as_restart() {
    let (w, calls) = worker(2, |n, stop| {
        async move {
            if n == 1 {
                return Err("transient failure".to_owned());
            }
            until_stopped(stop).await
        }
        .boxed()
    });
    let (cfg, _) = fast_cfg();
    let s = Supervisor::new(cfg, vec![w]);
    s.start(&tokio::runtime::Handle::current());
    assert!(wait_until(Duration::from_secs(1), || calls.load(Ordering::SeqCst) >= 2).await);
    assert_eq!(s.restart_total(2), 1);
    s.stop().await;
}

/// A clean shutdown does not inflate the restart count.
#[tokio::test]
async fn clean_shutdown_does_not_count_as_restart() {
    let (w, _) = worker(2, |_, stop| until_stopped(stop).boxed());
    let (cfg, _) = fast_cfg();
    let s = Supervisor::new(cfg, vec![w]);
    s.start(&tokio::runtime::Handle::current());
    tokio::time::sleep(Duration::from_millis(20)).await;
    s.stop().await;
    assert_eq!(s.restart_total(2), 0);
}

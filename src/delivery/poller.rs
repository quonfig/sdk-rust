//! The Layer 2 fallback poller and the auth-failed regime (plan section
//! 6.3), ported rule by rule from sdk-go `fallback_poller.go`.
//!
//! While SSE is connected the poller is idle. When SSE has been down for
//! the threshold (120s) it engages: one fetch at once, then one per
//! interval, until SSE recovers. "Down" includes "never connected": the
//! engage timer is armed at [`FallbackPoller::run`] start unless SSE is
//! known to be connected, so a stream that never connects still engages
//! (qfg-9dxb.2). With no stream at all (`sse(false)`) it engages at once.
//!
//! Auth-failure rule (ITD `chaos/supervisor-test-contract.md` Test 8,
//! R1-R6): a poller cycle in which no leg answered 200/304 and the primary
//! answered 401/403/404/410 enters auth-failed. Polling stops, the client
//! stops SSE, one ERROR is logged, and from then on one probe cycle runs
//! every T, uniform in [150s, 300s] (no doubling, no latch). The first
//! probe that gets a 200 or 304 on any leg leaves: one INFO, SSE restarts
//! from its base backoff, and the poller is back on its engage rule.
//!
//! The supervisor owns the poller's lifecycle (restart on panic, stop on
//! close); the poller spawns no tasks of its own.

use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures_util::future::BoxFuture;
use tokio::sync::{Notify, watch};
use tokio::time::{Interval, MissedTickBehavior, Sleep};

use crate::error::FetchError;
use crate::sync::lock;
use crate::telemetry::transport::Logger;
use crate::wait::{WaitHook, WaitKind};

/// The SSE-down window before the poller engages (Go
/// `DefaultFallbackPollThreshold`).
pub(crate) const DEFAULT_THRESHOLD: Duration = Duration::from_secs(120);
/// The engaged fetch cadence (Go `DefaultFallbackPollInterval`).
pub(crate) const DEFAULT_INTERVAL: Duration = Duration::from_secs(60);
/// The auth-failed probe period is uniform in [`AUTH_PROBE_MIN`,
/// `AUTH_PROBE_MAX`] (rule R3). Internal: tests see it through the wait
/// hook, never an option.
pub(crate) const AUTH_PROBE_MIN: Duration = Duration::from_secs(150);
pub(crate) const AUTH_PROBE_MAX: Duration = Duration::from_secs(300);

/// One poll cycle. An auth-rejected [`FetchError`] enters auth-failed;
/// other errors are dropped and the poller keeps ticking.
pub(crate) type FetchFn = Arc<dyn Fn() -> BoxFuture<'static, Result<(), FetchError>> + Send + Sync>;
/// An engage or disengage edge. Runs on the poller task; must be cheap.
pub(crate) type EdgeFn = Arc<dyn Fn() + Send + Sync>;
/// `true` on entering auth-failed (before the ERROR), `false` on leaving
/// it (after the INFO). Runs on the poller task.
pub(crate) type AuthFailedFn = Arc<dyn Fn(bool) + Send + Sync>;

/// What the poller needs (Go `fallbackPollerConfig`).
#[derive(Clone)]
pub(crate) struct PollerConfig {
    /// The engaged fetch cadence. Must be > 0.
    pub(crate) interval: Duration,
    /// The SSE-down window before engaging; zero means the default.
    pub(crate) threshold: Duration,
    /// No SSE stream to wait for: engage as soon as `run` starts.
    pub(crate) no_stream: bool,
    pub(crate) fetch: Option<FetchFn>,
    pub(crate) on_engage: Option<EdgeFn>,
    pub(crate) on_disengage: Option<EdgeFn>,
    pub(crate) on_auth_failed: Option<AuthFailedFn>,
    pub(crate) log: Logger,
    pub(crate) wait: WaitHook,
}

impl std::fmt::Debug for PollerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PollerConfig")
            .field("interval", &self.interval)
            .field("threshold", &self.threshold)
            .field("no_stream", &self.no_stream)
            .finish_non_exhaustive()
    }
}

impl PollerConfig {
    /// A config with no callbacks, for `interval` and `threshold`.
    pub(crate) fn new(interval: Duration, threshold: Duration) -> Self {
        Self {
            interval,
            threshold,
            no_stream: false,
            fetch: None,
            on_engage: None,
            on_disengage: None,
            on_auth_failed: None,
            log: Logger::default(),
            wait: WaitHook::default(),
        }
    }
}

/// The Layer 2 worker (Go `fallbackPoller`).
#[derive(Debug)]
pub(crate) struct FallbackPoller {
    cfg: PollerConfig,
    /// The newest SSE edge not yet seen by `run` (Go's buffer-1 channel
    /// with coalesce-newest), plus its wake-up.
    pending: std::sync::Mutex<Option<bool>>,
    notify: Notify,
    active: AtomicBool,
    /// The latest edge. `run` reads it at start, so a supervisor restart
    /// while SSE is connected does not arm the engage timer.
    sse_connected: AtomicBool,
    /// Set while auth-failed. It lives here, not in `run`, so a restarted
    /// `run` resumes probing instead of polling with SSE stopped (R6).
    auth_failed: AtomicBool,
}

/// The timers of one `run` (Go's `engageTimer`, `pollTicker`,
/// `probeTimer`).
#[derive(Default)]
struct Timers {
    engage: Option<Pin<Box<Sleep>>>,
    poll: Option<Interval>,
    probe: Option<Pin<Box<Sleep>>>,
}

impl FallbackPoller {
    pub(crate) fn new(mut cfg: PollerConfig) -> Self {
        if cfg.threshold.is_zero() {
            cfg.threshold = DEFAULT_THRESHOLD;
        }
        Self {
            cfg,
            pending: std::sync::Mutex::new(None),
            notify: Notify::new(),
            active: AtomicBool::new(false),
            sse_connected: AtomicBool::new(false),
            auth_failed: AtomicBool::new(false),
        }
    }

    /// Feeds an SSE edge in. Never blocks; the newest edge wins (Go
    /// `SetSSEConnected`).
    pub(crate) fn set_sse_connected(&self, connected: bool) {
        self.sse_connected.store(connected, Ordering::Release);
        *lock(&self.pending) = Some(connected);
        self.notify.notify_one();
    }

    /// Whether the poller is engaged (Go `Active`).
    pub(crate) fn active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    /// Whether the client is auth-failed (Go `AuthFailed`).
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn auth_failed(&self) -> bool {
        self.auth_failed.load(Ordering::Acquire)
    }

    /// Drops an edge `run` has not seen yet (a test stand-in for an edge a
    /// previous `run` consumed).
    #[cfg(test)]
    pub(crate) fn take_pending(&self) -> Option<bool> {
        lock(&self.pending).take()
    }

    /// The wait before the next probe: T uniform in [150s, 300s], fixed;
    /// in polling mode `max(T, interval)` (rule R3).
    fn auth_probe_wait(&self) -> Duration {
        let span = u64::try_from((AUTH_PROBE_MAX - AUTH_PROBE_MIN).as_nanos()).unwrap_or(0);
        let d = AUTH_PROBE_MIN + Duration::from_nanos(fastrand::u64(0..=span));
        if self.cfg.no_stream && self.cfg.interval > d {
            self.cfg.interval
        } else {
            d
        }
    }

    fn sleep_for(&self, kind: WaitKind, d: Duration) -> Pin<Box<Sleep>> {
        Box::pin(tokio::time::sleep(self.cfg.wait.record(kind, d)))
    }

    fn ticker(&self) -> Option<Interval> {
        if self.cfg.interval.is_zero() {
            return None;
        }
        let d = self.cfg.wait.record(WaitKind::Poll, self.cfg.interval);
        // Go's ticker: the first tick one period out, ticks dropped (not
        // bunched) behind a slow fetch.
        let mut t = tokio::time::interval_at(
            tokio::time::Instant::now() + d,
            d.max(Duration::from_nanos(1)),
        );
        t.set_missed_tick_behavior(MissedTickBehavior::Skip);
        Some(t)
    }

    /// The worker body (Go `Run`). Returns `Ok(())` once `stop` is set.
    pub(crate) async fn run(
        self: Arc<Self>,
        mut stop: watch::Receiver<bool>,
    ) -> Result<(), String> {
        // `run` starts with no ticker, so it must start disengaged: a run
        // that panicked while engaged left `active` set, which made engage
        // a no-op for the rest of the outage (qfg-goi1.10.14).
        if self.active.swap(false, Ordering::AcqRel) {
            self.cfg.log.log(
                log::Level::Warn,
                "quonfig: Layer 2 fallback poller restarted while engaged; re-arming".into(),
            );
        }
        let mut t = Timers::default();
        // Arm engagement at start: a stream that never connects sends no
        // connected-to-disconnected edge. A run restarted while
        // auth-failed stays auth-failed.
        if self.auth_failed.load(Ordering::Acquire) {
            t.probe = Some(self.sleep_for(WaitKind::Probe, self.auth_probe_wait()));
        } else if self.cfg.no_stream {
            if !self.engage(&mut t, &mut stop).await {
                return Ok(());
            }
        } else if !self.sse_connected.load(Ordering::Acquire) {
            t.engage = Some(self.sleep_for(WaitKind::Engage, self.cfg.threshold));
        }

        loop {
            let event = tokio::select! {
                () = super::sse::stopped(&mut stop) => return Ok(()),
                () = self.notify.notified() => Event::Edge,
                () = maybe_sleep(&mut t.engage) => Event::Engage,
                () = maybe_tick(&mut t.poll) => Event::Poll,
                () = maybe_sleep(&mut t.probe) => Event::Probe,
            };
            let running = match event {
                Event::Edge => {
                    let edge = lock(&self.pending).take();
                    if let Some(connected) = edge {
                        self.edge(&mut t, connected);
                    }
                    true
                }
                Event::Engage => {
                    t.engage = None;
                    self.engage(&mut t, &mut stop).await
                }
                Event::Poll => self.fetch(&mut t, &mut stop).await.is_some(),
                Event::Probe => {
                    t.probe = None;
                    self.probe(&mut t, &mut stop).await
                }
            };
            if !running {
                return Ok(());
            }
        }
    }

    /// An SSE edge while running.
    fn edge(&self, t: &mut Timers, connected: bool) {
        if self.auth_failed.load(Ordering::Acquire) {
            // SSE is stopped while auth-failed; a late edge from the
            // stream being torn down changes nothing.
            return;
        }
        if connected {
            t.engage = None;
            self.disengage(t);
        } else if !self.active() && t.engage.is_none() {
            t.engage = Some(self.sleep_for(WaitKind::Engage, self.cfg.threshold));
        }
    }

    fn disengage(&self, t: &mut Timers) {
        if self
            .active
            .compare_exchange(true, false, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            t.poll = None;
            if let Some(f) = &self.cfg.on_disengage {
                f();
            }
        }
    }

    /// Engages, with an immediate fetch. False once stopped.
    async fn engage(&self, t: &mut Timers, stop: &mut watch::Receiver<bool>) -> bool {
        if self
            .active
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return true;
        }
        if let Some(f) = &self.cfg.on_engage {
            f();
        }
        // Fetch at once, so the first refresh after the window does not
        // wait a further interval.
        match self.fetch(t, stop).await {
            None => false,
            Some(true) => true,
            Some(false) => {
                t.poll = self.ticker();
                true
            }
        }
    }

    /// One ordinary poll cycle; enters auth-failed when the cycle
    /// qualifies (R2). `Some(entered)`, or `None` once stopped.
    async fn fetch(&self, t: &mut Timers, stop: &mut watch::Receiver<bool>) -> Option<bool> {
        let Some(fetch) = &self.cfg.fetch else {
            return Some(false);
        };
        let err = tokio::select! {
            () = super::sse::stopped(stop) => return None,
            r = fetch() => r.err(),
        };
        let Some(rejected) = err.filter(FetchError::is_auth_rejected) else {
            return Some(false);
        };
        t.poll = None;
        t.engage = None;
        self.active.store(false, Ordering::Release);
        self.auth_failed.store(true, Ordering::Release);
        if let Some(f) = &self.cfg.on_auth_failed {
            f(true);
        }
        self.cfg.log.log(
            log::Level::Error,
            format!(
                "quonfig: config fetch rejected: the SDK key is invalid or revoked (check the SDK key); streaming and polling stopped, retrying every few minutes until it is accepted status={} host={:?}",
                rejected.status().unwrap_or_default(),
                rejected.auth_host().unwrap_or_default()
            ),
        );
        t.probe = Some(self.sleep_for(WaitKind::Probe, self.auth_probe_wait()));
        Some(true)
    }

    /// One auth-failed probe; the first 200/304 on any leg leaves (R4).
    /// False once stopped.
    async fn probe(&self, t: &mut Timers, stop: &mut watch::Receiver<bool>) -> bool {
        let Some(fetch) = &self.cfg.fetch else {
            t.probe = Some(self.sleep_for(WaitKind::Probe, self.auth_probe_wait()));
            return true;
        };
        let res = tokio::select! {
            () = super::sse::stopped(stop) => return false,
            r = fetch() => r,
        };
        if let Err(e) = res {
            self.cfg.log.log(
                log::Level::Debug,
                format!(
                    "quonfig: auth-failed probe rejected; retrying later err={:?}",
                    e.to_string()
                ),
            );
            t.probe = Some(self.sleep_for(WaitKind::Probe, self.auth_probe_wait()));
            return true;
        }
        self.auth_failed.store(false, Ordering::Release);
        self.cfg.log.log(
            log::Level::Info,
            "quonfig: config fetch accepted; leaving auth-failed and resuming streaming and polling"
                .into(),
        );
        if let Some(f) = &self.cfg.on_auth_failed {
            f(false);
        }
        if self.cfg.no_stream {
            // Polling mode: back to polling at the interval; the probe just
            // fetched, so no immediate fetch.
            self.active.store(true, Ordering::Release);
            t.poll = self.ticker();
            return true;
        }
        // SSE restarts from its base backoff (the auth-failed callback);
        // the poller is back on its normal engage rule.
        if !self.sse_connected.load(Ordering::Acquire) {
            t.engage = Some(self.sleep_for(WaitKind::Engage, self.cfg.threshold));
        }
        true
    }
}

enum Event {
    Edge,
    Engage,
    Poll,
    Probe,
}

/// Resolves when the timer fires; pends forever when there is none.
async fn maybe_sleep(s: &mut Option<Pin<Box<Sleep>>>) {
    match s {
        Some(s) => s.as_mut().await,
        None => std::future::pending().await,
    }
}

async fn maybe_tick(i: &mut Option<Interval>) {
    match i {
        Some(i) => {
            i.tick().await;
        }
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests;

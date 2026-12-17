//! The supervisor of the Layer 2 workers (plan section 6.1, item 4),
//! ported from sdk-go `supervisor.go`.
//!
//! Each worker runs in its own task. A panic (`JoinError::is_panic`) or an
//! error return that is not a shutdown logs at ERROR, counts
//! `worker_restart_total{layer}` and restarts the worker after an
//! exponential backoff, 500ms doubling to a 30s cap, with no jitter. A
//! clean exit at shutdown is not a restart. Go's attempt counter never
//! resets; this copies it (plan D11). The SSE worker (Layer 1) keeps its
//! own reconnect loop, as in Go; its restarts are counted in
//! [`super::sse::SseMetrics`].

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use futures_util::future::BoxFuture;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::sync::lock;
use crate::telemetry::transport::Logger;
use crate::wait::{WaitHook, WaitKind};

/// The first restart backoff.
pub(crate) const DEFAULT_INITIAL_DELAY: Duration = Duration::from_millis(500);
/// The backoff cap.
pub(crate) const DEFAULT_MAX_DELAY: Duration = Duration::from_secs(30);
/// How long [`Supervisor::stop`] waits for its workers.
pub(crate) const DEFAULT_STOP_TIMEOUT: Duration = Duration::from_secs(5);

/// A worker body: it must return once the stop signal is set; any other
/// exit is a crash.
pub(crate) type RunFn =
    Arc<dyn Fn(watch::Receiver<bool>) -> BoxFuture<'static, Result<(), String>> + Send + Sync>;

/// One supervised unit of background work (Go `worker`).
#[derive(Clone)]
pub(crate) struct Worker {
    /// The metric label: 1 for SSE, 2 for the fallback poller.
    pub(crate) layer: u8,
    pub(crate) run: RunFn,
}

impl std::fmt::Debug for Worker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Worker")
            .field("layer", &self.layer)
            .finish_non_exhaustive()
    }
}

/// The supervisor's knobs (Go `supervisorConfig`).
#[derive(Clone, Debug)]
pub(crate) struct SupervisorConfig {
    pub(crate) initial_delay: Duration,
    pub(crate) max_delay: Duration,
    pub(crate) stop_timeout: Duration,
    pub(crate) log: Logger,
    pub(crate) wait: WaitHook,
}

impl Default for SupervisorConfig {
    fn default() -> Self {
        Self {
            initial_delay: DEFAULT_INITIAL_DELAY,
            max_delay: DEFAULT_MAX_DELAY,
            stop_timeout: DEFAULT_STOP_TIMEOUT,
            log: Logger::default(),
            wait: WaitHook::default(),
        }
    }
}

/// Owns a set of workers (Go `supervisor`).
#[derive(Debug)]
pub(crate) struct Supervisor {
    cfg: SupervisorConfig,
    workers: Vec<Worker>,
    stop: watch::Sender<bool>,
    /// `worker_restart_total`, indexed by layer.
    restarts: Arc<[AtomicU64; 3]>,
    started: AtomicBool,
    tasks: std::sync::Mutex<Vec<JoinHandle<()>>>,
}

impl Supervisor {
    pub(crate) fn new(cfg: SupervisorConfig, workers: Vec<Worker>) -> Self {
        Self {
            cfg,
            workers,
            stop: watch::channel(false).0,
            restarts: Arc::default(),
            started: AtomicBool::new(false),
            tasks: std::sync::Mutex::new(Vec::new()),
        }
    }

    /// Starts every worker on `rt`. Idempotent.
    pub(crate) fn start(&self, rt: &tokio::runtime::Handle) {
        if self.started.swap(true, Ordering::AcqRel) {
            return;
        }
        let mut tasks = lock(&self.tasks);
        for w in &self.workers {
            let ctx = WorkerCtx {
                cfg: self.cfg.clone(),
                worker: w.clone(),
                stop: self.stop.subscribe(),
                restarts: Arc::clone(&self.restarts),
                rt: rt.clone(),
            };
            tasks.push(rt.spawn(ctx.run()));
        }
    }

    /// Signals every worker to stop without waiting.
    pub(crate) fn signal_stop(&self) {
        self.stop.send_replace(true);
    }

    /// Signals the stop and waits for every worker, up to the stop
    /// timeout. False (after one WARN) when a worker did not exit in time.
    pub(crate) async fn stop(&self) -> bool {
        self.signal_stop();
        let tasks = std::mem::take(&mut *lock(&self.tasks));
        let all = futures_util::future::join_all(tasks);
        if tokio::time::timeout(self.cfg.stop_timeout, all)
            .await
            .is_ok()
        {
            return true;
        }
        self.cfg.log.log(
            log::Level::Warn,
            format!(
                "quonfig: supervisor.Stop deadline exceeded deadline={}",
                super::init::go_duration(self.cfg.stop_timeout)
            ),
        );
        false
    }

    /// Counts one restart of `layer`, as a worker restart does (chaos
    /// probe tests; Go `incRestartTotal`).
    #[cfg(all(test, feature = "test-hooks"))]
    pub(crate) fn inc_restart_total(&self, layer: u8) {
        if let Some(c) = self.restarts.get(usize::from(layer)) {
            c.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// `worker_restart_total{layer}`; 0 for an unknown layer.
    #[cfg(any(test, feature = "test-hooks"))]
    pub(crate) fn restart_total(&self, layer: u8) -> u64 {
        self.restarts
            .get(usize::from(layer))
            .map_or(0, |c| c.load(Ordering::Relaxed))
    }
}

/// The backoff before restart `attempt + 1` (0-based): 500ms, 1s, 2s, ...,
/// capped (Go `backoffFor`).
pub(crate) fn backoff_for(initial: Duration, max: Duration, attempt: u32) -> Duration {
    let mut d = initial;
    for _ in 0..attempt {
        let next = d.saturating_mul(2);
        if next >= max {
            return max;
        }
        d = next;
    }
    d.min(max)
}

/// One worker's restart loop (Go `runWorker`).
struct WorkerCtx {
    cfg: SupervisorConfig,
    worker: Worker,
    stop: watch::Receiver<bool>,
    restarts: Arc<[AtomicU64; 3]>,
    rt: tokio::runtime::Handle,
}

impl WorkerCtx {
    fn stopping(&self) -> bool {
        *self.stop.borrow()
    }

    async fn run(mut self) {
        let layer = self.worker.layer;
        let mut attempt = 0u32;
        loop {
            if self.stopping() {
                return;
            }
            let task = self.rt.spawn((self.worker.run)(self.stop.clone()));
            let res = task.await;
            if self.stopping() {
                return;
            }
            let crashed = match res {
                Err(e) if e.is_panic() => {
                    let payload = e.into_panic();
                    let msg = payload
                        .downcast_ref::<&str>()
                        .map(|s| (*s).to_owned())
                        .or_else(|| payload.downcast_ref::<String>().cloned())
                        .unwrap_or_else(|| "<non-string panic>".into());
                    self.cfg.log.log(
                        log::Level::Error,
                        format!(
                            "quonfig: worker panicked; restarting layer=\"{layer}\" panic={msg:?}"
                        ),
                    );
                    true
                }
                // The runtime is shutting down.
                Err(_) => return,
                Ok(Err(err)) => {
                    self.cfg.log.log(
                        log::Level::Error,
                        format!("quonfig: worker exited with error; restarting layer=\"{layer}\" err={err:?}"),
                    );
                    true
                }
                Ok(Ok(())) => false,
            };
            if crashed {
                if let Some(c) = self.restarts.get(usize::from(layer)) {
                    c.fetch_add(1, Ordering::Relaxed);
                }
            }
            // Even a clean early exit waits one backoff, so a runaway worker
            // cannot hot-loop.
            let delay = backoff_for(self.cfg.initial_delay, self.cfg.max_delay, attempt);
            attempt = attempt.saturating_add(1);
            let delay = self.cfg.wait.record(WaitKind::SupervisorRestart, delay);
            tokio::select! {
                () = super::sse::stopped(&mut self.stop) => return,
                () = tokio::time::sleep(delay) => {}
            }
        }
    }
}

#[cfg(test)]
mod tests;

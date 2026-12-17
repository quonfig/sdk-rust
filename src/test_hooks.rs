//! Test seams behind the hidden `test-hooks` feature (plan section 5.1).
//!
//! Nothing here is covered by the semver promise. It is the analogue of
//! sdk-go's unexported `with*` options and exists for the conformance runner,
//! the golden corpus and the supervisor and transport contract tests.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::runtime::Handle;

pub use crate::wait::WaitKind;

/// How long clock control waits for the SDK thread to answer, so a stalled
/// runtime fails the test instead of hanging it.
const REPLY_TIMEOUT: Duration = Duration::from_secs(30);

/// A bootstrap environment map for one client, used instead of the process
/// environment for `QUONFIG_ENVIRONMENT`, `QUONFIG_DOMAIN`,
/// `QUONFIG_BACKEND_SDK_KEY`, `QUONFIG_DEV_CONTEXT` and `HOME`. A variable
/// missing from the map is unset.
#[derive(Clone, Debug, Default)]
pub struct BootstrapEnv(pub(crate) crate::env::BootstrapEnv);

impl BootstrapEnv {
    /// A bootstrap environment that holds exactly `vars`.
    pub fn from_map(vars: HashMap<String, String>) -> Self {
        Self(crate::env::BootstrapEnv::Map(Arc::new(vars)))
    }
}

/// Records every wait the SDK requests, in order. Clones share one log.
#[derive(Clone, Debug, Default)]
pub struct WaitRecorder {
    waits: Arc<Mutex<Vec<(WaitKind, Duration)>>>,
}

impl WaitRecorder {
    /// A recorder with an empty log.
    pub fn new() -> Self {
        Self::default()
    }

    /// Every wait recorded so far, oldest first.
    pub fn waits(&self) -> Vec<(WaitKind, Duration)> {
        crate::sync::lock(&self.waits).clone()
    }

    /// The recorded waits of one kind, oldest first.
    pub fn waits_of(&self, kind: WaitKind) -> Vec<Duration> {
        crate::sync::lock(&self.waits)
            .iter()
            .filter(|(k, _)| *k == kind)
            .map(|(_, d)| *d)
            .collect()
    }

    pub(crate) fn push(&self, kind: WaitKind, d: Duration) {
        crate::sync::lock(&self.waits).push((kind, d));
    }
}

/// Test-only view of a client's SDK runtime: clock control and, in later
/// milestones, worker and callback counters.
#[derive(Debug, Clone)]
pub struct Diagnostics {
    handle: Handle,
    clock_origin: Option<tokio::time::Instant>,
    telemetry: Option<TelemetryDiag>,
}

#[derive(Debug, Clone)]
struct TelemetryDiag {
    commands: tokio::sync::mpsc::UnboundedSender<crate::telemetry::worker::Command>,
    recorder: Arc<crate::telemetry::Recorder>,
}

/// The telemetry transport's state (contract `retained_count`,
/// `retained_bytes`, `telemetry_enabled`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TelemetryState {
    /// Batches kept for resend.
    pub retained_count: usize,
    /// Their bytes.
    pub retained_bytes: usize,
    /// False once the server rejected the key.
    pub enabled: bool,
    /// A drain (tick or flush) is running.
    pub tick_running: bool,
    /// A POST is out.
    pub post_in_flight: bool,
    /// POSTs started so far, the final one at close excluded.
    pub posts_started: u64,
}

/// Telemetry test seams for [`crate::ClientBuilder::telemetry_test_hooks`].
#[derive(Default)]
pub struct TelemetryHooks(pub(crate) crate::client::TelemetryTestHooks);

impl std::fmt::Debug for TelemetryHooks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TelemetryHooks").finish_non_exhaustive()
    }
}

impl TelemetryHooks {
    /// Builds the SDK runtime with a paused clock.
    pub fn paused_clock(mut self) -> Self {
        self.0.paused_clock = true;
        self
    }

    /// Overrides the 15s POST deadline.
    pub fn timeout(mut self, d: Duration) -> Self {
        self.0.timeout = Some(d);
        self
    }

    /// Captures telemetry log lines into `sink` instead of the `log` facade.
    pub fn capture_logs(mut self, sink: Arc<Mutex<Vec<(log::Level, String)>>>) -> Self {
        self.0.log = Some(sink);
        self
    }

    /// Sends every context through the queue (Go `DisableContextDedupe`).
    pub fn disable_context_dedupe(mut self) -> Self {
        self.0.disable_context_dedupe = true;
        self
    }

    /// Replaces the clock of the example-context hourly limit.
    pub fn example_clock(mut self, now: Arc<dyn Fn() -> std::time::Instant + Send + Sync>) -> Self {
        self.0.example_now = Some(now);
        self
    }
}

/// Delivery test seams for [`crate::ClientBuilder::delivery_test_hooks`].
#[derive(Default)]
pub struct DeliveryHooks(pub(crate) crate::client::DeliveryTestHooks);

impl std::fmt::Debug for DeliveryHooks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeliveryHooks").finish_non_exhaustive()
    }
}

impl DeliveryHooks {
    /// Captures delivery, init and `on_config_update` log lines into `sink` instead of the
    /// `log` facade.
    pub fn capture_logs(mut self, sink: Arc<Mutex<Vec<(log::Level, String)>>>) -> Self {
        self.0.log = Some(sink);
        self
    }

    /// Connects the SSE stream to `url` (plus the SSE path) instead of
    /// `stream.` plus the primary host (Go `withTestStreamURLOverride`).
    pub fn stream_url(mut self, url: impl Into<String>) -> Self {
        self.0.stream_url = Some(url.into());
        self
    }

    /// Records every wait the delivery workers request (Go
    /// `withTestWaitHook`).
    pub fn wait_recorder(mut self, recorder: WaitRecorder) -> Self {
        self.0.wait = crate::wait::WaitHook::with_recorder(recorder);
        self
    }

    /// Replaces the 120s SSE-down window before the fallback poller
    /// engages (Go `withTestFallbackPollThreshold`).
    pub fn fallback_threshold(mut self, d: Duration) -> Self {
        self.0.fallback_threshold = Some(d);
        self
    }

    /// Maps every requested wait to the one actually slept, after the
    /// recorder (if any) saw the request (Go `withTestWaitHook`).
    pub fn wait_map(
        mut self,
        map: Arc<dyn Fn(WaitKind, Duration) -> Duration + Send + Sync>,
    ) -> Self {
        self.0.wait = self.0.wait.mapped(map);
        self
    }

    /// Go's `shrinkInitCadence`: backoff 20ms doubling to 50ms, progress
    /// lines every 100ms.
    pub fn fast_init_cadence(mut self) -> Self {
        let ms = Duration::from_millis;
        self.0.cadence = Some(crate::delivery::init::Cadence {
            backoff_base: ms(20),
            backoff_max: ms(50),
            progress: ms(100),
            wait_progress: ms(100),
            background: ms(100),
            ..crate::delivery::init::Cadence::default()
        });
        self
    }
}

impl Diagnostics {
    #[allow(dead_code)] // called by Client::diagnostics from milestone 2
    pub(crate) fn new(rt: &crate::runtime::SdkRuntime) -> Self {
        Self {
            handle: rt.handle().clone(),
            clock_origin: rt.clock_origin(),
            telemetry: None,
        }
    }

    pub(crate) fn with_telemetry(
        mut self,
        commands: tokio::sync::mpsc::UnboundedSender<crate::telemetry::worker::Command>,
        recorder: Arc<crate::telemetry::Recorder>,
    ) -> Self {
        self.telemetry = Some(TelemetryDiag { commands, recorder });
        self
    }

    fn tel(&self) -> &TelemetryDiag {
        self.telemetry.as_ref().expect("telemetry is off")
    }

    /// Telemetry records queued and not yet aggregated.
    pub fn telemetry_pending(&self) -> i64 {
        self.tel()
            .recorder
            .pending
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Waits (real time, up to 5s) until every recorded evaluation and
    /// context has reached the aggregators.
    ///
    /// # Panics
    ///
    /// When they do not.
    pub fn wait_telemetry_recorded(&self) {
        let deadline = std::time::Instant::now() + REPLY_TIMEOUT;
        while self.telemetry_pending() > 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "recorded telemetry never reached the aggregators"
            );
            std::thread::sleep(Duration::from_micros(20));
        }
    }

    /// The transport's state.
    ///
    /// # Panics
    ///
    /// If the telemetry task has stopped.
    pub fn telemetry_state(&self) -> TelemetryState {
        let (tx, rx) = std::sync::mpsc::channel();
        self.tel()
            .commands
            .send(crate::telemetry::worker::Command::State(tx))
            .expect("the telemetry task stopped");
        let s = rx
            .recv_timeout(REPLY_TIMEOUT)
            .expect("the telemetry task stalled");
        TelemetryState {
            retained_count: s.retained_count,
            retained_bytes: s.retained_bytes,
            enabled: s.enabled,
            tick_running: s.tick_running,
            post_in_flight: s.post_in_flight,
            posts_started: s.posts_started,
        }
    }

    /// Runs one telemetry tick now, as the timer would.
    pub fn telemetry_tick(&self) {
        let _ = self
            .tel()
            .commands
            .send(crate::telemetry::worker::Command::Tick);
        // The task handles commands in order: once this answers, the tick
        // has run up to its first POST.
        let _ = self.telemetry_state();
    }

    /// Waits (real time, up to 5s) until no drain is running.
    ///
    /// # Panics
    ///
    /// When one still is.
    pub fn wait_telemetry_idle(&self) {
        let deadline = std::time::Instant::now() + REPLY_TIMEOUT;
        while self.telemetry_state().tick_running {
            assert!(std::time::Instant::now() < deadline, "tick never finished");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Moves the SDK runtime's paused clock forward by `d`, on the SDK
    /// thread, and returns once timers due by then have been given a chance
    /// to run.
    ///
    /// # Panics
    ///
    /// If the runtime was not built with a paused clock, if it has stopped,
    /// or if called from an SDK-owned thread.
    pub fn advance(&self, d: Duration) {
        self.check_callable();
        let (tx, rx) = std::sync::mpsc::channel();
        self.handle.spawn(async move {
            tokio::time::advance(d).await;
            // Let the timer driver fire what is now due and let the woken
            // tasks run before we report back.
            for _ in 0..16 {
                tokio::task::yield_now().await;
            }
            let _ = tx.send(());
        });
        rx.recv_timeout(REPLY_TIMEOUT)
            .expect("the SDK runtime stopped or stalled while advancing its clock");
    }

    /// [`advance`](Self::advance) that tolerates the runtime stopping while
    /// it runs; false when it did.
    pub fn try_advance(&self, d: Duration) -> bool {
        self.check_callable();
        let (tx, rx) = std::sync::mpsc::channel();
        self.handle.spawn(async move {
            tokio::time::advance(d).await;
            for _ in 0..16 {
                tokio::task::yield_now().await;
            }
            let _ = tx.send(());
        });
        rx.recv_timeout(REPLY_TIMEOUT).is_ok()
    }

    /// How far the paused clock has moved since the runtime started.
    ///
    /// # Panics
    ///
    /// If the runtime was not built with a paused clock or has stopped.
    pub fn elapsed(&self) -> Duration {
        let origin = self.check_callable();
        let (tx, rx) = std::sync::mpsc::channel();
        self.handle.spawn(async move {
            let _ = tx.send(tokio::time::Instant::now() - origin);
        });
        rx.recv_timeout(REPLY_TIMEOUT)
            .expect("the SDK runtime stopped or stalled")
    }

    fn check_callable(&self) -> tokio::time::Instant {
        assert!(
            !crate::runtime::on_sdk_thread(),
            "Diagnostics clock control cannot be used from an SDK thread"
        );
        self.clock_origin
            .expect("clock control needs an SDK runtime built with a paused clock")
    }
}

pub use crate::test_stub::{
    HttpStub, StreamFn, StubReply, StubRequest, StubStep, StubStream, TelemetryStub,
};

/// How many SDK-owned threads (`quonfig-sdk`, `quonfig-callbacks`) are
/// running in this process.
pub fn live_sdk_threads() -> usize {
    crate::runtime::live_sdk_threads()
}

/// How many `on_config_update` deliveries the client has run (the chaos
/// `readyEventCount` probe), and how many of them panicked
/// (`callback_errors_total{callback="on_config_update"}`). Zero for a
/// client with no callback.
pub fn config_update_counts(client: &crate::Client) -> (u64, u64) {
    use std::sync::atomic::Ordering;
    client.shared().callbacks.as_ref().map_or((0, 0), |cb| {
        (
            cb.stats.deliveries.load(Ordering::Relaxed),
            cb.stats.errors.load(Ordering::Relaxed),
        )
    })
}

/// The SSE worker's Layer 1 counters (Go `workerMetrics`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SseCounts {
    /// Connection attempts.
    pub connect_attempts: u64,
    /// `worker_restart_total{layer="1",reason="stream_ended"}`.
    pub restarts_stream_ended: u64,
    /// `worker_restart_total{layer="1",reason="connect_failed"}`.
    pub restarts_connect_failed: u64,
}

/// The client's SSE counters.
pub fn sse_counts(client: &crate::Client) -> SseCounts {
    use std::sync::atomic::Ordering;
    let m = &client.shared().sse_metrics;
    SseCounts {
        connect_attempts: m.connect_attempts.load(Ordering::Relaxed),
        restarts_stream_ended: m.restarts_stream_ended.load(Ordering::Relaxed),
        restarts_connect_failed: m.restarts_connect_failed.load(Ordering::Relaxed),
    }
}

/// `worker_restart_total{layer}`: layer 1 counts SSE reconnects after an
/// abnormal end (both reasons), layer 2 the supervisor's restarts of the
/// fallback poller.
pub fn worker_restart_total(client: &crate::Client, layer: u8) -> u64 {
    match layer {
        1 => {
            let c = sse_counts(client);
            c.restarts_stream_ended + c.restarts_connect_failed
        }
        l => client.shared().supervisor_restarts(l),
    }
}

/// Parses a Quonfig ISO 8601 duration (ITD `tests/duration/grammar.yaml`).
pub fn parse_duration(s: &str) -> Option<Duration> {
    crate::duration::parse_iso8601_duration(s).ok()
}

/// Whether `pattern` compiles for `PROP_MATCHES` / `PROP_DOES_NOT_MATCH`.
pub fn regex_compiles(pattern: &str) -> bool {
    crate::eval::regex_go::compile(pattern).is_ok()
}

/// Whether `pattern` (compiled as `PROP_MATCHES` compiles it) matches
/// `text`; `None` when it does not compile.
pub fn regex_is_match(pattern: &str, text: &str) -> Option<bool> {
    crate::eval::regex_go::compile(pattern)
        .ok()
        .map(|r| r.is_match(text))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::{RuntimeOptions, SdkRuntime};
    use crate::wait::WaitHook;
    use std::sync::mpsc;

    fn paused_runtime() -> SdkRuntime {
        SdkRuntime::start(RuntimeOptions { paused_clock: true }).unwrap()
    }

    /// The milestone 1 done-check: a paused SDK runtime advances only
    /// through `Diagnostics::advance`. tokio's own `pause()` in a test would
    /// only reach the test's runtime, and a paused runtime would normally
    /// auto-advance whenever it is idle.
    #[test]
    fn paused_sdk_runtime_advances_only_through_diagnostics() {
        let rt = paused_runtime();
        let diag = Diagnostics::new(&rt);
        let (tx, rx) = mpsc::channel();
        rt.handle().spawn(async move {
            tokio::time::sleep(Duration::from_secs(30)).await;
            tx.send(()).unwrap();
        });

        // Idle and paused: real time passes, the SDK clock does not, and the
        // runtime must not auto-advance to the pending timer.
        assert_eq!(
            rx.recv_timeout(Duration::from_millis(300)),
            Err(mpsc::RecvTimeoutError::Timeout),
            "the paused SDK clock moved without advance()"
        );
        assert_eq!(diag.elapsed(), Duration::ZERO);

        diag.advance(Duration::from_secs(29));
        assert_eq!(diag.elapsed(), Duration::from_secs(29));
        assert_eq!(
            rx.recv_timeout(Duration::from_millis(200)),
            Err(mpsc::RecvTimeoutError::Timeout),
            "the timer fired before its deadline"
        );

        diag.advance(Duration::from_secs(1));
        assert_eq!(diag.elapsed(), Duration::from_secs(30));
        rx.recv_timeout(Duration::from_secs(5))
            .expect("the timer did not fire once the clock reached its deadline");
    }

    #[test]
    fn wait_hook_records_requested_waits_on_the_paused_clock() {
        let rt = paused_runtime();
        let diag = Diagnostics::new(&rt);
        let recorder = WaitRecorder::new();
        let hook = WaitHook::with_recorder(recorder.clone());
        let (tx, rx) = mpsc::channel();
        rt.handle().spawn(async move {
            hook.sleep(WaitKind::SseBackoff, Duration::from_millis(500))
                .await;
            hook.sleep(WaitKind::Poll, Duration::from_secs(60)).await;
            tx.send(()).unwrap();
        });

        // Wait (in real time) until the first request is on record.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while recorder.waits().is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            recorder.waits(),
            vec![(WaitKind::SseBackoff, Duration::from_millis(500))]
        );

        diag.advance(Duration::from_millis(500));
        diag.advance(Duration::from_secs(60));
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(
            recorder.waits_of(WaitKind::Poll),
            vec![Duration::from_secs(60)]
        );
        assert_eq!(recorder.waits().len(), 2);
    }

    #[test]
    #[should_panic(expected = "paused clock")]
    fn advance_needs_a_paused_runtime() {
        let rt = SdkRuntime::start(RuntimeOptions::default()).unwrap();
        Diagnostics::new(&rt).advance(Duration::from_secs(1));
    }

    #[test]
    fn bootstrap_env_map_is_the_seam_value() {
        let env = BootstrapEnv::from_map(HashMap::from([(
            "QUONFIG_DOMAIN".to_owned(),
            "quonfig-staging.com".to_owned(),
        )]));
        assert_eq!(
            env.0.get("QUONFIG_DOMAIN").as_deref(),
            Some("quonfig-staging.com")
        );
        assert_eq!(env.0.get("QUONFIG_BACKEND_SDK_KEY"), None);
    }
}

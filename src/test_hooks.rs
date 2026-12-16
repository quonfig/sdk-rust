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
}

impl Diagnostics {
    #[allow(dead_code)] // called by Client::diagnostics from milestone 2
    pub(crate) fn new(rt: &crate::runtime::SdkRuntime) -> Self {
        Self {
            handle: rt.handle().clone(),
            clock_origin: rt.clock_origin(),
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

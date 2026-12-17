//! Every timed wait the SDK requests goes through [`WaitHook::sleep`], so the
//! supervisor and transport contract tests can assert the requested values
//! (anti-vacuity, ITD `chaos/supervisor-test-contract.md`). In a normal build
//! the hook is a no-op.

use std::time::Duration;

/// What a wait is for. Mirrors the kinds the contract tests distinguish.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum WaitKind {
    /// SSE reconnect backoff.
    SseBackoff,
    /// Delay before the fallback poller engages.
    Engage,
    /// Fallback poller interval.
    Poll,
    /// Auth-failed recovery probe interval.
    Probe,
    /// Supervisor restart backoff.
    SupervisorRestart,
}

/// Maps a requested wait to the one actually slept (Go `testWaitHook`).
#[cfg(any(test, feature = "test-hooks"))]
pub(crate) type WaitMap = std::sync::Arc<dyn Fn(WaitKind, Duration) -> Duration + Send + Sync>;

/// Records requested waits when the `test-hooks` feature installs a
/// recorder, and lets tests shorten them; otherwise does nothing.
#[derive(Clone, Default)]
pub(crate) struct WaitHook {
    #[cfg(feature = "test-hooks")]
    recorder: Option<crate::test_hooks::WaitRecorder>,
    #[cfg(any(test, feature = "test-hooks"))]
    map: Option<WaitMap>,
}

impl std::fmt::Debug for WaitHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WaitHook").finish_non_exhaustive()
    }
}

impl WaitHook {
    #[cfg(feature = "test-hooks")]
    pub(crate) fn with_recorder(recorder: crate::test_hooks::WaitRecorder) -> Self {
        Self {
            recorder: Some(recorder),
            map: None,
        }
    }

    /// A hook that sleeps `map(kind, requested)` instead of the requested
    /// wait, after recording the request.
    #[cfg(any(test, feature = "test-hooks"))]
    #[must_use]
    pub(crate) fn mapped(mut self, map: WaitMap) -> Self {
        self.map = Some(map);
        self
    }

    /// Notes that the SDK is about to wait `d` for `kind`, and returns how
    /// long to actually wait.
    pub(crate) fn record(&self, kind: WaitKind, d: Duration) -> Duration {
        #[cfg(feature = "test-hooks")]
        if let Some(r) = &self.recorder {
            r.push(kind, d);
        }
        #[cfg(any(test, feature = "test-hooks"))]
        if let Some(m) = &self.map {
            return m(kind, d);
        }
        let _ = kind;
        d
    }

    /// Records the wait, then sleeps on the SDK runtime's clock.
    pub(crate) async fn sleep(&self, kind: WaitKind, d: Duration) {
        let d = self.record(kind, d);
        tokio::time::sleep(d).await;
    }
}

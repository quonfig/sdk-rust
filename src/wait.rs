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

/// Records requested waits when the `test-hooks` feature installs a
/// recorder; otherwise does nothing.
#[derive(Clone, Debug, Default)]
pub(crate) struct WaitHook {
    #[cfg(feature = "test-hooks")]
    recorder: Option<crate::test_hooks::WaitRecorder>,
}

impl WaitHook {
    #[cfg(feature = "test-hooks")]
    pub(crate) fn with_recorder(recorder: crate::test_hooks::WaitRecorder) -> Self {
        Self {
            recorder: Some(recorder),
        }
    }

    /// Notes that the SDK is about to wait `d` for `kind`.
    pub(crate) fn record(&self, kind: WaitKind, d: Duration) {
        #[cfg(feature = "test-hooks")]
        if let Some(r) = &self.recorder {
            r.push(kind, d);
        }
        #[cfg(not(feature = "test-hooks"))]
        let _ = (kind, d);
    }

    /// Records the wait, then sleeps on the SDK runtime's clock.
    pub(crate) async fn sleep(&self, kind: WaitKind, d: Duration) {
        self.record(kind, d);
        tokio::time::sleep(d).await;
    }
}

//! The readiness latch (plan section 2): one signal that both the blocking
//! and the async waits use. The blocking side waits on a condvar; the async
//! side runs on the SDK runtime and waits on a `Notify`, so a caller's
//! future never touches tokio.

use std::sync::{Condvar, Mutex};
use std::time::Duration;

use tokio::sync::Notify;

use crate::error::InitError;
use crate::sync::lock;

#[derive(Debug, Default)]
struct State {
    /// A config is installed (Go `initialized`).
    ready: bool,
    /// The client was closed.
    closed: bool,
    /// The init policy decided without a config: `Some(Ok)` for continue,
    /// `Some(Err)` for fail. Taken by `build()`.
    decision: Option<Result<(), InitError>>,
    decided: bool,
}

/// What a waiter saw.
#[derive(Debug)]
pub(crate) enum Wake {
    Ready,
    Closed,
    Decided(Result<(), InitError>),
    TimedOut,
}

#[derive(Debug, Default)]
pub(crate) struct ReadyLatch {
    state: Mutex<State>,
    cv: Condvar,
    notify: Notify,
}

impl ReadyLatch {
    fn update(&self, f: impl FnOnce(&mut State)) {
        f(&mut lock(&self.state));
        self.cv.notify_all();
        self.notify.notify_waiters();
    }

    pub(crate) fn set_ready(&self) {
        self.update(|s| s.ready = true);
    }

    pub(crate) fn close(&self) {
        self.update(|s| s.closed = true);
    }

    /// Records the init decision; only the first one counts.
    pub(crate) fn decide(&self, d: Result<(), InitError>) {
        self.update(|s| {
            if !s.decided {
                s.decided = true;
                s.decision = Some(d);
            }
        });
    }

    pub(crate) fn is_ready(&self) -> bool {
        lock(&self.state).ready
    }

    pub(crate) fn is_closed(&self) -> bool {
        lock(&self.state).closed
    }

    /// What `build()` waits for: a config, or the init decision.
    fn build_wake(s: &mut State) -> Option<Wake> {
        if s.ready {
            return Some(Wake::Ready);
        }
        if let Some(d) = s.decision.take() {
            return Some(Wake::Decided(d));
        }
        s.closed.then_some(Wake::Closed)
    }

    /// What `wait_for_ready` waits for: a config, or close.
    fn ready_wake(s: &mut State) -> Option<Wake> {
        if s.ready {
            Some(Wake::Ready)
        } else {
            s.closed.then_some(Wake::Closed)
        }
    }

    /// Blocks until the init decision or a config. Not on an SDK thread.
    pub(crate) fn wait_build(&self) -> Wake {
        self.wait_blocking(Self::build_wake, None)
    }

    /// Blocks until a config or close, at most `timeout`.
    pub(crate) fn wait_ready(&self, timeout: Option<Duration>) -> Wake {
        self.wait_blocking(Self::ready_wake, timeout)
    }

    fn wait_blocking(&self, f: fn(&mut State) -> Option<Wake>, timeout: Option<Duration>) -> Wake {
        let until = timeout.map(|t| std::time::Instant::now() + t);
        let mut s = lock(&self.state);
        loop {
            if let Some(w) = f(&mut s) {
                return w;
            }
            s = match until {
                None => self
                    .cv
                    .wait(s)
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
                Some(until) => {
                    let now = std::time::Instant::now();
                    if now >= until {
                        return Wake::TimedOut;
                    }
                    self.cv
                        .wait_timeout(s, until - now)
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .0
                }
            };
        }
    }

    /// The async form of [`Self::wait_build`], on the SDK runtime.
    pub(crate) async fn wait_build_async(&self) -> Wake {
        self.wait_async(Self::build_wake).await
    }

    /// The async form of [`Self::wait_ready`] with no timeout, on the SDK
    /// runtime (callers bound it with the runtime's clock).
    pub(crate) async fn wait_ready_async(&self) -> Wake {
        self.wait_async(Self::ready_wake).await
    }

    async fn wait_async(&self, f: fn(&mut State) -> Option<Wake>) -> Wake {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            // Register before checking, so an update in between wakes us.
            notified.as_mut().enable();
            if let Some(w) = f(&mut lock(&self.state)) {
                return w;
            }
            notified.await;
        }
    }
}

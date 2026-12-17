//! The SDK-owned runtime thread (plan section 2).
//!
//! Each client runs its I/O and timers on a `current_thread` tokio runtime on
//! a thread it owns, named `quonfig-sdk`, so the caller's runtime (or the
//! lack of one) never affects the config stream. Getters never touch it.

use std::cell::Cell;
use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use tokio::runtime::Handle;
use tokio::sync::oneshot;

/// Name of the SDK runtime thread.
pub(crate) const RUNTIME_THREAD_NAME: &str = "quonfig-sdk";

/// How long stopping the runtime waits for blocking-pool work, such as a
/// resolver stuck in getaddrinfo during an SSE reconnect (plan sections 6.1
/// and 6.2: the SSE stop wait is 5s, as in Go `sseClient.Stop`).
pub(crate) const RUNTIME_SHUTDOWN_BOUND: Duration = Duration::from_secs(5);

thread_local! {
    static ON_SDK_THREAD: Cell<bool> = const { Cell::new(false) };
}

/// Marks the current thread as SDK-owned (the runtime thread, its blocking
/// pool and the callback thread). Blocking client APIs check this to avoid
/// deadlocking on their own threads (plan section 2, re-entrancy guard).
pub(crate) fn mark_sdk_thread() {
    ON_SDK_THREAD.with(|f| f.set(true));
}

/// SDK-owned threads that are running, for the lifecycle tests.
static LIVE_SDK_THREADS: AtomicUsize = AtomicUsize::new(0);

/// How many SDK-owned threads are running in this process.
pub(crate) fn live_sdk_threads() -> usize {
    LIVE_SDK_THREADS.load(Ordering::SeqCst)
}

/// Counts one SDK thread as running from creation until it is dropped.
/// Create it before spawning and move it into the thread, so the count
/// never misses a thread that has not started yet.
#[derive(Debug)]
pub(crate) struct LiveThread(());

impl LiveThread {
    pub(crate) fn new() -> Self {
        LIVE_SDK_THREADS.fetch_add(1, Ordering::SeqCst);
        Self(())
    }
}

impl Drop for LiveThread {
    fn drop(&mut self) {
        LIVE_SDK_THREADS.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Whether the current thread is SDK-owned.
pub(crate) fn on_sdk_thread() -> bool {
    ON_SDK_THREAD.with(Cell::get)
}

/// How to build the runtime.
#[derive(Clone, Debug, Default)]
pub(crate) struct RuntimeOptions {
    /// Start with a paused clock that moves only through
    /// [`crate::test_hooks::Diagnostics::advance`] (plan section 5.1, clock
    /// control).
    #[cfg(feature = "test-hooks")]
    pub(crate) paused_clock: bool,
}

/// A running SDK runtime thread. Dropping it shuts the thread down.
#[derive(Debug)]
pub(crate) struct SdkRuntime {
    handle: Handle,
    #[cfg(feature = "test-hooks")]
    clock_origin: Option<tokio::time::Instant>,
    shutdown: Option<oneshot::Sender<()>>,
    thread: Option<thread::JoinHandle<()>>,
}

impl SdkRuntime {
    /// Spawns the runtime thread and waits until its runtime is built.
    pub(crate) fn start(opts: RuntimeOptions) -> io::Result<Self> {
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let live = LiveThread::new();
        let thread = thread::Builder::new()
            .name(RUNTIME_THREAD_NAME.to_owned())
            .spawn(move || {
                let _live = live;
                mark_sdk_thread();
                let mut builder = tokio::runtime::Builder::new_current_thread();
                builder
                    .enable_all()
                    .thread_name(RUNTIME_THREAD_NAME)
                    .on_thread_start(mark_sdk_thread);
                #[cfg(feature = "test-hooks")]
                builder.start_paused(opts.paused_clock);
                #[cfg(not(feature = "test-hooks"))]
                let _ = &opts;
                let rt = match builder.build() {
                    Ok(rt) => rt,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };

                // A paused tokio clock auto-advances to the next timer
                // whenever the runtime is idle. A running blocking task
                // inhibits that, so park one for the runtime's lifetime: the
                // paused clock then moves only through Diagnostics::advance.
                #[cfg(feature = "test-hooks")]
                let (anchor_tx, clock_origin) = if opts.paused_clock {
                    let (tx, rx) = std::sync::mpsc::channel::<()>();
                    rt.spawn_blocking(move || {
                        let _ = rx.recv();
                    });
                    let origin = rt.block_on(async { tokio::time::Instant::now() });
                    (Some(tx), Some(origin))
                } else {
                    (None, None)
                };
                #[cfg(not(feature = "test-hooks"))]
                let clock_origin: Option<()> = None;

                let _ = ready_tx.send(Ok((rt.handle().clone(), clock_origin)));
                rt.block_on(async {
                    // Either a send or a dropped sender means stop.
                    let _ = shutdown_rx.await;
                });
                #[cfg(feature = "test-hooks")]
                drop(anchor_tx);
                // Shutting the runtime down cancels every task still on it.
                // A plain drop would also wait without limit for running
                // blocking-pool work (a getaddrinfo stuck in a DNS outage);
                // bound that wait and leave such a thread to finish alone.
                rt.shutdown_timeout(RUNTIME_SHUTDOWN_BOUND);
            })?;

        let (handle, clock_origin) = match ready_rx.recv() {
            Ok(Ok(v)) => v,
            Ok(Err(e)) => {
                let _ = thread.join();
                return Err(e);
            }
            Err(_) => {
                let _ = thread.join();
                return Err(io::Error::other(
                    "the SDK runtime thread exited during startup",
                ));
            }
        };
        #[cfg(not(feature = "test-hooks"))]
        let _ = clock_origin;
        Ok(Self {
            handle,
            #[cfg(feature = "test-hooks")]
            clock_origin,
            shutdown: Some(shutdown_tx),
            thread: Some(thread),
        })
    }

    /// Whether the runtime thread is still running (the chaos
    /// `processStillAlive()` probe).
    #[cfg(all(test, feature = "test-hooks"))]
    pub(crate) fn thread_alive(&self) -> bool {
        self.thread.as_ref().is_some_and(|t| !t.is_finished())
    }

    /// Handle for spawning work onto the SDK runtime.
    pub(crate) fn handle(&self) -> &Handle {
        &self.handle
    }

    /// The paused clock's start, when the clock is paused.
    #[cfg(feature = "test-hooks")]
    pub(crate) fn clock_origin(&self) -> Option<tokio::time::Instant> {
        self.clock_origin
    }

    /// Signals the runtime to stop without waiting for its thread.
    pub(crate) fn detach(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        self.thread.take();
    }

    /// Stops the runtime. Idempotent. Joins the thread unless called from an
    /// SDK-owned thread, which would deadlock.
    pub(crate) fn shutdown(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        if let Some(thread) = self.thread.take() {
            if on_sdk_thread() {
                // Joining from the runtime thread or its blocking pool would
                // wait on ourselves. The thread exits on its own.
                return;
            }
            let _ = thread.join();
        }
    }
}

impl Drop for SdkRuntime {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn runtime_runs_on_a_named_sdk_thread() {
        let rt = SdkRuntime::start(RuntimeOptions::default()).unwrap();
        let (tx, rx) = mpsc::channel();
        rt.handle().spawn(async move {
            let name = thread::current().name().map(str::to_owned);
            tx.send((name, on_sdk_thread())).unwrap();
        });
        let (name, marked) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(name.as_deref(), Some(RUNTIME_THREAD_NAME));
        assert!(marked, "runtime thread must be marked as SDK-owned");
        assert!(!on_sdk_thread(), "the test thread is not SDK-owned");
    }

    #[test]
    fn blocking_pool_threads_are_sdk_threads() {
        let rt = SdkRuntime::start(RuntimeOptions::default()).unwrap();
        let (tx, rx) = mpsc::channel();
        rt.handle()
            .spawn_blocking(move || tx.send(on_sdk_thread()).unwrap());
        assert!(rx.recv_timeout(Duration::from_secs(5)).unwrap());
    }

    #[test]
    fn shutdown_stops_the_thread_and_is_idempotent() {
        let mut rt = SdkRuntime::start(RuntimeOptions::default()).unwrap();
        let (tx, rx) = mpsc::channel::<()>();
        // A task that never finishes on its own must not keep the thread up.
        rt.handle().spawn(async move {
            let _tx = tx;
            std::future::pending::<()>().await;
        });
        rt.shutdown();
        rt.shutdown();
        // The task was dropped with the runtime, so its sender is gone.
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(5)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
    }

    /// Plan sections 6.1/6.2: close bounds the SSE stop at 5s. reqwest's
    /// resolver runs getaddrinfo on the blocking pool, so a reconnect stuck
    /// in DNS at close time must not hold the join past the bound.
    #[test]
    fn shutdown_is_bounded_by_a_hung_blocking_task() {
        let mut rt = SdkRuntime::start(RuntimeOptions::default()).unwrap();
        let (hold_tx, hold_rx) = mpsc::channel::<()>();
        let (started_tx, started_rx) = mpsc::channel::<()>();
        rt.handle().spawn_blocking(move || {
            started_tx.send(()).unwrap();
            // A stuck getaddrinfo: returns only when the test lets go.
            let _ = hold_rx.recv();
        });
        started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let (done_tx, done_rx) = mpsc::channel();
        let closer = thread::spawn(move || {
            let t = std::time::Instant::now();
            rt.shutdown();
            done_tx.send(t.elapsed()).unwrap();
        });
        let took = done_rx.recv_timeout(RUNTIME_SHUTDOWN_BOUND + Duration::from_secs(3));
        drop(hold_tx); // release the blocking thread either way
        let took = took.expect("shutdown waited on a hung blocking task");
        assert!(
            took >= RUNTIME_SHUTDOWN_BOUND - Duration::from_millis(100),
            "{took:?}"
        );
        closer.join().unwrap();
    }

    #[test]
    fn shutdown_from_an_sdk_thread_does_not_deadlock() {
        let rt = SdkRuntime::start(RuntimeOptions::default()).unwrap();
        let rt = std::sync::Arc::new(std::sync::Mutex::new(Some(rt)));
        let inner = std::sync::Arc::clone(&rt);
        let handle = crate::sync::lock(&rt).as_ref().unwrap().handle().clone();
        let (tx, rx) = mpsc::channel();
        handle.spawn_blocking(move || {
            // Dropping the runtime from its own blocking pool must return.
            let taken = crate::sync::lock(&inner).take();
            drop(taken);
            tx.send(()).unwrap();
        });
        rx.recv_timeout(Duration::from_secs(5))
            .expect("shutdown from an SDK thread deadlocked");
    }
}

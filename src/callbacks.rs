//! The `quonfig-callbacks` thread that runs `on_config_update` (plan
//! sections 2 and 5.6), ported from sdk-go `deliverConfigUpdates` and
//! `invokeOnConfigUpdate`.
//!
//! Every install queues one delivery. The thread runs them one at a time,
//! in install order, with no SDK lock held, so the callback may call
//! getters, install again or close the client. An install made from inside
//! the callback is queued behind it and delivered after it returns. A
//! panicking callback is caught, logged at ERROR and counted; later
//! deliveries go on.
//!
//! Go runs the callback on the goroutine that installed. Here it always
//! runs on its own thread; [`Callbacks::deliver`] can wait for a delivery,
//! which keeps Go's ordering for `build()` (plan D9 (a)).

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, SyncSender, channel, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use crate::runtime::{LiveThread, mark_sdk_thread, on_sdk_thread};
use crate::sync::lock;
use crate::telemetry::transport::Logger;

/// Name of the callback thread.
pub(crate) const CALLBACK_THREAD_NAME: &str = "quonfig-callbacks";

/// The customer's `on_config_update` callback.
pub(crate) type ConfigUpdateFn = Arc<dyn Fn() + Send + Sync + 'static>;

/// Counters the chaos probes and tests read.
#[derive(Debug, Default)]
pub(crate) struct CallbackStats {
    /// Callbacks run to completion or caught panicking.
    pub(crate) deliveries: AtomicU64,
    /// `callback_errors_total{callback="on_config_update"}`.
    pub(crate) errors: AtomicU64,
}

/// One queued delivery; `ack` is told once it has run. A barrier (`run`
/// false) only acknowledges, once every delivery queued before it ran.
struct Delivery {
    ack: Option<SyncSender<()>>,
    run: bool,
}

/// The sending side, held by the client's shared state so every install
/// path can queue a delivery.
#[derive(Debug)]
pub(crate) struct Callbacks {
    tx: Mutex<Option<Sender<Delivery>>>,
    #[cfg_attr(not(any(test, feature = "test-hooks")), allow(dead_code))]
    pub(crate) stats: Arc<CallbackStats>,
}

impl Callbacks {
    /// Starts the callback thread for `f`, logging through `log` (the
    /// client's delivery logger, so a test capture sees the panic line).
    pub(crate) fn start(f: ConfigUpdateFn, log: Logger) -> std::io::Result<(Self, JoinHandle<()>)> {
        let (tx, rx) = channel::<Delivery>();
        let stats = Arc::new(CallbackStats::default());
        let thread_stats = Arc::clone(&stats);
        let live = LiveThread::new();
        let handle = thread::Builder::new()
            .name(CALLBACK_THREAD_NAME.to_owned())
            .spawn(move || {
                let _live = live;
                mark_sdk_thread();
                run(&f, &rx, &thread_stats, &log);
            })?;
        Ok((
            Self {
                tx: Mutex::new(Some(tx)),
                stats,
            },
            handle,
        ))
    }

    /// Queues one delivery for an install that just happened. With `wait`,
    /// returns once it has run, unless called from an SDK thread (a
    /// callback waiting on its own queue would never return).
    pub(crate) fn deliver(&self, wait: bool) {
        self.enqueue(wait, true);
    }

    /// Waits until every delivery queued so far has run (Go's `Refresh`
    /// returns after its deliveries). Returns at once on an SDK thread.
    pub(crate) fn barrier(&self) {
        self.enqueue(true, false);
    }

    fn enqueue(&self, wait: bool, run: bool) {
        let wait = wait && !on_sdk_thread();
        if !run && !wait {
            return;
        }
        let (ack, done) = if wait {
            let (tx, rx) = sync_channel(1);
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };
        let sent = match lock(&self.tx).as_ref() {
            Some(tx) => tx.send(Delivery { ack, run }).is_ok(),
            None => false,
        };
        if let (true, Some(done)) = (sent, done) {
            // An error means the thread is gone; nothing to wait for.
            let _ = done.recv();
        }
    }

    /// Stops accepting deliveries. The thread runs what is queued, then
    /// exits.
    pub(crate) fn stop(&self) {
        lock(&self.tx).take();
    }
}

fn run(f: &ConfigUpdateFn, rx: &Receiver<Delivery>, stats: &CallbackStats, log: &Logger) {
    // Ends when every sender is gone, after the queue drains.
    while let Ok(delivery) = rx.recv() {
        if !delivery.run {
            if let Some(ack) = delivery.ack {
                let _ = ack.send(());
            }
            continue;
        }
        if catch_unwind(AssertUnwindSafe(|| f())).is_err() {
            stats.errors.fetch_add(1, Ordering::Relaxed);
            log.log(
                log::Level::Error,
                "quonfig: on_config_update callback panicked; SDK continuing callback=on_config_update"
                    .into(),
            );
        }
        stats.deliveries.fetch_add(1, Ordering::Relaxed);
        if let Some(ack) = delivery.ack {
            let _ = ack.send(());
        }
    }
}

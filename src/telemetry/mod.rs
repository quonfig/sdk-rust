//! Telemetry (plan section 6.9), ported from `sdk-go/telemetry.go` and
//! `sdk-go/internal/telemetry/`.
//!
//! The getters hand each matched evaluation and each new context to the
//! [`Recorder`] through a bounded queue; they never block, never wait on
//! I/O and never take a contended lock. A repeated context is recognized
//! by its fingerprint and skipped before the queue. The telemetry task on
//! the SDK runtime ([`worker`]) owns the aggregators and the transport:
//! one tick per sync interval, one POST in flight, failed batches kept
//! byte-for-byte and resent (ITD `chaos/telemetry-transport-contract.md`
//! P1-P10).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use tokio::sync::Notify;

use crate::config::{ConfigType, StoredValue, ValueType};
use crate::context::Contexts;
use crate::eval::{Compiled, EvalMatch, EvalReason};

pub(crate) mod aggregators;
mod fingerprint;
pub(crate) mod transport;
pub(crate) mod worker;

#[cfg(all(test, feature = "test-hooks"))]
mod contract_tests;

use aggregators::{ContextSet, Now};
use fingerprint::{Fingerprint, Seeds};
pub(crate) use transport::Logger;

/// What context data telemetry sends.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum ContextTelemetryMode {
    /// No context telemetry.
    None,
    /// Context names and field types only (wire value `shapes_only`).
    Shapes,
    /// Shapes, plus at most one example context per identity per hour (an
    /// example needs a `key` or `trackingId` property). The default.
    #[default]
    PeriodicExample,
}

/// Default caps and timeouts (server SDK class; Go `transport_queue.go`).
pub(crate) const DEFAULT_SYNC_INTERVAL: Duration = Duration::from_secs(60);
pub(crate) const DEFAULT_TIMEOUT: Duration = Duration::from_secs(15);
pub(crate) const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
pub(crate) const DEFAULT_MAX_RETAINED_BATCHES: usize = 5;
pub(crate) const DEFAULT_MAX_RETAINED_BYTES: usize = 2 * 1024 * 1024;
pub(crate) const DEFAULT_MAX_RETAINED_AGE: Duration = Duration::from_secs(300);
pub(crate) const DEFAULT_MAX_EVALUATION_SUMMARIES: usize = 10_000;
pub(crate) const DEFAULT_MAX_CONTEXT_SHAPE_FIELDS: usize = 10_000;
pub(crate) const DEFAULT_MAX_EXAMPLE_CONTEXTS: usize = 10_000;
pub(crate) const DEFAULT_MAX_EXAMPLE_CONTEXTS_SEEN: usize = 100_000;
/// `close()` and `flush()` give the live window one POST bounded by this
/// (P8).
pub(crate) const SHUTDOWN_FLUSH_DEADLINE: Duration = Duration::from_secs(5);
/// Records waiting for the telemetry task (Go `queueCapacity`). A full
/// queue drops the record.
pub(crate) const QUEUE_CAPACITY: usize = 10_000;
/// Contexts the dedupe remembers per window.
const MAX_RECORDED_CONTEXTS: usize = 4096;

/// Resolved telemetry settings (Go `telemetry.Config`).
#[derive(Clone)]
pub(crate) struct Options {
    pub(crate) sdk_key: String,
    /// The telemetry base URL; POSTs go to `<url>/api/v1/telemetry/`.
    pub(crate) url: String,
    pub(crate) collect_evaluation_summaries: bool,
    pub(crate) context_mode: ContextTelemetryMode,
    pub(crate) sync_interval: Duration,
    pub(crate) timeout: Duration,
    pub(crate) connect_timeout: Duration,
    pub(crate) max_retained_batches: usize,
    pub(crate) max_retained_bytes: usize,
    pub(crate) max_retained_age: Duration,
    pub(crate) max_evaluation_summaries: usize,
    pub(crate) max_context_shape_fields: usize,
    pub(crate) max_example_contexts: usize,
    pub(crate) max_example_contexts_seen: usize,
    /// Test seam: when false every context goes through the queue (Go
    /// `DisableContextDedupe`).
    pub(crate) dedupe: bool,
    pub(crate) log: Logger,
    /// The example rate limit's clock.
    pub(crate) example_now: Now,
    /// Test seam: fail building the HTTP client.
    #[cfg(feature = "test-hooks")]
    pub(crate) fail_http_client: bool,
}

impl std::fmt::Debug for Options {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Options")
            .field("url", &self.url)
            .field("context_mode", &self.context_mode)
            .finish_non_exhaustive()
    }
}

impl Options {
    pub(crate) fn new(sdk_key: String, url: String) -> Self {
        Self {
            sdk_key,
            url,
            collect_evaluation_summaries: true,
            context_mode: ContextTelemetryMode::PeriodicExample,
            sync_interval: DEFAULT_SYNC_INTERVAL,
            timeout: DEFAULT_TIMEOUT,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            max_retained_batches: DEFAULT_MAX_RETAINED_BATCHES,
            max_retained_bytes: DEFAULT_MAX_RETAINED_BYTES,
            max_retained_age: DEFAULT_MAX_RETAINED_AGE,
            max_evaluation_summaries: DEFAULT_MAX_EVALUATION_SUMMARIES,
            max_context_shape_fields: DEFAULT_MAX_CONTEXT_SHAPE_FIELDS,
            max_example_contexts: DEFAULT_MAX_EXAMPLE_CONTEXTS,
            max_example_contexts_seen: DEFAULT_MAX_EXAMPLE_CONTEXTS_SEEN,
            dedupe: true,
            log: Logger::default(),
            example_now: Arc::new(Instant::now),
            #[cfg(feature = "test-hooks")]
            fail_http_client: false,
        }
    }

    /// Whether anything is collected (Go `TelemetryEnabled`, given a key
    /// and a URL).
    pub(crate) fn collects(&self) -> bool {
        self.collect_evaluation_summaries || self.context_mode != ContextTelemetryMode::None
    }
}

/// A record on its way to the telemetry task.
pub(crate) enum Item {
    /// A matched evaluation. The value is found again in `cfg` by its
    /// position, so a read with a stored value copies nothing.
    Eval {
        cfg: Arc<Compiled>,
        in_env: bool,
        rule_index: usize,
        weighted_index: Option<usize>,
        reason: u8,
        /// The resolved value of a non-confidential ENV_VAR value.
        resolved: Option<Box<StoredValue>>,
    },
    /// A context set the aggregators have not seen this window.
    Context {
        set: ContextSet,
        fingerprint: Option<Fingerprint>,
    },
}

/// The getters' side of telemetry, shared with the telemetry task.
pub(crate) struct Recorder {
    tx: SyncSender<Item>,
    pub(crate) notify: Notify,
    scheduled: AtomicBool,
    /// Records queued and not yet aggregated.
    pub(crate) pending: AtomicI64,
    /// Context records among them. The dedupe answers only when none is
    /// pending (Go `pendingContexts`).
    pending_contexts: AtomicI64,
    /// Set once the server rejected the SDK key (P3).
    pub(crate) disabled: AtomicBool,
    summaries: bool,
    shapes: bool,
    examples: bool,
    dedupe: bool,
    seeds: Seeds,
    /// Contexts whose record is a no-op until the next flush, with the
    /// example rate limit's expiry when it applies. Published by the
    /// telemetry task.
    pub(crate) recorded: ArcSwap<HashMap<Fingerprint, Option<Instant>>>,
    example_now: Now,
    /// The delivery paths' failover counters.
    pub(crate) failover: aggregators::Failover,
}

impl std::fmt::Debug for Recorder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Recorder").finish_non_exhaustive()
    }
}

impl Recorder {
    pub(crate) fn new(opts: &Options) -> (Self, Receiver<Item>) {
        let (tx, rx) = mpsc::sync_channel(QUEUE_CAPACITY);
        let mode = opts.context_mode;
        (
            Self {
                tx,
                notify: Notify::new(),
                scheduled: AtomicBool::new(false),
                pending: AtomicI64::new(0),
                pending_contexts: AtomicI64::new(0),
                disabled: AtomicBool::new(false),
                summaries: opts.collect_evaluation_summaries,
                shapes: mode != ContextTelemetryMode::None,
                examples: mode == ContextTelemetryMode::PeriodicExample,
                dedupe: opts.dedupe,
                seeds: Seeds::default(),
                recorded: ArcSwap::from_pointee(HashMap::new()),
                example_now: Arc::clone(&opts.example_now),
                failover: aggregators::Failover::default(),
            },
            rx,
        )
    }

    fn enqueue(&self, item: Item) {
        let context = matches!(item, Item::Context { .. });
        self.pending.fetch_add(1, Ordering::AcqRel);
        if context {
            self.pending_contexts.fetch_add(1, Ordering::AcqRel);
        }
        if let Err(TrySendError::Full(item) | TrySendError::Disconnected(item)) =
            self.tx.try_send(item)
        {
            self.settle(&[item]);
            return;
        }
        // One wake per batch of records, not one per read.
        if !self.scheduled.swap(true, Ordering::AcqRel) {
            self.notify.notify_one();
        }
    }

    /// Marks records as aggregated (or dropped).
    pub(crate) fn settle(&self, items: &[Item]) {
        let contexts = items
            .iter()
            .filter(|i| matches!(i, Item::Context { .. }))
            .count();
        self.settle_counts(items.len(), contexts);
    }

    pub(crate) fn settle_counts(&self, items: usize, contexts: usize) {
        self.pending_contexts
            .fetch_sub(contexts as i64, Ordering::AcqRel);
        self.pending.fetch_sub(items as i64, Ordering::AcqRel);
    }

    /// The telemetry task is about to drain the queue.
    pub(crate) fn clear_scheduled(&self) {
        // A read-modify-write, so it reads (and synchronizes with) a
        // getter's `swap(true)`: the drain then sees that getter's record.
        self.scheduled.swap(false, Ordering::AcqRel);
    }

    fn off(&self) -> bool {
        self.disabled.load(Ordering::Acquire)
    }

    /// Records the merged context of `tiers` unless the aggregators already
    /// hold everything it would add (Go `contextRecorded` and
    /// `recordContext`). Called after the key was found, before
    /// evaluation.
    pub(crate) fn record_context(&self, tiers: &[&Contexts]) {
        if !self.shapes || self.off() {
            return;
        }
        let (fingerprint, empty) = self.seeds.fingerprint(tiers, self.examples);
        if empty {
            return; // an empty context set is never recorded
        }
        if let Some(fp) = fingerprint {
            if self.context_recorded(fp) {
                return;
            }
        }
        let mut set = ContextSet::new();
        for (i, tier) in tiers.iter().enumerate() {
            for (name, props) in tier.iter_named() {
                if !tiers[i + 1..].iter().any(|newer| newer.has_named(name)) {
                    set.push((name.clone(), Arc::clone(props)));
                }
            }
        }
        self.enqueue(Item::Context { set, fingerprint });
    }

    /// Whether a read with `tiers` would skip the context record now.
    #[cfg(all(test, feature = "test-hooks"))]
    pub(crate) fn would_skip(&self, tiers: &[&Contexts]) -> bool {
        match self.seeds.fingerprint(tiers, self.examples) {
            (Some(fp), _) => self.context_recorded(fp),
            (None, _) => false,
        }
    }

    /// Whether recording a context with this fingerprint now would change
    /// nothing. No pending context record means every earlier record has
    /// been aggregated and published, so a hit is exact.
    pub(crate) fn context_recorded(&self, fp: Fingerprint) -> bool {
        if !self.dedupe || self.pending_contexts.load(Ordering::Acquire) != 0 {
            return false;
        }
        match self.recorded.load().get(&fp) {
            None => false,
            Some(None) => true,
            Some(Some(until)) => (self.example_now)() < *until,
        }
    }

    /// Records a matched evaluation (Go `RecordEvaluation`). `resolved` is
    /// the resolver's output, used only for a non-confidential ENV_VAR
    /// value; it is recorded even when resolving failed, as Go does
    /// (plan D12).
    pub(crate) fn record_eval(
        &self,
        cfg: &Arc<Compiled>,
        m: &EvalMatch<'_>,
        resolved: Option<&StoredValue>,
    ) {
        if !self.summaries || cfg.config_type == ConfigType::LogLevel || self.off() {
            return;
        }
        let resolved = resolved
            .filter(|_| m.value.value_type == ValueType::Provided && !m.value.confidential)
            .map(|v| Box::new(v.clone()));
        self.enqueue(Item::Eval {
            cfg: Arc::clone(cfg),
            in_env: m.in_env,
            rule_index: m.rule_index,
            weighted_index: m.weighted_index,
            reason: match m.reason {
                EvalReason::Static => 1,
                EvalReason::TargetingMatch => 2,
                EvalReason::Split => 3,
            },
            resolved,
        });
    }
}

/// Go `generateInstanceHash`: a random UUID v4.
pub(crate) fn instance_hash() -> String {
    let mut b: [u8; 16] = std::array::from_fn(|_| fastrand::u8(..));
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h = aggregators::hex(&b);
    format!(
        "{}-{}-{}-{}-{}",
        &h[..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..]
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instance_hash_is_a_v4_uuid() {
        let h = instance_hash();
        assert_eq!(h.len(), 36);
        assert_eq!(&h[14..15], "4");
        assert!(matches!(&h[19..20], "8" | "9" | "a" | "b"));
        assert_ne!(h, instance_hash());
    }

    #[test]
    fn defaults_match_the_contract() {
        let o = Options::new("k".into(), "u".into());
        assert_eq!(o.timeout, Duration::from_millis(15_000));
        assert_eq!(o.connect_timeout, Duration::from_millis(5_000));
        assert_eq!(o.sync_interval, Duration::from_secs(60));
        assert_eq!(
            (
                o.max_retained_batches,
                o.max_retained_bytes,
                o.max_retained_age
            ),
            (5, 2_097_152, Duration::from_millis(300_000))
        );
        assert_eq!(
            (
                o.max_evaluation_summaries,
                o.max_context_shape_fields,
                o.max_example_contexts,
                o.max_example_contexts_seen
            ),
            (10_000, 10_000, 10_000, 100_000)
        );
        assert_eq!(o.context_mode, ContextTelemetryMode::PeriodicExample);
        assert!(o.collect_evaluation_summaries);
    }
}

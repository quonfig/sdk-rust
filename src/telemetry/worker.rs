//! The telemetry task: aggregation, ticks and POSTs, on the SDK runtime
//! (Go `Submitter`).
//!
//! One task owns every aggregator, the retained queue and the dedupe set,
//! so none of them locks. A POST runs as its own task, so the queue keeps
//! draining into the live window while it is out (P2). The tick model is
//! the contract's: skip if busy; expire; skip if the floor or `Retry-After`
//! has not elapsed; close the window into a batch; drain oldest-first,
//! stopping at the first failure.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::mpsc::Receiver;
use std::time::Duration;

use base64::Engine as _;
use log::Level;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::{Instant, MissedTickBehavior};

use super::aggregators::{EvalMatch, EvalSummaries, Event, Examples, Payload, Shapes, redact};
use super::fingerprint::Fingerprint;
use super::transport::{Queue, StatusClass, classify};
use super::{
    ContextTelemetryMode, Item, MAX_RECORDED_CONTEXTS, Options, Recorder, SHUTDOWN_FLUSH_DEADLINE,
};
use crate::config::ConfigType;

/// The most records one drain moves, so the drain never holds the
/// runtime thread while readers keep the queue full. The queue's capacity:
/// a drain still takes everything queued when it starts.
const DRAIN_BATCH: usize = super::QUEUE_CAPACITY;

/// Where a command's answer goes: a blocking caller or an async one.
#[derive(Debug)]
pub(crate) enum Reply {
    Sync(std::sync::mpsc::Sender<()>),
    Async(oneshot::Sender<()>),
}

impl Reply {
    fn send(self) {
        match self {
            Self::Sync(tx) => {
                let _ = tx.send(());
            }
            Self::Async(tx) => {
                let _ = tx.send(());
            }
        }
    }
}

/// Test-visible transport state (the contract's `retained_count`,
/// `retained_bytes` and `telemetry_enabled`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct DebugState {
    pub(crate) retained_count: usize,
    pub(crate) retained_bytes: usize,
    pub(crate) enabled: bool,
    pub(crate) tick_running: bool,
    pub(crate) post_in_flight: bool,
    pub(crate) posts_started: u64,
}

#[derive(Debug)]
pub(crate) enum Command {
    /// Close the live window and send it, bounded by 5s (`flush()`).
    Flush(Reply),
    /// The final send, then stop (`close()`, P8).
    Close(Reply),
    /// Run one tick now (tests).
    #[allow(dead_code)]
    Tick,
    /// Report the transport state (tests).
    #[allow(dead_code)]
    State(std::sync::mpsc::Sender<DebugState>),
}

/// What one POST came back with.
enum PostResult {
    Status {
        status: u16,
        retry_after: String,
        snippet: String,
    },
    /// Timeout or network error, described for the logs.
    Failed(String),
}

/// The telemetry task's state.
pub(crate) struct Worker {
    rec: Arc<Recorder>,
    rx: Receiver<Item>,
    opts: Options,
    http: reqwest::Client,
    /// The endpoint without URL userinfo, which reqwest would turn into a
    /// second Authorization header; the SDK key is the only credential.
    post_url: Arc<str>,
    auth: Arc<str>,
    instance_hash: String,
    summaries: Option<EvalSummaries>,
    shapes: Option<Shapes>,
    examples: Option<Examples>,
    queue: Queue,
    recorded: HashMap<Fingerprint, Option<std::time::Instant>>,
    recorded_dirty: bool,
    /// A drain is running (from a tick or a flush until it stops).
    draining: bool,
    /// The POST in flight and the batch it carries.
    post: Option<(u64, JoinHandle<PostResult>)>,
    /// POSTs started over the task's life (tests).
    posts_started: u64,
    /// Flushes waiting for the current drain to end, each answered at its
    /// 5s deadline at the latest.
    flush_waiters: Vec<(Instant, Reply)>,
}

impl Worker {
    pub(crate) fn new(
        rec: Arc<Recorder>,
        rx: Receiver<Item>,
        opts: Options,
        http: reqwest::Client,
    ) -> Self {
        let endpoint = format!("{}/api/v1/telemetry/", opts.url);
        let auth = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(format!("1:{}", opts.sdk_key))
        );
        let summaries = opts
            .collect_evaluation_summaries
            .then(|| EvalSummaries::new(opts.max_evaluation_summaries));
        let shapes = (opts.context_mode != ContextTelemetryMode::None)
            .then(|| Shapes::new(opts.max_context_shape_fields));
        let examples = (opts.context_mode == ContextTelemetryMode::PeriodicExample).then(|| {
            Examples::new(
                opts.max_example_contexts,
                opts.max_example_contexts_seen,
                Arc::clone(&opts.example_now),
            )
        });
        let queue = Queue::new(
            opts.log.clone(),
            endpoint.clone(),
            opts.max_retained_batches,
            opts.max_retained_bytes,
            opts.max_retained_age,
        );
        Self {
            rec,
            rx,
            http,
            auth: auth.into(),
            post_url: crate::delivery::strip_userinfo(&endpoint).into(),
            instance_hash: super::instance_hash(),
            summaries,
            shapes,
            examples,
            queue,
            recorded: HashMap::new(),
            recorded_dirty: false,
            draining: false,
            post: None,
            flush_waiters: Vec::new(),
            posts_started: 0,
            opts,
        }
    }

    /// Runs until `close`, or until every command sender is gone.
    /// `started` is told once the tick schedule is fixed.
    pub(crate) async fn run(
        mut self,
        mut commands: mpsc::UnboundedReceiver<Command>,
        started: std::sync::mpsc::Sender<()>,
    ) {
        let interval = self.opts.sync_interval;
        let mut ticker = tokio::time::interval_at(Instant::now() + interval, interval);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let _ = started.send(());
        let rec = Arc::clone(&self.rec);
        loop {
            let (flush_at, flush_waiting) =
                (self.next_flush_deadline(), !self.flush_waiters.is_empty());
            tokio::select! {
                () = rec.notify.notified() => {
                    if self.drain_queue() {
                        // Readers outran this batch: come back for the rest
                        // after the other branches and tasks had a turn.
                        rec.notify.notify_one();
                        tokio::task::yield_now().await;
                    }
                }
                _ = ticker.tick() => self.tick().await,
                r = async { (&mut self.post.as_mut().expect("guarded").1).await }, if self.post.is_some() => {
                    let (id, _) = self.post.take().expect("guarded");
                    let r = r.unwrap_or_else(|e| PostResult::Failed(format!("network error: {e}")));
                    self.on_post(id, r);
                }
                () = tokio::time::sleep_until(flush_at), if flush_waiting => {
                    // The drain goes on; the caller stops waiting.
                    let now = Instant::now();
                    let (due, rest) = std::mem::take(&mut self.flush_waiters)
                        .into_iter()
                        .partition::<Vec<_>, _>(|(at, _)| *at <= now);
                    self.flush_waiters = rest;
                    for (_, w) in due {
                        w.send();
                    }
                }
                cmd = commands.recv() => match cmd {
                    Some(Command::Flush(reply)) => self.flush(reply).await,
                    Some(Command::Tick) => self.tick().await,
                    Some(Command::State(tx)) => {
                        let (retained_count, retained_bytes) = self.queue.counts();
                        let _ = tx.send(DebugState {
                            retained_count,
                            retained_bytes,
                            enabled: !self.queue.disabled,
                            tick_running: self.draining,
                            post_in_flight: self.post.is_some(),
                            posts_started: self.posts_started,
                        });
                    }
                    Some(Command::Close(reply)) => {
                        self.close().await;
                        reply.send();
                        return;
                    }
                    None => {
                        self.abort_post();
                        return;
                    }
                },
            }
        }
    }

    fn next_flush_deadline(&self) -> Instant {
        self.flush_waiters
            .iter()
            .map(|(at, _)| *at)
            .min()
            .unwrap_or_else(Instant::now)
    }

    /// Moves up to [`DRAIN_BATCH`] queued records into the aggregators,
    /// publishes the dedupe set, then marks the records settled (in that
    /// order, so a reader that sees nothing pending also sees what they
    /// added). Returns whether it stopped at the bound with records maybe
    /// left: readers on other threads can refill the queue as fast as it
    /// drains, and an unbounded loop would hold the runtime thread.
    fn drain_queue(&mut self) -> bool {
        self.rec.clear_scheduled();
        let (mut items, mut contexts) = (0, 0);
        while items < DRAIN_BATCH {
            let Ok(item) = self.rx.try_recv() else {
                break;
            };
            items += 1;
            if matches!(item, Item::Context { .. }) {
                contexts += 1;
            }
            self.process(item);
        }
        self.publish_recorded();
        self.rec.settle_counts(items, contexts);
        items == DRAIN_BATCH
    }

    fn process(&mut self, item: Item) {
        match item {
            Item::Eval {
                cfg,
                in_env,
                rule_index,
                weighted_index,
                reason,
                resolved,
            } => {
                let Some(summaries) = &mut self.summaries else {
                    return;
                };
                let Some(stored) = cfg.value_at(in_env, rule_index, weighted_index) else {
                    return;
                };
                let reportable = (stored.confidential || cfg.config_type == ConfigType::Secret)
                    .then(|| redact(stored));
                summaries.record(EvalMatch {
                    config_id: &cfg.id,
                    config_key: &cfg.key,
                    config_type: cfg.config_type.as_str(),
                    rule_index,
                    weighted_index: weighted_index.unwrap_or(0),
                    value: resolved.as_deref().unwrap_or(stored),
                    reportable,
                    reason,
                });
            }
            Item::Context { set, fingerprint } => {
                let (complete, retyped) = self
                    .shapes
                    .as_mut()
                    .map_or((true, false), |s| s.record(&set));
                let (until, settled) = self
                    .examples
                    .as_mut()
                    .map_or((None, true), |e| e.record(&set));
                // A field changed type: contexts recorded with the old type
                // would change it back, so forget them all.
                if retyped && !self.recorded.is_empty() {
                    self.recorded.clear();
                    self.recorded_dirty = true;
                }
                if let Some(fp) = fingerprint {
                    if complete
                        && settled
                        && self.opts.dedupe
                        && (self.recorded.len() < MAX_RECORDED_CONTEXTS
                            || self.recorded.contains_key(&fp))
                    {
                        self.recorded.insert(fp, until);
                        self.recorded_dirty = true;
                    }
                }
            }
        }
    }

    fn publish_recorded(&mut self) {
        if std::mem::take(&mut self.recorded_dirty) {
            self.rec.recorded.store(Arc::new(self.recorded.clone()));
        }
    }

    /// Drains the aggregators into one serialized payload, or `None` for
    /// an empty window. This is the only serialization: retained batches
    /// are resent as these exact bytes (P5).
    async fn serialize_window(&mut self) -> Option<Vec<u8>> {
        // One bounded batch: records that arrive while it runs belong to
        // the next window.
        self.drain_queue();
        // The flush clears the aggregators, so every context must be
        // recorded again: forget them first.
        if !self.recorded.is_empty() {
            self.recorded.clear();
            self.recorded_dirty = true;
            self.publish_recorded();
        }
        let events: Vec<Event> = [
            self.summaries.as_mut().and_then(EvalSummaries::take),
            self.shapes.as_mut().and_then(Shapes::take),
            self.examples.as_mut().and_then(Examples::take),
            self.rec.failover.take(),
        ]
        .into_iter()
        .flatten()
        .collect();
        if events.is_empty() {
            return None;
        }
        let payload = Payload {
            instance_hash: self.instance_hash.clone(),
            events,
        };
        // Serialization can take a while for a big window; keep it off the
        // runtime thread so no timer waits on it.
        match tokio::task::spawn_blocking(move || serde_json::to_vec(&payload)).await {
            Ok(Ok(body)) => Some(body),
            Ok(Err(e)) => {
                self.queue.log.log(
                    Level::Debug,
                    format!("quonfig: Telemetry batch could not be serialized: {e}"),
                );
                None
            }
            Err(_) => None,
        }
    }

    /// One tick (contract tick model).
    async fn tick(&mut self) {
        if self.draining || self.queue.disabled {
            return; // P2: the live window keeps aggregating
        }
        self.queue.expire();
        if !self.queue.send_allowed() {
            return;
        }
        if let Some(body) = self.serialize_window().await {
            self.queue.append(body);
        }
        self.draining = true;
        self.send_next();
    }

    /// `flush()`: close the live window and send it now, as a tick does,
    /// answering when that drain ends.
    async fn flush(&mut self, reply: Reply) {
        if self.queue.disabled || (!self.draining && !self.queue.send_allowed()) {
            reply.send();
            return;
        }
        if let Some(body) = self.serialize_window().await {
            self.queue.append(body);
        }
        self.flush_waiters
            .push((Instant::now() + SHUTDOWN_FLUSH_DEADLINE, reply));
        if !self.draining {
            self.draining = true;
            self.send_next();
        }
    }

    /// Starts the POST of the oldest batch, or ends the drain.
    fn send_next(&mut self) {
        let Some((id, body)) = self.queue.head() else {
            self.end_drain();
            return;
        };
        let post = self.post_task(body, self.opts.timeout);
        self.posts_started += 1;
        self.post = Some((id, tokio::spawn(post)));
    }

    fn end_drain(&mut self) {
        self.queue.drop_oversize();
        self.draining = false;
        for (_, w) in self.flush_waiters.drain(..) {
            w.send();
        }
    }

    fn on_post(&mut self, id: u64, r: PostResult) {
        match r {
            PostResult::Failed(desc) => {
                self.queue.on_retryable_failure(id, desc, "");
                self.end_drain();
            }
            PostResult::Status {
                status,
                retry_after,
                snippet,
            } => match classify(status) {
                StatusClass::Ok => {
                    self.queue.on_success(id);
                    self.send_next();
                }
                StatusClass::Retryable => {
                    self.queue
                        .on_retryable_failure(id, status.to_string(), &retry_after);
                    self.end_drain();
                }
                StatusClass::Auth => {
                    self.queue.disable(status);
                    self.rec
                        .disabled
                        .store(true, std::sync::atomic::Ordering::Release);
                    // Discard what was collected for the dead endpoint.
                    // Later records are refused by the disabled flag.
                    while self.drain_queue() {}
                    self.summaries = None;
                    self.shapes = None;
                    self.examples = None;
                    self.end_drain();
                }
                StatusClass::Rejected => {
                    self.queue.on_rejected(id, status, &snippet);
                    self.send_next();
                }
            },
        }
    }

    fn abort_post(&mut self) {
        if let Some((_, h)) = self.post.take() {
            h.abort();
        }
    }

    /// P8: abort any POST in flight, then give the live window one POST
    /// with a 5s deadline. The retained queue is not drained.
    async fn close(&mut self) {
        self.abort_post();
        self.end_drain();
        if self.queue.disabled {
            return;
        }
        let Some(body) = self.serialize_window().await else {
            return;
        };
        let len = body.len();
        let deadline = self.opts.timeout.min(SHUTDOWN_FLUSH_DEADLINE);
        let result = match self.post_task(body.into(), deadline).await {
            PostResult::Failed(d) => d,
            PostResult::Status { status, .. } if classify(status) == StatusClass::Ok => return,
            PostResult::Status { status, .. } => status.to_string(),
        };
        let (count, _) = self.queue.counts();
        self.queue.log.log(
            Level::Debug,
            format!(
                "quonfig: Telemetry final flush at shutdown failed ({result}); {len} bytes dropped, {count} retained batch(es) abandoned"
            ),
        );
    }

    /// One POST, bounded by `timeout` on the SDK clock.
    fn post_task(
        &self,
        body: Arc<[u8]>,
        timeout: Duration,
    ) -> impl std::future::Future<Output = PostResult> + Send + 'static {
        let req = self
            .http
            .post(&*self.post_url)
            .header("Content-Type", "application/json")
            .header("X-Quonfig-SDK-Version", crate::SDK_VERSION_HEADER)
            .header("Authorization", &*self.auth)
            .body(body.to_vec());
        async move {
            let send = async {
                let mut resp = req.send().await?;
                let status = resp.status().as_u16();
                let retry_after = resp
                    .headers()
                    .get("Retry-After")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default()
                    .to_owned();
                let mut snippet = Vec::new();
                let mut read = 0usize;
                // A body read that fails before the deadline still has
                // the status: a 2xx was accepted (Go `post` returns the
                // status unless the context ended). The deadline is the
                // outer timeout, which turns into a failure.
                while let Ok(Some(chunk)) = resp.chunk().await {
                    if snippet.len() < 1024 {
                        let take = (1024 - snippet.len()).min(chunk.len());
                        snippet.extend_from_slice(&chunk[..take]);
                    }
                    read += chunk.len();
                    if read > (1 << 20) {
                        break;
                    }
                }
                Ok::<_, reqwest::Error>(PostResult::Status {
                    status,
                    retry_after,
                    snippet: String::from_utf8_lossy(&snippet).into_owned(),
                })
            };
            match tokio::time::timeout(timeout, send).await {
                Err(_) => PostResult::Failed("timeout".into()),
                Ok(Ok(r)) => r,
                Ok(Err(e)) => PostResult::Failed(format!("network error: {e}")),
            }
        }
    }
}

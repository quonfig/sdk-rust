//! The SSE stream (plan section 6.2), ported from sdk-go `sse_client.go`
//! and `stream_url.go`.
//!
//! One worker task keeps a stream open to `stream.<primary host>`, parses
//! events and hands each valid config envelope to the install path. The
//! wire format is api-delivery's: `id: <version>` plus `data: <envelope>`
//! blocks, and a `: keepalive` comment every 30s.
//!
//! First-frame rule (ITD `chaos/supervisor-test-contract.md`): a connection
//! counts as connected only at its first valid frame, a complete
//! comment-only block or a data block that decodes and validates as an
//! envelope. 200 headers alone, a block cut off by EOF, a malformed block
//! and an oversized event are not frames. A connection that ends before its
//! first frame is a failed attempt: no connected edge, and the backoff
//! grows.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use base64::Engine as _;
use tokio::sync::{mpsc, watch};

use super::redact_url;
use crate::config::{ConfigEnvelope, decode_envelope};
use crate::telemetry::transport::Logger;
use crate::wait::{WaitHook, WaitKind};

/// The cap on one SSE line and on one event's joined data (Go
/// `sseMaxLine`; contract "Rule — size caps").
pub(crate) const SSE_MAX_LINE: usize = 4 * 1024 * 1024;
/// How long the stream may sit idle before it is dropped: 3x the server's
/// 30s heartbeat (Go `ReadTimeout`).
pub(crate) const DEFAULT_READ_TIMEOUT: Duration = Duration::from_secs(90);
/// How long a connect waits for response headers, independent of the read
/// timeout (Go `HeaderTimeout`, qfg-d1o9).
pub(crate) const DEFAULT_HEADER_TIMEOUT: Duration = Duration::from_secs(90);
/// The reconnect backoff: 500ms doubling to 30s.
pub(crate) const DEFAULT_INITIAL_DELAY: Duration = Duration::from_millis(500);
pub(crate) const DEFAULT_MAX_DELAY: Duration = Duration::from_secs(30);
/// How much of a non-200 body is drained.
const MAX_ERROR_BODY_BYTES: usize = 4096;
/// The path appended to the stream base URL.
const SSE_PATH: &str = "/api/v2/sse/config";

/// Receives each valid envelope; runs off the runtime thread.
pub(crate) type EnvelopeSink = Arc<dyn Fn(ConfigEnvelope) + Send + Sync>;
/// Receives connection edges: `true` at a connection's first frame, `false`
/// when a connected stream ends.
pub(crate) type StateSink = Arc<dyn Fn(bool) + Send + Sync>;

/// Layer 1 counters (Go `workerMetrics`): connect attempts and restarts by
/// reason. They outlive one worker.
#[derive(Debug, Default)]
pub(crate) struct SseMetrics {
    pub(crate) connect_attempts: AtomicU64,
    /// `worker_restart_total{layer="1",reason="stream_ended"}`.
    pub(crate) restarts_stream_ended: AtomicU64,
    /// `worker_restart_total{layer="1",reason="connect_failed"}`.
    pub(crate) restarts_connect_failed: AtomicU64,
    /// Envelope installs that panicked (`callback_errors_total`
    /// `{callback="on_envelope"}`).
    pub(crate) envelope_panics: AtomicU64,
}

/// What the worker needs (Go `sseClientConfig`).
#[derive(Clone)]
pub(crate) struct SseConfig {
    /// The full stream URL, path included.
    pub(crate) url: String,
    pub(crate) sdk_key: String,
    /// An HTTP/1.1-only client ([`crate::http::sse_client`]).
    pub(crate) http: reqwest::Client,
    pub(crate) read_timeout: Duration,
    pub(crate) header_timeout: Duration,
    pub(crate) initial_delay: Duration,
    pub(crate) max_delay: Duration,
    pub(crate) on_envelope: EnvelopeSink,
    /// The SDK's own bookkeeping: called inline on the worker, in order. It
    /// must be quick and never block (Go `OnStateChangeInternal`).
    pub(crate) on_state: Option<StateSink>,
    /// Called with the same edges, in order, on a blocking thread, so a
    /// slow observer never stalls the reader (Go `OnStateChange`). Only
    /// tests set it in v1.
    pub(crate) observer: Option<StateSink>,
    pub(crate) log: Logger,
    pub(crate) wait: WaitHook,
    pub(crate) metrics: Arc<SseMetrics>,
}

impl std::fmt::Debug for SseConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SseConfig")
            .field("url", &redact_url(&self.url))
            .field("read_timeout", &self.read_timeout)
            .field("header_timeout", &self.header_timeout)
            .finish_non_exhaustive()
    }
}

impl SseConfig {
    /// A config with the production timeouts and backoff.
    pub(crate) fn new(
        url: String,
        sdk_key: String,
        http: reqwest::Client,
        on_envelope: EnvelopeSink,
    ) -> Self {
        Self {
            url,
            sdk_key,
            http,
            read_timeout: DEFAULT_READ_TIMEOUT,
            header_timeout: DEFAULT_HEADER_TIMEOUT,
            initial_delay: DEFAULT_INITIAL_DELAY,
            max_delay: DEFAULT_MAX_DELAY,
            on_envelope,
            on_state: None,
            observer: None,
            log: Logger::default(),
            wait: WaitHook::default(),
            metrics: Arc::default(),
        }
    }
}

/// A running worker. Dropping it does not stop the worker; [`Self::stop`]
/// (or the runtime stopping) does.
#[derive(Debug)]
pub(crate) struct SseHandle {
    stop: watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

/// How long [`SseHandle::stop_and_wait`] waits for the worker (Go
/// `sseClient.Stop`).
pub(crate) const STOP_TIMEOUT: Duration = Duration::from_secs(5);

impl SseHandle {
    /// Signals the worker to stop; it ends the connection and reports a
    /// final disconnected edge.
    pub(crate) fn stop(&self) {
        self.stop.send_replace(true);
    }

    /// Signals the stop and waits for the worker to exit, up to
    /// [`STOP_TIMEOUT`] (Go `sseClient.Stop`: a wedged worker must not
    /// deadlock close). Runs on the SDK runtime.
    pub(crate) async fn stop_and_wait(self) {
        self.stop();
        let _ = tokio::time::timeout(STOP_TIMEOUT, self.task).await;
    }

    /// Whether the worker task has exited.
    #[cfg(test)]
    pub(crate) fn finished(&self) -> bool {
        self.task.is_finished()
    }
}

/// Starts the worker on `rt` (Go `Start`).
pub(crate) fn start(cfg: SseConfig, rt: &tokio::runtime::Handle) -> SseHandle {
    let (stop, stop_rx) = watch::channel(false);
    let worker = Worker::new(cfg, rt);
    let task = rt.spawn(worker.run(stop_rx));
    SseHandle { stop, task }
}

/// The stream URL for a delivery base URL: `stream.` before the host,
/// everything else kept (Go `deriveStreamURL`), then the SSE path. A URL
/// that does not derive falls back to itself, as in Go, so HTTP polling is
/// never blocked by a bad stream derivation.
pub(crate) fn stream_url_for(base: &str) -> String {
    let base = base.trim_end_matches('/');
    let derived = derive_stream_url(base).unwrap_or_else(|_| base.to_owned());
    format!("{derived}{SSE_PATH}")
}

/// The stream URL from a test override: used as given, plus the SSE path
/// (Go `testStreamURLOverride`).
#[cfg(any(test, feature = "test-hooks"))]
pub(crate) fn stream_url_override(url: &str) -> String {
    format!("{}{SSE_PATH}", url.trim_end_matches('/'))
}

/// Inserts `stream.` before the host of `api_url`, keeping scheme,
/// userinfo, port, path and query (Go `deriveStreamURL`).
pub(crate) fn derive_stream_url(api_url: &str) -> Result<String, String> {
    let api_url = api_url.trim();
    if api_url.is_empty() {
        return Err("empty URL".into());
    }
    let parsed = reqwest::Url::parse(api_url).map_err(|e| format!("parse {api_url:?}: {e}"))?;
    if parsed.host_str().is_none_or(str::is_empty) {
        return Err(format!("missing host in {api_url:?}"));
    }
    // Edit the text rather than the parsed URL, which would normalize it
    // (a bare origin gains a trailing "/").
    let start = api_url
        .find("://")
        .map(|i| i + 3)
        .ok_or_else(|| format!("missing scheme in {api_url:?}"))?;
    let end = api_url[start..]
        .find(['/', '?', '#'])
        .map_or(api_url.len(), |i| start + i);
    let host_at = api_url[start..end]
        .rfind('@')
        .map_or(start, |i| start + i + 1);
    Ok(format!(
        "{}stream.{}",
        &api_url[..host_at],
        &api_url[host_at..]
    ))
}

/// A complete event block.
#[derive(Debug, PartialEq, Eq)]
enum Block {
    /// A comment-only block: the keepalive.
    Keepalive,
    /// A block with `data:`, joined with `\n`.
    Data(Vec<u8>),
}

/// An event over the size cap.
#[derive(Debug, PartialEq, Eq)]
struct TooLong;

/// The incremental line and block parser (Go `parseStream`'s scanner and
/// `flush`). Lines split on `\n` with one trailing `\r` stripped, as
/// `bufio.ScanLines` does; a bare `\r` does not end a line.
#[derive(Debug, Default)]
struct Parser {
    /// The current, unterminated line.
    line: Vec<u8>,
    data: Vec<u8>,
    saw_comment: bool,
    saw_field: bool,
    blocks: Vec<Block>,
}

impl Parser {
    /// Consumes `chunk`. Completed blocks queue in `blocks`. Memory stays
    /// bounded near the cap: an over-long line fails before it is all read.
    fn feed(&mut self, mut chunk: &[u8]) -> Result<(), TooLong> {
        while let Some(nl) = chunk.iter().position(|&b| b == b'\n') {
            // A line and its newline must fit the scanner's buffer.
            if self.line.len() + nl >= SSE_MAX_LINE {
                return Err(TooLong);
            }
            let mut line = std::mem::take(&mut self.line);
            line.extend_from_slice(&chunk[..nl]);
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            self.line_done(&line)?;
            line.clear();
            self.line = line;
            chunk = &chunk[nl + 1..];
        }
        if self.line.len() + chunk.len() >= SSE_MAX_LINE {
            return Err(TooLong);
        }
        self.line.extend_from_slice(chunk);
        Ok(())
    }

    fn line_done(&mut self, line: &[u8]) -> Result<(), TooLong> {
        if line.is_empty() {
            self.flush();
            return Ok(());
        }
        if line[0] == b':' {
            // A comment: the block counts as a keepalive frame only once its
            // terminating blank line arrives, and only if it has no field.
            self.saw_comment = true;
            return Ok(());
        }
        self.saw_field = true;
        // `data: x` or `data:x`; `id:`, `event:` and `retry:` are ignored.
        if let Some(rest) = line.strip_prefix(b"data:") {
            let rest = rest.strip_prefix(b" ").unwrap_or(rest);
            let sep = usize::from(!self.data.is_empty());
            // The joined event is capped like one line.
            if self.data.len() + sep + rest.len() > SSE_MAX_LINE {
                return Err(TooLong);
            }
            if sep == 1 {
                self.data.push(b'\n');
            }
            self.data.extend_from_slice(rest);
        }
        Ok(())
    }

    /// A blank line ends the block.
    fn flush(&mut self) {
        let comment_only = self.saw_comment && !self.saw_field;
        self.saw_comment = false;
        self.saw_field = false;
        if self.data.is_empty() {
            if comment_only {
                self.blocks.push(Block::Keepalive);
            }
            return;
        }
        self.blocks
            .push(Block::Data(std::mem::take(&mut self.data)));
    }
}

/// The worker's state, touched only by its own task.
struct Worker {
    cfg: SseConfig,
    auth: String,
    connected: bool,
    /// Edges queued for the observer, drained in order by one task.
    edges: Option<mpsc::UnboundedSender<bool>>,
    /// The last stream ended on an oversized event (qfg-9dxb.6): until an
    /// envelope gets through, only an envelope counts as a frame.
    oversized: bool,
    /// The 401/403 logged at WARN, re-armed by a 200.
    auth_warned_status: u16,
    /// The current connection delivered a valid frame.
    frame_seen: bool,
}

impl Worker {
    fn new(cfg: SseConfig, rt: &tokio::runtime::Handle) -> Self {
        let edges = cfg.observer.clone().map(|observer| {
            let (tx, mut rx) = mpsc::unbounded_channel::<bool>();
            rt.spawn(async move {
                while let Some(v) = rx.recv().await {
                    let o = Arc::clone(&observer);
                    // A panicking or slow observer never reaches the reader.
                    let _ = tokio::task::spawn_blocking(move || o(v)).await;
                }
            });
            tx
        });
        let auth = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(format!("1:{}", cfg.sdk_key))
        );
        Self {
            cfg,
            auth,
            connected: false,
            edges,
            oversized: false,
            auth_warned_status: 0,
            frame_seen: false,
        }
    }

    /// Records a state edge and reports it once per actual change (Go
    /// `setConnected`).
    fn set_connected(&mut self, v: bool) {
        if self.connected == v {
            return;
        }
        self.connected = v;
        if let Some(f) = &self.cfg.on_state {
            f(v);
        }
        if let Some(tx) = &self.edges {
            let _ = tx.send(v);
        }
    }

    /// The reconnect loop (Go `runLoop`).
    async fn run(mut self, mut stop: watch::Receiver<bool>) {
        let mut delay = self.cfg.initial_delay;
        loop {
            // A stop that raced the backoff timer: no further attempt.
            if *stop.borrow() {
                break;
            }
            let ok = self.connect_once(&mut stop).await;
            if *stop.borrow() {
                break;
            }
            // The attempt ended without a shutdown: a Layer 1 restart.
            let m = &self.cfg.metrics;
            if ok {
                m.restarts_stream_ended.fetch_add(1, Ordering::Relaxed);
                // A session that delivered a frame resets the backoff; a
                // server-side recycle is normal.
                delay = self.cfg.initial_delay;
            } else {
                m.restarts_connect_failed.fetch_add(1, Ordering::Relaxed);
            }
            // Uniform in [delay/2, delay] (Go `delay/2 + jitter/2`).
            let nanos = u64::try_from(delay.as_nanos()).unwrap_or(u64::MAX);
            let sleep = Duration::from_nanos(nanos / 2 + fastrand::u64(0..=nanos) / 2);
            let sleep = self.cfg.wait.record(WaitKind::SseBackoff, sleep);
            tokio::select! {
                () = stopped(&mut stop) => break,
                () = tokio::time::sleep(sleep) => {}
            }
            if !ok {
                delay = (delay * 2).min(self.cfg.max_delay);
            }
        }
        self.set_connected(false);
    }

    /// One connection (Go `connectOnce`): true iff it delivered a valid
    /// frame.
    async fn connect_once(&mut self, stop: &mut watch::Receiver<bool>) -> bool {
        self.cfg
            .metrics
            .connect_attempts
            .fetch_add(1, Ordering::Relaxed);
        let url = redact_url(&self.cfg.url);
        let req = self
            .cfg
            .http
            .get(super::strip_userinfo(&self.cfg.url))
            .header("Authorization", &self.auth)
            .header("Accept", "text/event-stream")
            .header("Cache-Control", "no-cache")
            .header("X-Quonfig-SDK-Version", crate::SDK_VERSION_HEADER);
        // The header timeout bounds a peer that accepts the connection and
        // never answers; the read watchdog is armed only after headers.
        let sent = tokio::select! {
            () = stopped(stop) => return false,
            r = tokio::time::timeout(self.cfg.header_timeout, req.send()) => r,
        };
        let mut resp = match sent {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => {
                self.debug(format!(
                    "quonfig: SSE connect failed url={url:?} err={:?}",
                    super::error_chain(&e.without_url())
                ));
                return false;
            }
            Err(_) => {
                self.debug(format!(
                    "quonfig: SSE connect failed url={url:?} err=\"timed out waiting for response headers\""
                ));
                return false;
            }
        };
        let status = resp.status().as_u16();
        if status != 200 {
            // Drain a little so the connection can be reused; never log it.
            let mut drained = 0;
            while drained < MAX_ERROR_BODY_BYTES {
                let chunk = tokio::select! {
                    () = stopped(stop) => break,
                    c = tokio::time::timeout(self.cfg.read_timeout, resp.chunk()) => c,
                };
                match chunk {
                    Ok(Ok(Some(c))) => drained += c.len(),
                    _ => break,
                }
            }
            if matches!(status, 401 | 403) && self.auth_warned_status != status {
                self.auth_warned_status = status;
                self.cfg.log.log(log::Level::Warn, format!(
                    "quonfig: SSE connection rejected: unauthorized (check the SDK key); retrying with backoff url={url:?} status={status}"
                ));
            } else {
                self.debug(format!(
                    "quonfig: SSE connect non-200 url={url:?} status={status}"
                ));
            }
            return false;
        }
        self.auth_warned_status = 0;

        // Not connected on the 200 headers: at the first valid frame.
        self.frame_seen = false;
        let mut parser = Parser::default();
        let mut too_long = false;
        loop {
            let chunk = tokio::select! {
                () = stopped(stop) => break,
                c = tokio::time::timeout(self.cfg.read_timeout, resp.chunk()) => c,
            };
            // A watchdog expiry, a read error or EOF all end the stream. A
            // block cut off by EOF is discarded and is not a frame.
            let Ok(Ok(Some(chunk))) = chunk else { break };
            if parser.feed(&chunk).is_err() {
                too_long = true;
            }
            for block in std::mem::take(&mut parser.blocks) {
                self.block(block).await;
            }
            if too_long {
                break;
            }
        }
        self.set_connected(false);
        if too_long {
            // The server resends the same oversized snapshot on every
            // connect: a failed attempt, and no connected edge until an
            // envelope gets through (qfg-9dxb.6).
            let level = if self.oversized {
                log::Level::Debug
            } else {
                log::Level::Warn
            };
            self.cfg.log.log(level, format!(
                "quonfig: SSE event exceeds the maximum size; dropping it and backing off (fallback polling will take over) url={url:?} maxBytes={SSE_MAX_LINE}"
            ));
            self.oversized = true;
            return false;
        }
        self.frame_seen
    }

    /// Handles one complete block (Go `flush`).
    async fn block(&mut self, block: Block) {
        match block {
            Block::Keepalive => self.frame(false),
            Block::Data(data) => {
                // Decoding up to 4 MiB is CPU work: off the runtime thread.
                let decoded = tokio::task::spawn_blocking(move || {
                    decode_envelope(&data)
                        .ok()
                        .filter(|env| env.validate().is_ok())
                })
                .await
                .ok()
                .flatten();
                // A malformed or non-envelope block is not a frame; it is
                // swallowed so one bad event does not end the stream.
                let Some(env) = decoded else { return };
                self.frame(true);
                let sink = Arc::clone(&self.cfg.on_envelope);
                if let Err(e) = tokio::task::spawn_blocking(move || sink(env)).await {
                    if e.is_panic() {
                        self.cfg
                            .metrics
                            .envelope_panics
                            .fetch_add(1, Ordering::Relaxed);
                        self.cfg.log.log(
                            log::Level::Error,
                            "quonfig: OnEnvelope callback panicked; SSE loop continuing callback=on_envelope".into(),
                        );
                    }
                }
            }
        }
    }

    /// Records a valid frame; the first of a connection reports connected
    /// (Go `frame`).
    fn frame(&mut self, envelope: bool) {
        if self.oversized {
            if !envelope {
                return;
            }
            // An envelope got through after an oversized event.
            self.oversized = false;
        }
        if !self.frame_seen {
            self.frame_seen = true;
            self.set_connected(true);
        }
    }

    fn debug(&self, msg: String) {
        self.cfg.log.log(log::Level::Debug, msg);
    }
}

impl Drop for Worker {
    /// A worker cancelled with its runtime still reports its final
    /// disconnected edge.
    fn drop(&mut self) {
        self.set_connected(false);
    }
}

/// Resolves once a stop is signalled (or its sender is gone).
pub(crate) async fn stopped(rx: &mut watch::Receiver<bool>) {
    loop {
        if *rx.borrow_and_update() {
            return;
        }
        if rx.changed().await.is_err() {
            return;
        }
    }
}

#[cfg(test)]
pub(crate) mod tests;

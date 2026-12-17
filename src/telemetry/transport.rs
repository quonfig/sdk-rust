//! The retained-batch queue of the telemetry transport (policy P3-P7),
//! ported from `sdk-go/internal/telemetry/transport_queue.go`.
//!
//! It stores and resends opaque serialized batches; it knows nothing of the
//! payload. It owns the send gate (the 30s floor after a failure and any
//! `Retry-After`), disable-on-auth and the P7 logging episodes.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use log::Level;
use tokio::time::Instant;

/// No send sooner than this after a failed POST (P4).
pub(crate) const RESEND_FLOOR: Duration = Duration::from_secs(30);
/// `Retry-After` is honored up to this (P4).
pub(crate) const RETRY_AFTER_CAP: Duration = Duration::from_secs(600);
/// At most one drop WARN per this interval (P7).
pub(crate) const DROP_WARN_INTERVAL: Duration = Duration::from_secs(600);

/// Where the telemetry transport logs: the `log` facade, or a test's
/// capture (the SDK logs from its own thread, out of reach of a
/// thread-local capture).
/// A test's log capture: each line's level and message.
#[cfg(any(test, feature = "test-hooks"))]
pub(crate) type LogSink = Arc<std::sync::Mutex<Vec<(Level, String)>>>;

#[derive(Clone, Debug, Default)]
pub(crate) struct Logger {
    #[cfg(any(test, feature = "test-hooks"))]
    pub(crate) capture: Option<LogSink>,
}

impl Logger {
    pub(crate) fn log(&self, level: Level, msg: String) {
        #[cfg(any(test, feature = "test-hooks"))]
        if let Some(c) = &self.capture {
            crate::sync::lock(c).push((level, msg));
            return;
        }
        log::log!(target: "quonfig", level, "{msg}");
    }
}

/// The P3 class of an HTTP status.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StatusClass {
    Ok,
    Retryable,
    Auth,
    Rejected,
}

/// 2xx ok; 401, 403, 404 auth; 408, 429, 5xx retryable; anything else
/// rejected (P3).
pub(crate) fn classify(status: u16) -> StatusClass {
    match status {
        200..=299 => StatusClass::Ok,
        401 | 403 | 404 => StatusClass::Auth,
        408 | 429 | 500..=599 => StatusClass::Retryable,
        _ => StatusClass::Rejected,
    }
}

/// Parses `Retry-After`: delta-seconds, or an IMF-fixdate HTTP-date
/// relative to the wall clock (a past date waits 0). Clamped to 600s;
/// `None` when absent or unparseable.
pub(crate) fn parse_retry_after(header: &str, now: SystemTime) -> Option<Duration> {
    let v = header.trim();
    if v.is_empty() {
        return None;
    }
    let d = if v.bytes().all(|b| b.is_ascii_digit()) {
        v.parse::<u64>()
            .map_or(RETRY_AFTER_CAP, Duration::from_secs)
    } else {
        let at = parse_http_date(v)?;
        at.duration_since(now).unwrap_or(Duration::ZERO)
    };
    Some(d.min(RETRY_AFTER_CAP))
}

/// `Sun, 06 Nov 1994 08:49:37 GMT` (RFC 9110 IMF-fixdate).
fn parse_http_date(s: &str) -> Option<SystemTime> {
    let rest = s.get(5..)?; // "Sun, "
    let mut it = rest.split(' ');
    let day: u64 = it.next()?.parse().ok()?;
    let mon = it.next()?;
    let month = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ]
    .iter()
    .position(|m| *m == mon)? as u64
        + 1;
    let year: u64 = it.next()?.parse().ok()?;
    let mut hms = it.next()?.split(':').map(|p| p.parse::<u64>().ok());
    let (h, m, sec) = (hms.next()??, hms.next()??, hms.next()??);
    if it.next()? != "GMT" || it.next().is_some() || !(1..=31).contains(&day) || year < 1970 {
        return None;
    }
    // Days from the civil date (Howard Hinnant's algorithm).
    let (y, mo) = if month <= 2 {
        (year - 1, month + 9)
    } else {
        (year, month - 3)
    };
    let era = y / 400;
    let yoe = y - era * 400;
    let doy = (153 * mo + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let secs = days * 86_400 + h * 3600 + m * 60 + sec;
    Some(SystemTime::UNIX_EPOCH + Duration::from_secs(secs))
}

/// One serialized window, kept byte-for-byte for resends (P5).
#[derive(Debug)]
pub(crate) struct Batch {
    pub(crate) id: u64,
    pub(crate) body: Arc<[u8]>,
    created: Instant,
    oversize: bool,
}

/// The retained queue and the transport's episode state.
#[derive(Debug)]
pub(crate) struct Queue {
    pub(crate) log: Logger,
    url: String,
    max_batches: usize,
    max_bytes: usize,
    max_age: Duration,
    queue: VecDeque<Batch>,
    next_id: u64,
    last_failure: Option<Instant>,
    retry_after_until: Option<Instant>,
    pub(crate) disabled: bool,
    failures_since_success: u32,
    first_failure: Option<Instant>,
    last_result: String,
    last_drop_warn: Option<Instant>,
    drops_since_warn: u32,
    drops_this_outage: u32,
    last_reject_error: Option<Instant>,
    rejects_since_error: u32,
}

impl Queue {
    pub(crate) fn new(
        log: Logger,
        url: String,
        max_batches: usize,
        max_bytes: usize,
        max_age: Duration,
    ) -> Self {
        Self {
            log,
            url,
            max_batches,
            max_bytes,
            max_age,
            queue: VecDeque::new(),
            next_id: 0,
            last_failure: None,
            retry_after_until: None,
            disabled: false,
            failures_since_success: 0,
            first_failure: None,
            last_result: String::new(),
            last_drop_warn: None,
            drops_since_warn: 0,
            drops_this_outage: 0,
            last_reject_error: None,
            rejects_since_error: 0,
        }
    }

    /// Queue depth (every batch, an unsent oversize one included) and
    /// total bytes.
    pub(crate) fn counts(&self) -> (usize, usize) {
        (
            self.queue.len(),
            self.queue.iter().map(|b| b.body.len()).sum(),
        )
    }

    /// Discards batches older than the max age (tick step 2).
    pub(crate) fn expire(&mut self) {
        let now = Instant::now();
        while self
            .queue
            .front()
            .is_some_and(|b| now.duration_since(b.created) > self.max_age)
        {
            self.queue.pop_front();
            let minutes = (self.max_age.as_secs_f64() / 60.0).round();
            self.record_drop(&format!("batch older than {minutes} min"));
        }
    }

    /// The 30s floor and any `Retry-After` have both elapsed (step 3).
    pub(crate) fn send_allowed(&self) -> bool {
        let now = Instant::now();
        if self.last_failure.is_some_and(|f| now < f + RESEND_FLOOR) {
            return false;
        }
        self.retry_after_until.is_none_or(|u| now >= u)
    }

    /// Appends a window and evicts the oldest past the caps (step 4). An
    /// oversize batch is never counted or evicted; it is sent once.
    pub(crate) fn append(&mut self, body: Vec<u8>) {
        self.next_id += 1;
        let oversize = body.len() > self.max_bytes;
        self.queue.push_back(Batch {
            id: self.next_id,
            body: body.into(),
            created: Instant::now(),
            oversize,
        });
        loop {
            let (count, bytes) = self
                .queue
                .iter()
                .filter(|b| !b.oversize)
                .fold((0, 0), |(c, n), b| (c + 1, n + b.body.len()));
            if count <= self.max_batches && bytes <= self.max_bytes {
                return;
            }
            let Some(i) = self.queue.iter().position(|b| !b.oversize) else {
                return;
            };
            self.queue.remove(i);
            self.record_drop("retained queue full");
        }
    }

    /// The oldest batch.
    pub(crate) fn head(&self) -> Option<(u64, Arc<[u8]>)> {
        if self.disabled {
            return None;
        }
        self.queue.front().map(|b| (b.id, Arc::clone(&b.body)))
    }

    fn remove(&mut self, id: u64) -> Option<Batch> {
        let i = self.queue.iter().position(|b| b.id == id)?;
        self.queue.remove(i)
    }

    /// Removes the sent batch and logs recovery once per outage.
    pub(crate) fn on_success(&mut self, id: u64) {
        self.remove(id);
        if self.failures_since_success == 0 {
            return;
        }
        let secs = self
            .first_failure
            .map_or(0.0, |f| Instant::now().duration_since(f).as_secs_f64())
            .round();
        self.log.log(
            Level::Info,
            format!(
                "quonfig: Telemetry recovered: POST succeeded after {} failed attempt(s) over {secs}s; {} batch(es) were dropped.",
                self.failures_since_success, self.drops_this_outage
            ),
        );
        self.failures_since_success = 0;
        self.first_failure = None;
        self.drops_this_outage = 0;
        self.last_drop_warn = None;
        self.drops_since_warn = 0;
    }

    /// Keeps the batch (unless oversize), records the failure time and any
    /// `Retry-After`, and logs at DEBUG.
    pub(crate) fn on_retryable_failure(&mut self, id: u64, result: String, retry_after: &str) {
        let now = Instant::now();
        self.failures_since_success += 1;
        self.first_failure.get_or_insert(now);
        self.last_failure = Some(now);
        if let Some(wait) = parse_retry_after(retry_after, SystemTime::now()) {
            self.retry_after_until = Some(now + wait);
        }
        let next = self
            .retry_after_until
            .map_or(now + RESEND_FLOOR, |u| u.max(now + RESEND_FLOOR));
        let (count, bytes) = self.counts();
        self.log.log(
            Level::Debug,
            format!(
                "quonfig: Telemetry POST failed ({result}); {count} batch(es) / {bytes} bytes retained, next send in >= {}s",
                next.duration_since(now).as_secs_f64().ceil()
            ),
        );
        self.last_result = result;
        if self.queue.iter().any(|b| b.id == id && b.oversize) {
            self.remove(id);
            self.record_drop("batch larger than the byte cap");
        }
    }

    /// 401/403/404: one ERROR, drop the queue, telemetry off for good.
    pub(crate) fn disable(&mut self, status: u16) {
        let hint = if status == 404 {
            "wrong telemetry URL"
        } else {
            "the SDK key was rejected"
        };
        self.log.log(
            Level::Error,
            format!(
                "quonfig: Telemetry disabled for this process: {} answered {status} ({hint}). Flag evaluation is unaffected.",
                self.url
            ),
        );
        self.queue.clear();
        self.disabled = true;
    }

    /// Drops a batch the server rejected (other 4xx): ERROR at most once
    /// per 10 min, DEBUG otherwise. Not a failure: no floor.
    pub(crate) fn on_rejected(&mut self, id: u64, status: u16, snippet: &str) {
        let len = self.remove(id).map_or(0, |b| b.body.len());
        let now = Instant::now();
        if self
            .last_reject_error
            .is_none_or(|t| now.duration_since(t) >= DROP_WARN_INTERVAL)
        {
            let more = if self.rejects_since_error > 0 {
                format!(", {} more since the last report", self.rejects_since_error)
            } else {
                String::new()
            };
            self.log.log(
                Level::Error,
                format!(
                    "quonfig: Telemetry batch rejected with {status} and dropped ({len} bytes{more}): {snippet}. This is likely an SDK bug; please report it."
                ),
            );
            self.last_reject_error = Some(now);
            self.rejects_since_error = 0;
            return;
        }
        self.rejects_since_error += 1;
        self.log.log(
            Level::Debug,
            format!("quonfig: Telemetry batch rejected with {status} and dropped ({len} bytes)"),
        );
    }

    /// Drops any oversize batch still queued when a drain ends.
    pub(crate) fn drop_oversize(&mut self) {
        while let Some(i) = self.queue.iter().rposition(|b| b.oversize) {
            self.queue.remove(i);
            self.record_drop("batch larger than the byte cap");
        }
    }

    /// The P7 drop cadence: the first drop of an outage WARNs, later drops
    /// DEBUG, with a summary WARN at most once per 10 min.
    fn record_drop(&mut self, reason: &str) {
        let now = Instant::now();
        self.drops_since_warn += 1;
        self.drops_this_outage += 1;
        let last = if self.last_result.is_empty() {
            "none"
        } else {
            &self.last_result
        };
        let (count, bytes) = self.counts();
        match self.last_drop_warn {
            None => {
                self.log.log(
                    Level::Warn,
                    format!(
                        "quonfig: Telemetry is dropping data: {reason} (last POST result: {last}). {} batch(es) dropped so far; retained queue {count}/{} batches, {bytes} bytes. Flag evaluation is unaffected; further drops log at debug with a summary every 10 min.",
                        self.drops_this_outage, self.max_batches
                    ),
                );
                self.last_drop_warn = Some(now);
                self.drops_since_warn = 0;
            }
            Some(t) if now.duration_since(t) >= DROP_WARN_INTERVAL => {
                let minutes = (now.duration_since(t).as_secs_f64() / 60.0).round();
                self.log.log(
                    Level::Warn,
                    format!(
                        "quonfig: Telemetry still dropping data: {} batch(es) dropped in the last {minutes} min (last POST result: {last}); retained queue {count} batches, {bytes} bytes.",
                        self.drops_since_warn
                    ),
                );
                self.last_drop_warn = Some(now);
                self.drops_since_warn = 0;
            }
            Some(_) => self.log.log(
                Level::Debug,
                format!(
                    "quonfig: Telemetry dropped a batch: {reason}; {} since the last warning",
                    self.drops_since_warn
                ),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statuses_classify_per_p3() {
        for (s, c) in [
            (200, StatusClass::Ok),
            (204, StatusClass::Ok),
            (401, StatusClass::Auth),
            (403, StatusClass::Auth),
            (404, StatusClass::Auth),
            (408, StatusClass::Retryable),
            (429, StatusClass::Retryable),
            (503, StatusClass::Retryable),
            (400, StatusClass::Rejected),
            (413, StatusClass::Rejected),
            (422, StatusClass::Rejected),
            (302, StatusClass::Rejected),
        ] {
            assert_eq!(classify(s), c, "{s}");
        }
    }

    #[test]
    fn retry_after_forms_and_clamp() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(784_111_777); // 1994-11-06 08:49:37
        assert_eq!(
            parse_retry_after("120", now),
            Some(Duration::from_secs(120))
        );
        assert_eq!(parse_retry_after("3600", now), Some(RETRY_AFTER_CAP));
        assert_eq!(
            parse_retry_after("99999999999999999999999", now),
            Some(RETRY_AFTER_CAP)
        );
        assert_eq!(parse_retry_after("", now), None);
        assert_eq!(parse_retry_after("soon", now), None);
        assert_eq!(
            parse_retry_after("Sun, 06 Nov 1994 08:51:37 GMT", now),
            Some(Duration::from_secs(120))
        );
        assert_eq!(
            parse_retry_after("Sun, 06 Nov 1994 08:00:00 GMT", now),
            Some(Duration::ZERO)
        );
    }
}

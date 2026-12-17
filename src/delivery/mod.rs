//! Config delivery over HTTP (plan section 6.4): the per-leg fetch with its
//! own ETag slot and the hedged primary + secondary fetch, ported from
//! sdk-go `runtime_transport.go`. The fetch cycle that installs what the
//! legs return lives in [`cycle`], the init loop in [`init`].

pub(crate) mod cycle;
pub(crate) mod init;
pub(crate) mod poller;
pub(crate) mod sse;
pub(crate) mod supervisor;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

use crate::config::{ConfigEnvelope, decode_envelope};
use crate::sync::lock;
use crate::telemetry::transport::Logger;

/// How long the hedge waits for the primary before also firing the
/// secondary (Go `DefaultConfigFetchHedgeDelay`).
pub(crate) const DEFAULT_HEDGE_DELAY: Duration = Duration::from_secs(2);
/// The per-leg hard deadline (Go `DefaultConfigFetchHedgeAbort`).
pub(crate) const DEFAULT_HEDGE_ABORT: Duration = Duration::from_secs(6);
/// How much of a non-200 body is drained before the connection is let go.
const MAX_ERROR_BODY_BYTES: usize = 1024;
/// A 200 body over this is a failed leg (Go `maxConfigBodyBytes`).
pub(crate) const MAX_CONFIG_BODY_BYTES: usize = 16 * 1024 * 1024;

/// Why a leg failed. The text never carries URL userinfo, the SDK key or
/// the upstream body (Go qfg-9p4i.17.1 D4).
#[derive(Clone, Debug)]
pub(crate) struct LegError {
    /// The full message, e.g. `unexpected status 503 from http://host`.
    pub(crate) message: String,
    /// The leg ended on a deadline (the hedge abort or the init deadline).
    pub(crate) timed_out: bool,
}

/// A leg that answered 200 or 304.
#[derive(Debug)]
pub(crate) enum LegOk {
    /// 304: the held config is current.
    NotModified,
    /// A decoded, validated envelope and the ETag write it made, so the
    /// write can be undone if the guard drops it (Go `rollbackETag`).
    Envelope {
        envelope: ConfigEnvelope,
        prev_etag: String,
        stored_etag: String,
    },
}

/// One fired leg's outcome (Go `legResult`).
#[derive(Debug)]
pub(crate) struct LegResult {
    /// The leg: 0 is the primary, 1 the secondary.
    pub(crate) index: usize,
    /// The HTTP status, or 0 when no response came back.
    pub(crate) status: u16,
    pub(crate) outcome: Result<LegOk, LegError>,
}

/// The config-fetch side of delivery (Go `runtimeTransport`).
pub(crate) struct Transport {
    http: reqwest::Client,
    /// The API URLs, trailing slashes trimmed. Only legs 0 and 1 are used.
    pub(crate) base_urls: Vec<String>,
    auth: String,
    /// One ETag slot per leg: a 304 from one leg must not mask the other.
    etags: Mutex<Vec<String>>,
    /// Legs in an oversized-body episode (one WARN per episode).
    oversized: Mutex<Vec<bool>>,
    pub(crate) hedge_delay: Duration,
    pub(crate) hedge_abort: Duration,
    pub(crate) log: Logger,
}

impl std::fmt::Debug for Transport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let urls: Vec<String> = self.base_urls.iter().map(|u| redact_url(u)).collect();
        f.debug_struct("Transport")
            .field("base_urls", &urls)
            .finish_non_exhaustive()
    }
}

impl Transport {
    pub(crate) fn new(
        http: reqwest::Client,
        base_urls: &[String],
        sdk_key: &str,
        hedge_delay: Duration,
        hedge_abort: Duration,
        log: Logger,
    ) -> Self {
        let base_urls: Vec<String> = base_urls
            .iter()
            .map(|u| u.trim_end_matches('/').to_owned())
            .collect();
        let n = base_urls.len();
        Self {
            http,
            base_urls,
            auth: format!(
                "Basic {}",
                base64::engine::general_purpose::STANDARD.encode(format!("1:{sdk_key}"))
            ),
            etags: Mutex::new(vec![String::new(); n]),
            oversized: Mutex::new(vec![false; n]),
            hedge_delay,
            hedge_abort,
            log,
        }
    }

    /// Fires the primary and, if it has not settled within the hedge delay
    /// or fails fast, also the secondary, without cancelling the primary
    /// (Go `FetchConfigsHedged`). Every fired leg sends exactly one result,
    /// in arrival order; the channel closes once every fired leg settled.
    /// `deadline` (the init deadline) bounds every leg as well as the
    /// per-leg abort.
    pub(crate) fn fetch_hedged(
        self: &Arc<Self>,
        deadline: Option<Instant>,
    ) -> mpsc::UnboundedReceiver<LegResult> {
        let (tx, rx) = mpsc::unbounded_channel();
        let this = Arc::clone(self);
        tokio::spawn(async move {
            let (prim_tx, mut prim_rx) = oneshot::channel::<bool>();
            let (t, out) = (Arc::clone(&this), tx.clone());
            tokio::spawn(async move {
                let lr = t.fetch_leg(0, deadline).await;
                let _ = prim_tx.send(lr.outcome.is_err());
                let _ = out.send(lr);
            });
            if this.base_urls.len() < 2 {
                return;
            }
            let fire = tokio::select! {
                failed = &mut prim_rx => failed.unwrap_or(true),
                () = tokio::time::sleep(this.hedge_delay) => {
                    // Re-check: a primary that just won the race to the
                    // timer needs no hedge unless it failed.
                    prim_rx.try_recv().unwrap_or(true)
                }
            };
            if fire {
                let (t, out) = (Arc::clone(&this), tx.clone());
                tokio::spawn(async move {
                    let _ = out.send(t.fetch_leg(1, deadline).await);
                });
            }
        });
        rx
    }

    /// One leg, bounded by the hedge abort and `deadline`.
    async fn fetch_leg(&self, i: usize, deadline: Option<Instant>) -> LegResult {
        let mut until = Instant::now() + self.hedge_abort;
        if let Some(d) = deadline {
            until = until.min(d);
        }
        let mut status = 0;
        let outcome = match tokio::time::timeout_at(until, self.leg_inner(i, &mut status)).await {
            Ok(r) => r,
            Err(_) => Err(LegError {
                message: format!(
                    "fetching configs from {}: timed out",
                    redact_url(&self.base_urls[i])
                ),
                timed_out: true,
            }),
        };
        LegResult {
            index: i,
            status,
            outcome,
        }
    }

    async fn leg_inner(&self, i: usize, status_out: &mut u16) -> Result<LegOk, LegError> {
        let base = &self.base_urls[i];
        let fail = |message: String| LegError {
            message,
            timed_out: false,
        };
        let etag = lock(&self.etags)[i].clone();
        // URL userinfo would make reqwest add a second Authorization
        // header; the SDK key is the only credential (Go SetBasicAuth).
        let mut req = self
            .http
            .get(format!("{}/api/v2/configs", strip_userinfo(base)))
            .header("Authorization", &self.auth)
            .header("X-Quonfig-SDK-Version", crate::SDK_VERSION_HEADER)
            .header("Accept", "application/json");
        if !etag.is_empty() {
            req = req.header("If-None-Match", &etag);
        }
        let mut resp = req.send().await.map_err(|e| {
            fail(format!(
                "fetching configs from {}: {}",
                redact_url(base),
                error_chain(&e.without_url())
            ))
        })?;
        let status = resp.status().as_u16();
        *status_out = status;
        if status == 304 {
            return Ok(LegOk::NotModified);
        }
        if status != 200 {
            // The status only, never the body; drain a little so the
            // connection can be reused.
            let mut drained = 0;
            while drained < MAX_ERROR_BODY_BYTES {
                match resp.chunk().await {
                    Ok(Some(c)) => drained += c.len(),
                    _ => break,
                }
            }
            return Err(fail(format!(
                "unexpected status {status} from {}",
                redact_url(base)
            )));
        }
        if resp
            .content_length()
            .is_some_and(|n| n > MAX_CONFIG_BODY_BYTES as u64)
        {
            return Err(self.oversized_leg(i));
        }
        let mut body = Vec::new();
        loop {
            match resp.chunk().await {
                Ok(Some(c)) => {
                    if body.len() + c.len() > MAX_CONFIG_BODY_BYTES {
                        return Err(self.oversized_leg(i));
                    }
                    body.extend_from_slice(&c);
                }
                Ok(None) => break,
                Err(e) => {
                    return Err(fail(format!(
                        "reading response from {}: {}",
                        redact_url(base),
                        error_chain(&e.without_url())
                    )));
                }
            }
        }
        let new_etag = resp
            .headers()
            .get("ETag")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        // Decoding is CPU work: keep it off the runtime thread.
        let decoded = tokio::task::spawn_blocking(move || {
            let env = decode_envelope(&body).map_err(|e| format!("decoding response: {e}"))?;
            env.validate().map_err(|e| e.to_string())?;
            Ok::<_, String>(env)
        })
        .await
        .map_err(|e| fail(format!("decoding response: {e}")))?;
        let envelope = decoded.map_err(|e| {
            if e.starts_with("decoding") {
                fail(e)
            } else {
                // A 200 that is not an envelope fails the leg like a 5xx.
                fail(format!("invalid response from {}: {e}", redact_url(base)))
            }
        })?;
        lock(&self.oversized)[i] = false;
        // Store the ETag only now: a junk 200 must not pin itself.
        if !new_etag.is_empty() {
            lock(&self.etags)[i].clone_from(&new_etag);
        }
        Ok(LegOk::Envelope {
            envelope,
            prev_etag: etag,
            stored_etag: new_etag,
        })
    }

    fn oversized_leg(&self, i: usize) -> LegError {
        let first = !std::mem::replace(&mut lock(&self.oversized)[i], true);
        let url = redact_url(&self.base_urls[i]);
        let msg = format!(
            "quonfig: config response body exceeds the maximum size; treating the fetch as failed url={url:?} maxBytes={MAX_CONFIG_BODY_BYTES}"
        );
        self.log.log(
            if first {
                log::Level::Warn
            } else {
                log::Level::Debug
            },
            msg,
        );
        LegError {
            message: format!("config response from {url} exceeds {MAX_CONFIG_BODY_BYTES} bytes"),
            timed_out: false,
        }
    }

    /// Undoes the ETag write of a 200 the guard dropped, if the slot still
    /// holds it (Go `rollbackETag`; supervisor contract Test 11).
    pub(crate) fn rollback_etag(&self, i: usize, prev: &str, stored: &str) {
        if stored.is_empty() {
            return;
        }
        let mut etags = lock(&self.etags);
        if let Some(slot) = etags.get_mut(i) {
            if slot == stored {
                prev.clone_into(slot);
            }
        }
    }

    /// The configured legs, for the auth-rejected lines (Go
    /// `configuredLegsPhrase`).
    pub(crate) fn legs_phrase(&self) -> String {
        match self.base_urls.len() {
            1 => "primary".into(),
            2 => "primary and secondary".into(),
            n => format!("all {n} delivery legs"),
        }
    }
}

/// An error and its sources, joined with ": ".
pub(crate) fn error_chain(e: &dyn std::error::Error) -> String {
    let mut s = e.to_string();
    let mut cur = e.source();
    while let Some(c) = cur {
        let t = c.to_string();
        if !s.ends_with(&t) {
            s.push_str(": ");
            s.push_str(&t);
        }
        cur = c.source();
    }
    s
}

/// The auth class of the auth-failure rule R1: 401, 403, 404, 410.
pub(crate) fn is_auth_class(status: u16) -> bool {
    matches!(status, 401 | 403 | 404 | 410)
}

/// Drops `user:pass@` from a URL so it is safe in errors and logs. Input
/// that does not parse is redacted textually (Go `redactURL`).
pub(crate) fn redact_url(raw: &str) -> String {
    match reqwest::Url::parse(raw) {
        Ok(mut u) => {
            if u.username().is_empty() && u.password().is_none() {
                return raw.to_owned();
            }
            let _ = u.set_username("");
            let _ = u.set_password(None);
            let s = u.to_string();
            // Url adds a "/" path to a bare origin; keep the input's form.
            if !raw[raw.find("://").map_or(0, |i| i + 3)..].contains('/') {
                s.trim_end_matches('/').to_owned()
            } else {
                s
            }
        }
        Err(_) => strip_userinfo(raw),
    }
}

/// Removes `user[:pass]@` from the authority without parsing.
pub(crate) fn strip_userinfo(raw: &str) -> String {
    let Some(start) = raw.find("://").map(|i| i + 3) else {
        return raw.to_owned();
    };
    let end = raw[start..]
        .find(['/', '?', '#'])
        .map_or(raw.len(), |i| start + i);
    match raw[start..end].rfind('@') {
        Some(at) => format!("{}{}", &raw[..start], &raw[start + at + 1..]),
        None => raw.to_owned(),
    }
}

/// `host[:port]` of a base URL, or the redacted input when it does not
/// parse (Go `hostOf`).
pub(crate) fn host_of(raw: &str) -> String {
    if let Ok(u) = reqwest::Url::parse(raw) {
        if let Some(h) = u.host_str() {
            return match u.port() {
                Some(p) => format!("{h}:{p}"),
                None => h.to_owned(),
            };
        }
    }
    redact_url(raw)
}

#[cfg(test)]
mod auth_failed_tests;
#[cfg(test)]
mod poller_client_tests;
#[cfg(test)]
mod sse_client_tests;
#[cfg(test)]
mod tests;

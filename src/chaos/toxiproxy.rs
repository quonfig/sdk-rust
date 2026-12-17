//! The toxiproxy admin client and the translation of a scenario's inject
//! aliases into toxiproxy operations, ported from sdk-go
//! `chaos_helpers_test.go` (`toxiproxyClient`, `applyInject`,
//! `clearInject`).
//!
//! The admin API is plain JSON over HTTP on a local port, so the client is a
//! few lines of HTTP/1.0 over a `TcpStream` (one request per connection, no
//! chunked bodies) rather than a second HTTP stack in the test build.

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

use serde_json::{Map, Value, json};

use super::scenario::Inject;

/// The seeded proxy the SDK's SSE stream goes through.
pub(crate) const SSE_PROXY: &str = "sse";
/// The seeded proxy the SDK's HTTP config fetches go through.
pub(crate) const HTTP_PROXY: &str = "http";
/// The seeded proxy the failover and ordering rigs use as the secondary
/// HTTP leg.
pub(crate) const SECONDARY_PROXY: &str = "secondary";

/// The admin API timeout for one request (Go's `http.Client` timeout).
const TIMEOUT: Duration = Duration::from_secs(5);

/// One change the rig makes to toxiproxy.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum ToxOp {
    AddToxic {
        proxy: String,
        name: String,
        kind: String,
        stream: String,
        toxicity: Option<f64>,
        attributes: Map<String, Value>,
    },
    RemoveToxic {
        proxy: String,
        name: String,
    },
    SetEnabled {
        proxy: String,
        enabled: bool,
    },
}

/// What a later `clear:` of the same inject name undoes (Go
/// `injectionState`): a toxic to remove and proxies to re-enable.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct InjectionState {
    pub(crate) proxy: String,
    pub(crate) toxic: String,
    pub(crate) enable: Vec<String>,
}

fn attrs(pairs: &[(&str, u64)]) -> Map<String, Value> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), json!(v)))
        .collect()
}

fn add_toxic(proxy: &str, name: &str, kind: &str, a: Map<String, Value>) -> ToxOp {
    ToxOp::AddToxic {
        proxy: proxy.to_owned(),
        name: name.to_owned(),
        kind: kind.to_owned(),
        stream: "downstream".to_owned(),
        toxicity: None,
        attributes: a,
    }
}

fn disable(proxy: &str) -> ToxOp {
    ToxOp::SetEnabled {
        proxy: proxy.to_owned(),
        enabled: false,
    }
}

/// Translates one inject into toxiproxy operations and the state a later
/// `clear:` undoes. `Err` for a shape the rig cannot apply; the event
/// validation rejects or SKIPs those before a scenario starts, so reaching
/// one here is a rig bug.
pub(crate) fn plan_inject(inj: &Inject) -> Result<(Vec<ToxOp>, InjectionState), String> {
    let name = if inj.name.is_empty() {
        "anon"
    } else {
        inj.name.as_str()
    };
    let toxic = |proxy: &str, kind: &str, a: Map<String, Value>| {
        Ok((
            vec![add_toxic(proxy, name, kind, a)],
            InjectionState {
                proxy: proxy.to_owned(),
                toxic: name.to_owned(),
                enable: Vec::new(),
            },
        ))
    };
    let down = |proxies: &[&str]| {
        Ok((
            proxies.iter().map(|p| disable(p)).collect(),
            InjectionState {
                enable: proxies.iter().map(|p| (*p).to_owned()).collect(),
                ..InjectionState::default()
            },
        ))
    };
    if let Some(ms) = inj.sse_silent_stall_after_ms {
        // A timeout toxic with timeout=0 lets no data through and keeps the
        // connection open until it is removed: the silent stall.
        return toxic(SSE_PROXY, "timeout", attrs(&[("timeout", ms)]));
    }
    if let Some(ms) = inj.sse_latency_ms {
        return toxic(SSE_PROXY, "latency", attrs(&[("latency", ms)]));
    }
    if let Some(kbps) = inj.sse_bandwidth_kbps {
        return toxic(SSE_PROXY, "bandwidth", attrs(&[("rate", kbps)]));
    }
    if inj.sse_down_ms.is_some() {
        return down(&[SSE_PROXY]);
    }
    if inj.both_down_ms.is_some() {
        return down(&[SSE_PROXY, HTTP_PROXY]);
    }
    if inj.sse_half_open_after_bytes.is_some() {
        // Toxiproxy is TCP-only and cannot answer 200 then close after N
        // bytes; its limit_data toxic trips only on the next upstream byte,
        // the 30s heartbeat. The closest TCP-only analog (sdk-go,
        // qfg-47c2.29) disables the proxy until the matching clear: open
        // streams drop and reconnects are refused.
        return down(&[SSE_PROXY]);
    }
    if let (false, Some(t)) = (inj.proxy.is_empty(), &inj.toxic) {
        let stream = if t.stream.is_empty() {
            "downstream"
        } else {
            t.stream.as_str()
        };
        return Ok((
            vec![ToxOp::AddToxic {
                proxy: inj.proxy.clone(),
                name: name.to_owned(),
                kind: t.kind.clone(),
                stream: stream.to_owned(),
                toxicity: t.toxicity,
                attributes: t.attributes.clone().into_iter().collect(),
            }],
            InjectionState {
                proxy: inj.proxy.clone(),
                toxic: name.to_owned(),
                enable: Vec::new(),
            },
        ));
    }
    Err(format!(
        "inject: shape {inj:?} cannot be applied by this rig"
    ))
}

/// One self-restoring fault of the failover and ordering rigs: the
/// operations that apply it, and those that undo it `restore_after` later.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct FailoverPlan {
    pub(crate) apply: Vec<ToxOp>,
    pub(crate) restore: Vec<ToxOp>,
    pub(crate) restore_after: Duration,
}

/// Translates a failover-rig inject alias into a self-restoring fault on
/// the primary HTTP leg (or the SSE leg), as sdk-go `applyFailoverInject`.
/// Each alias carries its own duration, so the rig needs no `clear`
/// events. `Err` for any other shape: `validate_failover_events` rejects
/// those before a scenario starts, so reaching one here is a rig bug.
pub(crate) fn plan_failover_inject(inj: &Inject) -> Result<FailoverPlan, String> {
    let name = if inj.name.is_empty() {
        "primary_fault"
    } else {
        inj.name.as_str()
    };
    let toggle = |proxy: &str, ms: u64| FailoverPlan {
        apply: vec![disable(proxy)],
        restore: vec![ToxOp::SetEnabled {
            proxy: proxy.to_owned(),
            enabled: true,
        }],
        restore_after: Duration::from_millis(ms),
    };
    let toxic = |kind: &str, attr: &str, ms: u64| FailoverPlan {
        apply: vec![add_toxic(HTTP_PROXY, name, kind, attrs(&[(attr, ms)]))],
        restore: vec![ToxOp::RemoveToxic {
            proxy: HTTP_PROXY.to_owned(),
            name: name.to_owned(),
        }],
        restore_after: Duration::from_millis(ms),
    };
    if let Some(ms) = inj.primary_refused_ms {
        // A disabled proxy refuses connections on its listen port.
        return Ok(toggle(HTTP_PROXY, ms));
    }
    if let Some(ms) = inj.primary_hang_ms {
        // A timeout toxic accepts the connection but never answers: the
        // hang that starves the secondary without a per-leg deadline.
        return Ok(toxic("timeout", "timeout", ms));
    }
    if let Some(ms) = inj.primary_latency_ms {
        return Ok(toxic("latency", "latency", ms));
    }
    if let Some(ms) = inj.sse_down_ms {
        // f05: the SSE leg goes down while both HTTP legs stay up.
        return Ok(toggle(SSE_PROXY, ms));
    }
    Err(format!(
        "failover inject: shape {inj:?} cannot be applied by this rig"
    ))
}

/// The operations that undo one inject (Go `clearInject`).
pub(crate) fn plan_clear(st: &InjectionState) -> Vec<ToxOp> {
    let mut ops = Vec::new();
    if !st.toxic.is_empty() {
        ops.push(ToxOp::RemoveToxic {
            proxy: st.proxy.clone(),
            name: st.toxic.clone(),
        });
    }
    ops.extend(st.enable.iter().map(|p| ToxOp::SetEnabled {
        proxy: p.clone(),
        enabled: true,
    }));
    ops
}

/// The toxiproxy admin API client.
#[derive(Clone, Debug)]
pub(crate) struct Toxiproxy {
    /// `host:port` of the admin API.
    addr: String,
}

impl Toxiproxy {
    /// `base` is the admin URL, e.g. `http://127.0.0.1:8474`.
    pub(crate) fn new(base: &str) -> Self {
        let addr = base
            .trim_start_matches("http://")
            .trim_end_matches('/')
            .to_owned();
        Self { addr }
    }

    /// One request; the status and the body.
    fn call(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
    ) -> Result<(u16, String), String> {
        let what = format!("toxiproxy {method} {path}");
        let sock = self
            .addr
            .to_socket_addrs()
            .map_err(|e| format!("{what}: resolve {}: {e}", self.addr))?
            .next()
            .ok_or_else(|| format!("{what}: {} resolves to nothing", self.addr))?;
        let mut conn =
            TcpStream::connect_timeout(&sock, TIMEOUT).map_err(|e| format!("{what}: {e}"))?;
        conn.set_read_timeout(Some(TIMEOUT))
            .map_err(|e| format!("{what}: {e}"))?;
        conn.set_write_timeout(Some(TIMEOUT))
            .map_err(|e| format!("{what}: {e}"))?;
        let payload = body.map(Value::to_string).unwrap_or_default();
        let mut req = format!("{method} {path} HTTP/1.0\r\nHost: {}\r\n", self.addr);
        if body.is_some() {
            req.push_str("Content-Type: application/json\r\n");
        }
        req.push_str(&format!(
            "Content-Length: {}\r\n\r\n{payload}",
            payload.len()
        ));
        conn.write_all(req.as_bytes())
            .map_err(|e| format!("{what}: {e}"))?;
        let mut raw = Vec::new();
        conn.read_to_end(&mut raw)
            .map_err(|e| format!("{what}: {e}"))?;
        let text = String::from_utf8_lossy(&raw);
        let (head, rest) = text
            .split_once("\r\n\r\n")
            .ok_or_else(|| format!("{what}: malformed response {text:?}"))?;
        let status = head
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| format!("{what}: malformed status line in {head:?}"))?;
        Ok((status, rest.to_owned()))
    }

    /// `call`, failing on a non-2xx status.
    fn call_ok(&self, method: &str, path: &str, body: Option<&Value>) -> Result<String, String> {
        let (status, out) = self.call(method, path, body)?;
        if status / 100 != 2 {
            return Err(format!("toxiproxy {method} {path}: {status} — {out}"));
        }
        Ok(out)
    }

    /// Fails when the admin API does not answer `/version` with 200.
    pub(crate) fn ping(&self) -> Result<(), String> {
        let (status, _) = self.call("GET", "/version", None)?;
        if status != 200 {
            return Err(format!("toxiproxy /version: {status}"));
        }
        Ok(())
    }

    /// Recreates the named proxy (deleting any existing one) from `listen`
    /// to `upstream`, enabled.
    pub(crate) fn upsert_proxy(
        &self,
        name: &str,
        listen: &str,
        upstream: &str,
    ) -> Result<(), String> {
        // A missing proxy answers 404; either way it is gone.
        let _ = self.call("DELETE", &format!("/proxies/{name}"), None)?;
        let body = json!({"name": name, "listen": listen, "upstream": upstream, "enabled": true});
        self.call_ok("POST", "/proxies", Some(&body)).map(drop)
    }

    /// Removes every toxic on `proxy`; a missing proxy has none.
    pub(crate) fn clear_toxics(&self, proxy: &str) -> Result<(), String> {
        let path = format!("/proxies/{proxy}/toxics");
        let (status, body) = self.call("GET", &path, None)?;
        if status == 404 {
            return Ok(());
        }
        if status / 100 != 2 {
            return Err(format!("toxiproxy GET {path}: {status} — {body}"));
        }
        let toxics: Vec<Value> =
            serde_json::from_str(&body).map_err(|e| format!("decode toxics on {proxy}: {e}"))?;
        for t in toxics {
            if let Some(name) = t
                .get("name")
                .and_then(Value::as_str)
                .filter(|n| !n.is_empty())
            {
                self.remove_toxic(proxy, name)?;
            }
        }
        Ok(())
    }

    pub(crate) fn set_enabled(&self, proxy: &str, enabled: bool) -> Result<(), String> {
        self.call_ok(
            "POST",
            &format!("/proxies/{proxy}"),
            Some(&json!({"enabled": enabled})),
        )
        .map(drop)
    }

    pub(crate) fn remove_toxic(&self, proxy: &str, name: &str) -> Result<(), String> {
        let path = format!("/proxies/{proxy}/toxics/{name}");
        let (status, body) = self.call("DELETE", &path, None)?;
        if status != 204 && status != 404 && status / 100 != 2 {
            return Err(format!("toxiproxy DELETE {path}: {status} — {body}"));
        }
        Ok(())
    }

    /// Performs one operation.
    pub(crate) fn apply(&self, op: &ToxOp) -> Result<(), String> {
        match op {
            ToxOp::AddToxic {
                proxy,
                name,
                kind,
                stream,
                toxicity,
                attributes,
            } => {
                let mut body = json!({
                    "name": name,
                    "type": kind,
                    "stream": stream,
                    "attributes": attributes,
                });
                if let Some(t) = toxicity {
                    body["toxicity"] = json!(t);
                }
                self.call_ok("POST", &format!("/proxies/{proxy}/toxics"), Some(&body))
                    .map(drop)
            }
            ToxOp::RemoveToxic { proxy, name } => self.remove_toxic(proxy, name),
            ToxOp::SetEnabled { proxy, enabled } => self.set_enabled(proxy, *enabled),
        }
    }
}

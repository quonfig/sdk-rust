//! SSE worker tests, ported from sdk-go: `sse_first_frame_test.go`
//! (frame classification, backoff reset), `sse_oversized_event_test.go`,
//! `sse_header_timeout_test.go`, `sse_state_order_test.go`,
//! `sse_auth_warn_test.go`, `stream_url_test.go` and the worker rows of
//! `sse_client_test.go`, plus supervisor contract Test 10.2. Real time
//! against local stub servers.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use log::Level;

use super::*;
use crate::runtime::{RuntimeOptions, SdkRuntime};
use crate::sync::lock;
use crate::test_stub::{HttpStub, StubReply, StubStream};

type Logs = Arc<Mutex<Vec<(Level, String)>>>;

pub(crate) fn envelope_json(generation: i64, value: &str) -> String {
    format!(
        r#"{{"configs":[{{"key":"ff.value","type":"config","valueType":"string","default":{{"rules":[{{"criteria":[{{"operator":"ALWAYS_TRUE"}}],"value":{{"type":"string","value":"{value}"}}}}]}}}}],"meta":{{"version":"gen-{generation}","environment":"Production","generation":{generation}}}}}"#
    )
}

fn runtime() -> SdkRuntime {
    SdkRuntime::start(RuntimeOptions::default()).expect("runtime")
}

fn noop_sink() -> EnvelopeSink {
    Arc::new(|_| {})
}

fn config(url: &str, sink: EnvelopeSink) -> SseConfig {
    SseConfig::new(
        url.to_owned(),
        "test-key".into(),
        crate::http::sse_client().expect("sse client"),
        sink,
    )
}

fn capture(c: &mut SseConfig) -> Logs {
    let logs: Logs = Arc::default();
    c.log.capture = Some(Arc::clone(&logs));
    logs
}

fn edges_into(c: &mut SseConfig) -> Arc<Mutex<Vec<bool>>> {
    let edges: Arc<Mutex<Vec<bool>>> = Arc::default();
    let e = Arc::clone(&edges);
    c.on_state = Some(Arc::new(move |v| lock(&e).push(v)));
    edges
}

fn poll_until(within: Duration, f: impl Fn() -> bool) -> bool {
    let until = Instant::now() + within;
    while Instant::now() < until {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    f()
}

fn warn_lines(logs: &Logs, needle: &str) -> usize {
    lock(logs)
        .iter()
        .filter(|(l, m)| *l == Level::Warn && m.contains(needle))
        .count()
}

/// Feeds `stream` through a worker's parser and frame handling, as one
/// connection: whether a frame was seen, and the state edges reported.
fn classify(stream: &[u8]) -> (bool, Vec<bool>) {
    let rt = runtime();
    let (tx, rx) = std::sync::mpsc::channel();
    let stream = stream.to_vec();
    let handle = rt.handle().clone();
    rt.handle().spawn(async move {
        let mut c = config("http://127.0.0.1:1", noop_sink());
        let edges = edges_into(&mut c);
        let mut w = Worker::new(c, &handle);
        let mut p = Parser::default();
        let ok = p.feed(&stream).is_ok();
        assert!(ok, "feed failed");
        for b in std::mem::take(&mut p.blocks) {
            w.block(b).await;
        }
        let got = lock(&edges).clone();
        let _ = tx.send((w.frame_seen, got));
    });
    rx.recv_timeout(Duration::from_secs(10)).expect("classify")
}

// --- sse_first_frame_test.go: frame classification ----------------------

#[test]
fn first_frame_classification() {
    let env = format!("data: {}\n\n", envelope_json(2, "v2"));
    let cases: Vec<(&str, String, bool)> = vec![
        ("empty body (headers only)", String::new(), false),
        ("keepalive cut off by EOF", ": keepalive\n".into(), false),
        ("complete keepalive", ": keepalive\n\n".into(), true),
        ("malformed data block", "data: {not json\n\n".into(), false),
        (
            "non-envelope JSON",
            "data: {\"hello\":\"world\"}\n\n".into(),
            false,
        ),
        (
            "envelope cut off by EOF",
            format!("data: {}\n", envelope_json(2, "v2")),
            false,
        ),
        ("id-only block", "id: gen-2\n\n".into(), false),
        ("bare blank line", "\n".into(), false),
        ("valid envelope", env.clone(), true),
        (
            "garbage then keepalive",
            "data: nope\n\n: keepalive\n\n".into(),
            true,
        ),
        // Plan 6.2 / contract: a comment plus any field is not a keepalive.
        (
            "mixed comment plus id field block",
            ": keepalive\nid: gen-2\n\n".into(),
            false,
        ),
        (
            "mixed comment plus event field block",
            "event: ping\n: keepalive\n\n".into(),
            false,
        ),
        ("CRLF keepalive", ": keepalive\r\n\r\n".into(), true),
        (
            "bare CR does not end a line",
            ": keepalive\r\r".into(),
            false,
        ),
        (
            "data without the space",
            format!("data:{}\n\n", envelope_json(2, "v2")),
            true,
        ),
        (
            "envelope split over two data lines",
            {
                let j = envelope_json(2, "v2");
                let (a, b) = j.split_at(j.find("\"meta\"").unwrap());
                format!("id: gen-2\ndata: {a}\ndata: {b}\n\n")
            },
            true,
        ),
    ];
    for (name, stream, want) in cases {
        let (seen, edges) = classify(stream.as_bytes());
        assert_eq!(seen, want, "{name}: frame seen");
        let want_edges: Vec<bool> = if want { vec![true] } else { vec![] };
        assert_eq!(edges, want_edges, "{name}: edges");
    }
}

#[test]
fn parser_caps_a_line_before_reading_all_of_it() {
    let mut p = Parser::default();
    let chunk = vec![b'x'; 1024 * 1024];
    let mut fed = 0;
    let mut failed = false;
    // 8 MiB with no newline (contract Test 10.2): fails near the cap.
    for _ in 0..8 {
        if p.feed(&chunk).is_err() {
            failed = true;
            break;
        }
        fed += chunk.len();
    }
    assert!(failed, "an 8 MiB line was accepted");
    assert!(fed < SSE_MAX_LINE, "fed {fed} bytes before failing");
    assert!(p.line.len() <= SSE_MAX_LINE);
}

#[test]
fn parser_caps_joined_data() {
    let mut p = Parser::default();
    let line = format!("data: {}\n", "y".repeat(1024 * 1024));
    let mut failed = false;
    for _ in 0..5 {
        if p.feed(line.as_bytes()).is_err() {
            failed = true;
            break;
        }
    }
    assert!(
        failed,
        "five 1 MiB data lines joined past 4 MiB were accepted"
    );
}

#[test]
fn parser_accepts_an_event_under_the_cap_across_chunks() {
    let mut p = Parser::default();
    let big = format!("data: {}\n\n", "z".repeat(3 * 1024 * 1024));
    for c in big.as_bytes().chunks(16 * 1024) {
        p.feed(c).expect("under the cap");
    }
    assert_eq!(p.blocks.len(), 1);
}

// --- stream_url_test.go ---------------------------------------------------

#[test]
fn derive_stream_url_table() {
    let ok = [
        (
            "https://primary.quonfig.com",
            "https://stream.primary.quonfig.com",
        ),
        ("http://localhost:8080", "http://stream.localhost:8080"),
        (
            "https://api-delivery.localhost",
            "https://stream.api-delivery.localhost",
        ),
        (
            "https://primary.quonfig.com/prefix",
            "https://stream.primary.quonfig.com/prefix",
        ),
        (
            "http://primary.quonfig.com",
            "http://stream.primary.quonfig.com",
        ),
        (
            "https://u:p@primary.quonfig.com:8443/x?q=1",
            "https://u:p@stream.primary.quonfig.com:8443/x?q=1",
        ),
    ];
    for (input, want) in ok {
        assert_eq!(derive_stream_url(input).as_deref(), Ok(want), "{input}");
    }
    for bad in ["", "primary.quonfig.com"] {
        assert!(derive_stream_url(bad).is_err(), "{bad:?} derived");
    }
    assert_eq!(
        stream_url_for("https://primary.quonfig.com/"),
        "https://stream.primary.quonfig.com/api/v2/sse/config"
    );
    // A base that does not derive falls back to itself (Go).
    assert_eq!(stream_url_for("nonsense"), "nonsense/api/v2/sse/config");
}

// --- sse_client_test.go: transport defaults --------------------------------

#[test]
fn sse_tls_offers_only_http_1_1() {
    let c = crate::http::sse_tls_config().expect("tls config");
    assert_eq!(c.alpn_protocols, vec![b"http/1.1".to_vec()]);
}

#[test]
fn default_timeouts_and_backoff() {
    let c = config("http://x", noop_sink());
    assert_eq!(c.read_timeout, Duration::from_secs(90));
    assert_eq!(c.header_timeout, Duration::from_secs(90));
    assert_eq!(c.initial_delay, Duration::from_millis(500));
    assert_eq!(c.max_delay, Duration::from_secs(30));
}

// --- sse_first_frame_test.go: TestSupervisor_BackoffResetRequiresFirstFrame

#[test]
fn backoff_reset_requires_first_frame() {
    let conns = Arc::new(AtomicUsize::new(0));
    let n = Arc::clone(&conns);
    let srv = HttpStub::start(move |_| match n.fetch_add(1, Ordering::SeqCst) + 1 {
        1 | 3 => StubReply::status(503),
        2 => StubReply::stream(|s: &mut StubStream| {
            s.write(format!("data: {}\n\n", envelope_json(1, "v")).as_bytes());
        }),
        // 200 + headers, then close with no frame.
        4 => StubReply::stream(|_| {}),
        _ => StubReply::stream(|s: &mut StubStream| s.hold()),
    });
    let rt = runtime();
    let mut c = config(srv.url(), noop_sink());
    let sleeps: Arc<Mutex<Vec<Duration>>> = Arc::default();
    let s = Arc::clone(&sleeps);
    c.wait = WaitHook::default().mapped(Arc::new(move |_, d| {
        lock(&s).push(d);
        Duration::from_millis(1)
    }));
    let h = start(c, rt.handle());
    assert!(
        poll_until(Duration::from_secs(5), || conns.load(Ordering::SeqCst) >= 5),
        "never reached the fifth attempt"
    );
    h.stop();
    let got = lock(&sleeps).clone();
    assert!(got.len() >= 4, "sleeps {got:?}");
    // Bases: 500ms (fail), 500ms (reset by the frame), 500ms (fail), 1s:
    // the frameless 200 must not reset. Sleeps are in [base/2, base].
    assert!(
        got[1] <= Duration::from_millis(500),
        "after a frame: {got:?}"
    );
    assert!(
        got[3] >= Duration::from_millis(500),
        "after a frameless 200: {got:?}"
    );
}

// --- sse_oversized_event_test.go + contract Test 10 ----------------------

#[test]
fn oversized_event_is_a_failed_attempt_and_warns_once() {
    let huge = "x".repeat(SSE_MAX_LINE + 1);
    let srv = HttpStub::start(move |_| {
        let body = format!("id: g2\ndata: {{\"configs\":[],\"pad\":\"{huge}\"}}\n\n");
        StubReply::stream(move |s: &mut StubStream| {
            s.write(body.as_bytes());
            s.hold();
        })
    });
    let rt = runtime();
    let mut c = config(srv.url(), noop_sink());
    let logs = capture(&mut c);
    let edges = edges_into(&mut c);
    let sleeps: Arc<Mutex<Vec<Duration>>> = Arc::default();
    let s = Arc::clone(&sleeps);
    c.wait = WaitHook::default().mapped(Arc::new(move |_, d| {
        lock(&s).push(d);
        Duration::from_millis(1)
    }));
    let h = start(c, rt.handle());
    assert!(
        poll_until(Duration::from_secs(10), || srv.hits() >= 3),
        "fewer than 3 connects"
    );
    h.stop();
    assert!(lock(&edges).iter().all(|e| !e), "reported connected");
    let got = lock(&sleeps).clone();
    assert!(
        got.len() >= 2 && got[1] >= Duration::from_millis(500),
        "{got:?}"
    );
    assert_eq!(warn_lines(&logs, "4194304"), 1, "{:?}", lock(&logs));
}

#[test]
fn oversized_line_without_newline_is_retried_with_backoff() {
    // Contract Test 10.2: `data: ` and 8 MiB with no newline.
    let srv = HttpStub::start(|_| {
        StubReply::stream(|s: &mut StubStream| {
            s.write(b"data: ");
            let mb = vec![b'q'; 1024 * 1024];
            for _ in 0..8 {
                if !s.write(&mb) {
                    return;
                }
            }
            s.hold();
        })
    });
    let rt = runtime();
    let mut c = config(srv.url(), noop_sink());
    let edges = edges_into(&mut c);
    let sleeps: Arc<Mutex<Vec<Duration>>> = Arc::default();
    let s = Arc::clone(&sleeps);
    c.wait = WaitHook::default().mapped(Arc::new(move |_, d| {
        lock(&s).push(d);
        Duration::from_millis(1)
    }));
    let h = start(c, rt.handle());
    assert!(
        poll_until(Duration::from_secs(10), || srv.hits() >= 3),
        "the connection did not end and retry"
    );
    h.stop();
    assert!(lock(&edges).iter().all(|e| !e));
    let got = lock(&sleeps).clone();
    assert!(got[1] >= Duration::from_millis(500), "no backoff: {got:?}");
}

#[test]
fn oversized_event_then_normal_event_reconnects() {
    let conns = Arc::new(AtomicUsize::new(0));
    let n = Arc::clone(&conns);
    let huge = "x".repeat(5 * 1024 * 1024);
    let srv = HttpStub::start(move |_| {
        let first = n.fetch_add(1, Ordering::SeqCst) == 0;
        let body = if first {
            format!("id: gen-2\ndata: {{\"pad\":\"{huge}\"}}\n\n")
        } else {
            format!("data: {}\n\n", envelope_json(3, "v"))
        };
        StubReply::stream(move |s: &mut StubStream| {
            s.write(body.as_bytes());
            s.hold();
        })
    });
    let rt = runtime();
    let got: Arc<Mutex<Vec<String>>> = Arc::default();
    let g = Arc::clone(&got);
    let mut c = config(
        srv.url(),
        Arc::new(move |e: ConfigEnvelope| lock(&g).push(e.meta.version)),
    );
    c.initial_delay = Duration::from_millis(10);
    let edges = edges_into(&mut c);
    let h = start(c, rt.handle());
    assert!(
        poll_until(Duration::from_secs(5), || !lock(&got).is_empty()),
        "no envelope after the oversized event"
    );
    assert_eq!(lock(&got)[0], "gen-3");
    assert!(poll_until(Duration::from_secs(1), || lock(&edges)
        .last()
        .copied()
        == Some(true)));
    h.stop();
}

// --- sse_header_timeout_test.go -----------------------------------------

#[test]
fn reconnects_when_peer_never_sends_headers() {
    let ln = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = ln.local_addr().unwrap();
    let accepts = Arc::new(AtomicUsize::new(0));
    let a = Arc::clone(&accepts);
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for conn in ln.incoming() {
            let Ok(conn) = conn else { return };
            a.fetch_add(1, Ordering::SeqCst);
            held.push(conn); // never answer
        }
    });
    let rt = runtime();
    let mut c = config(&format!("http://{addr}/sse"), noop_sink());
    c.header_timeout = Duration::from_millis(200);
    c.initial_delay = Duration::from_millis(10);
    c.max_delay = Duration::from_millis(20);
    let h = start(c, rt.handle());
    assert!(
        poll_until(Duration::from_secs(2), || accepts.load(Ordering::SeqCst)
            >= 2),
        "never gave up on a peer that sends no headers"
    );
    h.stop();
}

#[test]
fn connects_when_headers_arrive_after_the_read_timeout() {
    let read_timeout = Duration::from_millis(200);
    let srv = HttpStub::start(move |_| {
        StubReply::stream(move |s: &mut StubStream| {
            while s.sleep(read_timeout / 4) {
                if !s.write(b":\n\n") {
                    return;
                }
            }
        })
        .delayed(read_timeout * 2)
    });
    let rt = runtime();
    let mut c = config(srv.url(), noop_sink());
    c.read_timeout = read_timeout;
    c.initial_delay = Duration::from_millis(10);
    c.max_delay = Duration::from_millis(20);
    let edges = edges_into(&mut c);
    let h = start(c, rt.handle());
    assert!(
        poll_until(Duration::from_secs(3), || lock(&edges).contains(&true)),
        "headers after the read timeout never connected"
    );
    h.stop();
}

// --- sse_client_test.go: read watchdog ----------------------------------

#[test]
fn read_timeout_drops_a_stalled_connection() {
    let srv = HttpStub::start(|_| {
        StubReply::stream(|s: &mut StubStream| {
            s.write(b": keepalive\n\n");
            s.hold(); // then silence
        })
    });
    let rt = runtime();
    let mut c = config(srv.url(), noop_sink());
    c.read_timeout = Duration::from_millis(150);
    c.initial_delay = Duration::from_millis(10);
    let h = start(c, rt.handle());
    assert!(
        poll_until(Duration::from_secs(3), || srv.hits() >= 2),
        "a stalled stream was never dropped"
    );
    h.stop();
}

#[test]
fn steady_keepalives_keep_the_connection() {
    let srv = HttpStub::start(|_| {
        StubReply::stream(|s: &mut StubStream| {
            while s.sleep(Duration::from_millis(40)) {
                if !s.write(b": keepalive\n\n") {
                    return;
                }
            }
        })
    });
    let rt = runtime();
    let mut c = config(srv.url(), noop_sink());
    c.read_timeout = Duration::from_millis(200);
    let h = start(c, rt.handle());
    std::thread::sleep(Duration::from_millis(800));
    h.stop();
    assert_eq!(srv.hits(), 1, "keepalives inside the watchdog reconnected");
}

// --- sse_state_order_test.go ----------------------------------------------

#[test]
fn delivers_state_edges_in_order_to_a_slow_observer() {
    let conns = Arc::new(AtomicUsize::new(0));
    let n = Arc::clone(&conns);
    let srv = HttpStub::start(move |_| {
        if n.fetch_add(1, Ordering::SeqCst) == 0 {
            StubReply::stream(|s: &mut StubStream| {
                s.write(b": keepalive\n\n");
            })
        } else {
            StubReply::status(503)
        }
    });
    let rt = runtime();
    let mut c = config(srv.url(), noop_sink());
    c.initial_delay = Duration::from_secs(3600);
    let got: Arc<Mutex<Vec<bool>>> = Arc::default();
    let g = Arc::clone(&got);
    c.observer = Some(Arc::new(move |v| {
        if v {
            std::thread::sleep(Duration::from_millis(20)); // slow first edge
        }
        lock(&g).push(v);
    }));
    let h = start(c, rt.handle());
    assert!(poll_until(Duration::from_secs(2), || lock(&got).len() >= 2));
    assert_eq!(*lock(&got), vec![true, false]);
    h.stop();
    assert!(
        poll_until(Duration::from_secs(1), || h.finished()),
        "worker still running after stop"
    );
}

// --- sse_auth_warn_test.go ----------------------------------------------

#[test]
fn warns_once_on_auth_failure() {
    let srv = HttpStub::start(|_| StubReply::status(401).body("unauthorized"));
    let rt = runtime();
    let mut c = config(srv.url(), noop_sink());
    c.sdk_key = "bad-key".into();
    c.initial_delay = Duration::from_millis(1);
    c.max_delay = Duration::from_millis(5);
    let logs = capture(&mut c);
    let h = start(c, rt.handle());
    assert!(poll_until(Duration::from_secs(2), || srv.hits() >= 4));
    h.stop();
    assert_eq!(warn_lines(&logs, "status=401"), 1, "{:?}", lock(&logs));
    assert!(!lock(&logs).iter().any(|(_, m)| m.contains("bad-key")));
}

#[test]
fn auth_warn_rearms_after_success() {
    let hits = Arc::new(AtomicUsize::new(0));
    let n = Arc::clone(&hits);
    let srv = HttpStub::start(move |_| match n.fetch_add(1, Ordering::SeqCst) + 1 {
        1 | 2 | 4 | 5 => StubReply::status(403),
        3 => StubReply::stream(|s: &mut StubStream| {
            s.write(format!("data: {}\n\n", envelope_json(1, "x")).as_bytes());
        }),
        _ => StubReply::status(503),
    });
    let rt = runtime();
    let mut c = config(srv.url(), noop_sink());
    c.initial_delay = Duration::from_millis(1);
    c.max_delay = Duration::from_millis(5);
    let logs = capture(&mut c);
    let h = start(c, rt.handle());
    assert!(poll_until(Duration::from_secs(2), || srv.hits() >= 8));
    h.stop();
    assert_eq!(warn_lines(&logs, "status=403"), 2, "{:?}", lock(&logs));
    assert_eq!(warn_lines(&logs, "status=503"), 0);
}

// --- sse_client_test.go: stop and callback panics ------------------------

#[test]
fn stop_ends_a_live_stream_with_a_disconnected_edge() {
    let srv = HttpStub::start(|_| {
        StubReply::stream(|s: &mut StubStream| {
            s.write(b": keepalive\n\n");
            s.hold();
        })
    });
    let rt = runtime();
    let mut c = config(srv.url(), noop_sink());
    let edges = edges_into(&mut c);
    let h = start(c, rt.handle());
    assert!(poll_until(Duration::from_secs(2), || lock(&edges).contains(&true)));
    h.stop();
    assert!(poll_until(Duration::from_secs(1), || h.finished()));
    assert_eq!(*lock(&edges), vec![true, false]);
}

#[test]
fn recovers_from_an_envelope_sink_panic() {
    let srv = HttpStub::start(|_| {
        StubReply::stream(|s: &mut StubStream| {
            s.write(format!("data: {}\n\n", envelope_json(1, "a")).as_bytes());
            s.write(format!("data: {}\n\n", envelope_json(2, "b")).as_bytes());
            s.hold();
        })
    });
    let rt = runtime();
    let got: Arc<Mutex<Vec<String>>> = Arc::default();
    let g = Arc::clone(&got);
    let mut c = config(
        srv.url(),
        Arc::new(move |e: ConfigEnvelope| {
            assert!(e.meta.version != "gen-1", "boom");
            lock(&g).push(e.meta.version);
        }),
    );
    let logs = capture(&mut c);
    let metrics = Arc::clone(&c.metrics);
    let h = start(c, rt.handle());
    assert!(poll_until(Duration::from_secs(3), || !lock(&got).is_empty()));
    h.stop();
    assert_eq!(*lock(&got), vec!["gen-2".to_owned()]);
    assert_eq!(metrics.envelope_panics.load(Ordering::Relaxed), 1);
    assert_eq!(srv.hits(), 1, "a sink panic ended the stream");
    assert!(
        lock(&logs)
            .iter()
            .any(|(l, m)| *l == Level::Error && m.contains("on_envelope"))
    );
}

#[test]
fn request_carries_auth_and_sse_headers() {
    let srv = HttpStub::start(|_| StubReply::status(503));
    let rt = runtime();
    let h = start(config(srv.url(), noop_sink()), rt.handle());
    assert!(poll_until(Duration::from_secs(2), || srv.hits() >= 1));
    h.stop();
    let r = &srv.requests()[0];
    assert!(r.line.starts_with("GET "), "{}", r.line);
    assert_eq!(r.header("accept"), Some("text/event-stream"));
    assert_eq!(r.header("cache-control"), Some("no-cache"));
    assert_eq!(
        r.header("x-quonfig-sdk-version"),
        Some(crate::SDK_VERSION_HEADER)
    );
    let want = format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode("1:test-key")
    );
    assert_eq!(r.header("authorization"), Some(want.as_str()));
}

/// Plan section 3 / qfg-hpqj: against Fly's h2-preferring TLS edge, the SSE
/// client must negotiate HTTP/1.1. Manual (needs the network): run with
/// `cargo test -p quonfig --lib alpn_against -- --ignored`, optionally with
/// `QUONFIG_SSE_ALPN_URL` set. No SDK key is sent; any status will do.
#[test]
#[ignore = "manual: needs the network"]
fn alpn_against_a_live_h2_edge_negotiates_http_1_1() {
    let url = std::env::var("QUONFIG_SSE_ALPN_URL").unwrap_or_else(|_| {
        "https://quonfig-api-delivery-sse-staging.fly.dev/api/v2/sse/config".into()
    });
    let rt = runtime();
    let (tx, rx) = std::sync::mpsc::channel();
    rt.handle().spawn(async move {
        let http = crate::http::sse_client().expect("sse client");
        let r = http
            .get(&url)
            .header("Accept", "text/event-stream")
            .send()
            .await
            .map(|r| (r.status().as_u16(), r.version()))
            .map_err(|e| super::super::error_chain(&e));
        let _ = tx.send(r);
    });
    let (status, version) = rx
        .recv_timeout(Duration::from_secs(30))
        .expect("no answer")
        .expect("request failed (h2 negotiated and parsed as HTTP/1?)");
    eprintln!("status={status} version={version:?}");
    assert_eq!(version, reqwest::Version::HTTP_11);
}

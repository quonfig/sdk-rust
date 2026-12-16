//! A scriptable HTTP/1.1 telemetry stub for the contract tests and the ITD
//! `post` cases (Go `telemetryStub`). Plain `std` sockets and one thread per
//! connection, so a held request never blocks the next one. Every response
//! closes its connection.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use crate::sync::lock;

/// What the stub answers one request with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StubStep {
    /// The status code.
    pub status: u16,
    /// A `Retry-After` value to send, if any.
    pub retry_after: Option<String>,
    /// Hold the request without answering until released or closed.
    pub hang: bool,
    /// Announce a longer body than is sent, then close, so reading the
    /// body fails after the status arrived.
    pub truncate_body: bool,
}

impl StubStep {
    /// Answer `status`.
    pub fn status(status: u16) -> Self {
        Self {
            status,
            retry_after: None,
            hang: false,
            truncate_body: false,
        }
    }

    /// Answer `status` with `Retry-After: value`.
    pub fn retry_after(status: u16, value: &str) -> Self {
        Self {
            retry_after: Some(value.to_owned()),
            ..Self::status(status)
        }
    }

    /// Answer `status`, then fail the body read (the connection closes
    /// before the announced length).
    pub fn truncated(status: u16) -> Self {
        Self {
            truncate_body: true,
            ..Self::status(status)
        }
    }

    /// Hold the request.
    pub fn hang() -> Self {
        Self {
            hang: true,
            ..Self::status(200)
        }
    }
}

/// One request the stub received.
#[derive(Clone, Debug)]
pub struct StubRequest {
    /// Method and path, e.g. `POST /api/v1/telemetry/`.
    pub line: String,
    /// Header names (lowercased) and values.
    pub headers: Vec<(String, String)>,
    /// The body.
    pub body: Vec<u8>,
}

impl StubRequest {
    /// The value of header `name` (case-insensitive).
    pub fn header(&self, name: &str) -> Option<&str> {
        let name = name.to_ascii_lowercase();
        self.headers
            .iter()
            .find(|(k, _)| *k == name)
            .map(|(_, v)| v.as_str())
    }
}

#[derive(Default)]
struct State {
    requests: Vec<StubRequest>,
    script: VecDeque<StubStep>,
    default: Option<StubStep>,
    holding: usize,
    released: Vec<(usize, StubStep)>,
    closing: bool,
}

/// The stub server. Dropping it stops answering and releases held requests.
pub struct TelemetryStub {
    url: String,
    state: Arc<(Mutex<State>, Condvar)>,
}

impl std::fmt::Debug for TelemetryStub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TelemetryStub")
            .field("url", &self.url)
            .finish()
    }
}

impl TelemetryStub {
    /// Starts a stub on a free local port that answers 200 by default.
    ///
    /// # Panics
    ///
    /// If it cannot bind a local port.
    pub fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind a local port");
        let url = format!("http://{}", listener.local_addr().expect("local addr"));
        let state: Arc<(Mutex<State>, Condvar)> = Arc::default();
        let st = Arc::clone(&state);
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                if lock(&st.0).closing {
                    return;
                }
                let Ok(conn) = conn else { continue };
                let st = Arc::clone(&st);
                std::thread::spawn(move || serve(&conn, &st));
            }
        });
        Self { url, state }
    }

    /// The base URL, for `telemetry_url`.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Answers the next requests with `steps`, in order.
    pub fn script(&self, steps: impl IntoIterator<Item = StubStep>) {
        lock(&self.state.0).script.extend(steps);
    }

    /// Answers with `step` once the script is used up.
    pub fn set_default(&self, step: StubStep) {
        lock(&self.state.0).default = Some(step);
    }

    /// Forgets the script, answers 200 from now on and releases every
    /// held request with 200.
    pub fn reset(&self) {
        let mut st = lock(&self.state.0);
        st.script.clear();
        st.default = None;
        let n = st.requests.len();
        st.released
            .extend((0..n).map(|i| (i, StubStep::status(200))));
        drop(st);
        self.state.1.notify_all();
    }

    /// How many requests arrived.
    pub fn post_count(&self) -> usize {
        lock(&self.state.0).requests.len()
    }

    /// Every request so far.
    pub fn requests(&self) -> Vec<StubRequest> {
        lock(&self.state.0).requests.clone()
    }

    /// The body of request `i`.
    pub fn body(&self, i: usize) -> Vec<u8> {
        lock(&self.state.0).requests[i].body.clone()
    }

    /// How many requests are held.
    pub fn holding(&self) -> usize {
        lock(&self.state.0).holding
    }

    /// Answers held request `i` with `step`.
    pub fn release(&self, i: usize, step: StubStep) {
        lock(&self.state.0).released.push((i, step));
        self.state.1.notify_all();
    }

    /// Waits (real time, up to 5s) until `n` requests have arrived.
    ///
    /// # Panics
    ///
    /// When they do not.
    pub fn wait_posts(&self, n: usize) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while self.post_count() < n {
            assert!(
                std::time::Instant::now() < deadline,
                "stub saw {} POSTs, want {n}",
                self.post_count()
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

impl Drop for TelemetryStub {
    fn drop(&mut self) {
        lock(&self.state.0).closing = true;
        self.state.1.notify_all();
        // Wake the accept loop so it sees `closing`.
        let _ = TcpStream::connect(self.url.trim_start_matches("http://"));
    }
}

fn serve(conn: &TcpStream, state: &(Mutex<State>, Condvar)) {
    let Some(req) = read_request(conn) else {
        return;
    };
    let (i, mut step) = {
        let mut st = lock(&state.0);
        let i = st.requests.len();
        st.requests.push(req);
        let step = st
            .script
            .pop_front()
            .or_else(|| st.default.clone())
            .unwrap_or_else(|| StubStep::status(200));
        if step.hang {
            st.holding += 1;
        }
        (i, step)
    };
    if step.hang {
        let mut st = lock(&state.0);
        loop {
            if st.closing {
                st.holding -= 1;
                let _ = conn.shutdown(Shutdown::Both);
                return;
            }
            if let Some(pos) = st.released.iter().position(|(r, _)| *r == i) {
                step = st.released.remove(pos).1;
                st.holding -= 1;
                break;
            }
            // Notice a client that gave up: a closed socket reads EOF.
            let (g, _) = state
                .1
                .wait_timeout(st, Duration::from_millis(5))
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            st = g;
            if peer_closed(conn) {
                st.holding -= 1;
                return;
            }
        }
    }
    let body = format!("stub {}", step.status);
    let mut head = format!(
        "HTTP/1.1 {} Stub\r\nContent-Length: {}\r\nConnection: close\r\n",
        step.status,
        body.len() + if step.truncate_body { 1000 } else { 0 }
    );
    if let Some(ra) = &step.retry_after {
        head.push_str(&format!("Retry-After: {ra}\r\n"));
    }
    head.push_str("\r\n");
    head.push_str(&body);
    let mut w = conn;
    let _ = w.write_all(head.as_bytes());
    let _ = w.flush();
    let _ = conn.shutdown(Shutdown::Write);
}

fn peer_closed(conn: &TcpStream) -> bool {
    let _ = conn.set_nonblocking(true);
    let mut b = [0u8; 1];
    let mut reader: &TcpStream = conn;
    let closed = matches!(reader.read(&mut b), Ok(0));
    let _ = conn.set_nonblocking(false);
    closed
}

fn read_request(conn: &TcpStream) -> Option<StubRequest> {
    let mut r = BufReader::new(conn);
    let mut line = String::new();
    r.read_line(&mut line).ok()?;
    let line = line.trim_end().to_owned();
    if line.is_empty() {
        return None;
    }
    let mut headers = Vec::new();
    let mut len = 0usize;
    loop {
        let mut h = String::new();
        r.read_line(&mut h).ok()?;
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        let (k, v) = h.split_once(':')?;
        let (k, v) = (k.trim().to_ascii_lowercase(), v.trim().to_owned());
        if k == "content-length" {
            len = v.parse().ok()?;
        }
        headers.push((k, v));
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body).ok()?;
    let method_path = line
        .rsplit_once(' ')
        .map_or(line.clone(), |(a, _)| a.to_owned());
    Some(StubRequest {
        line: method_path,
        headers,
        body,
    })
}

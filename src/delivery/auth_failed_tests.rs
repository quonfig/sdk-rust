//! Supervisor contract Test 8, the auth-class response (ITD
//! `chaos/supervisor-test-contract.md`, R1-R6), ported from sdk-go
//! `supervisor_test.go` and `supervisor_auth_rig_test.go`.
//!
//! As the contract's fixture rule asks, the SSE worker, the fallback-poller
//! schedule and the auth-failed state machine are real. Only these are
//! faked: the SSE server (a status per attempt), the config legs (one local
//! server per leg, each answering per fetch cycle from a script) and the
//! clock (every background wait goes through the wait hook, which records
//! the requested duration and waits 1/2000 of it, so the requested values
//! are asserted without sleeping minutes).
//!
//! Everything lands in one ordered event log (waits, server hits, log
//! lines), so the assertions can cut it at the entry and exit points.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use log::Level;

use crate::client::DeliveryTestHooks;
use crate::delivery::poller::{
    AUTH_PROBE_MAX, AUTH_PROBE_MIN, DEFAULT_INTERVAL, DEFAULT_THRESHOLD,
};
use crate::env::BootstrapEnv;
use crate::sync::lock;
use crate::test_stub::{HttpStub, StubReply};
use crate::wait::{WaitHook, WaitKind};
use crate::{Client, ClientBuilder, ConnectionState, WeakClient};

const KEY: &str = "t8-secret-sdk-key";
const COMPRESSION: u32 = 2000;
const AUTH_STATUSES: [u16; 4] = [401, 403, 404, 410];

#[derive(Clone, Debug, PartialEq)]
enum Kind {
    Wait(WaitKind),
    HitSse,
    Hit(usize),
    Log(Level, String),
}

#[derive(Clone, Debug)]
struct Ev {
    kind: Kind,
    d: Duration,
    state: Option<ConnectionState>,
    active: bool,
    /// The client's own SSE connect-attempt count when the event was
    /// recorded (-1 before the client exists). Count SDK attempts with
    /// [`sse_attempts`], not with `HitSse` (qfg-izfx).
    sse_attempts: i64,
}

/// One leg's scripted answer for one fetch cycle.
#[derive(Clone, Copy, Debug, Default)]
struct Resp {
    status: u16,
    generation: i64,
    delay: Duration,
    /// Mark the rig exited when served (SSE then answers `sse_after`).
    exit: bool,
}

fn resp(status: u16) -> Resp {
    Resp {
        status,
        ..Resp::default()
    }
}

fn ok(generation: i64) -> Resp {
    Resp {
        status: 200,
        generation,
        ..Resp::default()
    }
}

type LegFn = dyn Fn(usize, u32) -> Resp + Send + Sync;

struct Inner {
    events: Mutex<Vec<Ev>>,
    logs: Arc<Mutex<Vec<(Level, String)>>>,
    logs_seen: Mutex<usize>,
    client: Mutex<Option<WeakClient>>,
    exited: AtomicBool,
    sse_status: u16,
    sse_after: u16,
    leg: Box<LegFn>,
    leg0_calls: AtomicU32,
    attempts: AtomicI64,
}

impl Inner {
    fn client(&self) -> Option<Client> {
        lock(&self.client).as_ref().and_then(WeakClient::upgrade)
    }

    /// Appends `ev` after any log lines captured since the last record.
    fn record(&self, kind: Kind, d: Duration, with_state: bool) {
        let (state, active, attempts) = match self.client() {
            Some(c) => {
                let a = i64::try_from(
                    c.shared()
                        .sse_metrics
                        .connect_attempts
                        .load(Ordering::Relaxed),
                )
                .unwrap_or(i64::MAX);
                self.attempts.store(a, Ordering::Release);
                (
                    with_state.then(|| c.connection_state()),
                    c.fallback_poller_active(),
                    a,
                )
            }
            None => (None, false, -1),
        };
        let mut events = lock(&self.events);
        self.drain_logs(&mut events);
        events.push(Ev {
            kind,
            d,
            state,
            active,
            sse_attempts: attempts,
        });
    }

    fn drain_logs(&self, events: &mut Vec<Ev>) {
        let logs = lock(&self.logs);
        let mut seen = lock(&self.logs_seen);
        let attempts = self.attempts.load(Ordering::Acquire);
        for (l, m) in &logs[*seen..] {
            events.push(Ev {
                kind: Kind::Log(*l, m.clone()),
                d: Duration::ZERO,
                state: None,
                active: false,
                sse_attempts: attempts,
            });
        }
        *seen = logs.len();
    }

    fn snapshot(&self) -> Vec<Ev> {
        let mut events = lock(&self.events);
        self.drain_logs(&mut events);
        events.clone()
    }
}

/// One rig at a time: each runs a reconnect storm at compressed time, and
/// several in parallel starve the rest of the suite on a small CI runner.
static SERIAL: Mutex<()> = Mutex::new(());

struct Rig {
    inner: Arc<Inner>,
    _servers: Vec<HttpStub>,
    client: Client,
    _serial: MutexGuard<'static, ()>,
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.client.close();
    }
}

fn envelope(generation: i64) -> String {
    format!(
        r#"{{"configs":[],"meta":{{"version":"gen-{generation}","environment":"Production","generation":{generation}}}}}"#
    )
}

impl Rig {
    /// Starts the servers and the client. `legs` is 1 or 2; `configure`
    /// adds options (polling mode, hedge abort).
    fn start(
        legs: usize,
        sse_status: u16,
        sse_after: u16,
        leg: impl Fn(usize, u32) -> Resp + Send + Sync + 'static,
        configure: impl FnOnce(ClientBuilder) -> ClientBuilder,
    ) -> Self {
        let serial = lock(&SERIAL);
        let inner = Arc::new(Inner {
            events: Mutex::default(),
            logs: Arc::default(),
            logs_seen: Mutex::new(0),
            client: Mutex::new(None),
            exited: AtomicBool::new(false),
            sse_status,
            sse_after,
            leg: Box::new(leg),
            leg0_calls: AtomicU32::new(0),
            attempts: AtomicI64::new(-1),
        });
        let i = Arc::clone(&inner);
        let sse = HttpStub::start(move |_| {
            i.record(Kind::HitSse, Duration::ZERO, true);
            let status = if i.exited.load(Ordering::Acquire) && i.sse_after != 0 {
                i.sse_after
            } else {
                i.sse_status
            };
            StubReply::status(status)
        });
        let mut servers = Vec::new();
        let mut urls = Vec::new();
        for leg in 0..legs {
            let i = Arc::clone(&inner);
            let srv = HttpStub::start(move |_| {
                let cycle = if leg == 0 {
                    i.leg0_calls.fetch_add(1, Ordering::SeqCst) + 1
                } else {
                    i.leg0_calls.load(Ordering::SeqCst)
                };
                i.record(Kind::Hit(leg), Duration::ZERO, true);
                let r = (i.leg)(leg, cycle);
                if r.exit {
                    i.exited.store(true, Ordering::Release);
                }
                let reply = match r.status {
                    200 => StubReply::json(envelope(r.generation)),
                    s => StubReply::status(s),
                };
                reply.delayed(r.delay)
            });
            urls.push(srv.url().to_owned());
            servers.push(srv);
        }
        let mut b = Client::builder()
            .sdk_key(KEY)
            .api_urls(urls)
            .all_telemetry_disabled()
            .quonfig_user_context(false)
            .init_timeout(Duration::from_secs(8))
            .with_bootstrap_env(BootstrapEnv::Map(Arc::new(HashMap::new())));
        let i = Arc::clone(&inner);
        b.delivery_hooks = DeliveryTestHooks {
            log: Some(Arc::clone(&inner.logs)),
            stream_url: Some(sse.url().to_owned()),
            wait: WaitHook::default().mapped(Arc::new(move |k, d| {
                i.record(Kind::Wait(k), d, false);
                d / COMPRESSION
            })),
            ..DeliveryTestHooks::default()
        };
        servers.push(sse);
        let client = configure(b).build().expect("build");
        *lock(&inner.client) = Some(client.downgrade());
        Self {
            inner,
            _servers: servers,
            client,
            _serial: serial,
        }
    }

    fn leg0_calls(&self) -> u32 {
        self.inner.leg0_calls.load(Ordering::SeqCst)
    }

    /// Polls `cond` over the event log for up to 10s of wall clock.
    fn wait(&self, what: &str, cond: impl Fn(&[Ev]) -> bool) -> Vec<Ev> {
        let until = Instant::now() + Duration::from_secs(10);
        while Instant::now() < until {
            let ev = self.inner.snapshot();
            if cond(&ev) {
                return ev;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!(
            "timed out waiting for {what}; events:\n{}",
            dump(&self.inner.snapshot())
        );
    }
}

fn is_wait(e: &Ev, k: WaitKind) -> bool {
    e.kind == Kind::Wait(k)
}

fn count(ev: &[Ev], f: impl Fn(&Ev) -> bool) -> usize {
    ev.iter().filter(|e| f(e)).count()
}

/// The index of the `nth` (1-based) event matching `f` at or after `from`.
fn index(ev: &[Ev], from: usize, nth: usize, f: impl Fn(&Ev) -> bool) -> Option<usize> {
    let mut n = nth;
    for (i, e) in ev.iter().enumerate().skip(from) {
        if f(e) {
            n -= 1;
            if n == 0 {
                return Some(i);
            }
        }
    }
    None
}

fn waits(ev: &[Ev], k: WaitKind) -> Vec<Duration> {
    ev.iter().filter(|e| is_wait(e, k)).map(|e| e.d).collect()
}

fn logs(ev: &[Ev], level: Level) -> Vec<String> {
    ev.iter()
        .filter_map(|e| match &e.kind {
            Kind::Log(l, m) if *l == level => Some(m.clone()),
            _ => None,
        })
        .collect()
}

fn is_log(e: &Ev, level: Level) -> bool {
    matches!(&e.kind, Kind::Log(l, _) if *l == level)
}

fn hit(leg: usize) -> impl Fn(&Ev) -> bool {
    move |e| e.kind == Kind::Hit(leg)
}

fn hit_sse(e: &Ev) -> bool {
    e.kind == Kind::HitSse
}

/// SSE connects the SDK started between events `a` and `b`.
fn sse_attempts(ev: &[Ev], a: usize, b: usize) -> i64 {
    assert!(
        ev[a].sse_attempts >= 0 && ev[b].sse_attempts >= 0,
        "SSE attempt count not stamped on events {a}..{b}; events:\n{}",
        dump(ev)
    );
    ev[b].sse_attempts - ev[a].sse_attempts
}

/// The entering cycle's primary hit: the first primary request after SSE
/// started (cycle 1 is the init fetch, which runs before SSE).
fn entering_cycle(ev: &[Ev]) -> usize {
    let first_sse = index(ev, 0, 1, hit_sse).expect("SSE never attempted");
    index(ev, first_sse, 1, hit(0)).expect("no fetch cycle after SSE started")
}

/// The SSE reconnect sleeps follow the Test 2 ladder from a fresh start:
/// the kth is the jittered value of min(500ms * 2^k, 30s), in [base/2,
/// base].
fn check_sse_ladder(waits: &[Duration], label: &str) {
    let mut base = Duration::from_millis(500);
    for (k, w) in waits.iter().enumerate() {
        assert!(
            *w >= base / 2 && *w <= base,
            "{label}: SSE sleep #{} = {w:?}, want within [{:?}, {base:?}] (normal ladder)",
            k + 1,
            base / 2
        );
        base = (base * 2).min(Duration::from_secs(30));
    }
}

fn check_probe_waits(ws: &[Duration], lo: Duration, hi: Duration) {
    for (i, w) in ws.iter().enumerate() {
        assert!(
            *w >= lo && *w <= hi,
            "probe wait #{} = {w:?}, want within [{lo:?}, {hi:?}]",
            i + 1
        );
    }
}

fn dump(ev: &[Ev]) -> String {
    let mut s = String::new();
    for (i, e) in ev.iter().enumerate() {
        let line = match &e.kind {
            Kind::Log(l, m) => format!("{i:4} log {l} {m}\n"),
            Kind::Wait(k) => format!("{i:4} wait:{k:?} {:?}\n", e.d),
            k => format!("{i:4} {k:?} state={:?} active={}\n", e.state, e.active),
        };
        s.push_str(&line);
    }
    s
}

/// The first ERROR at or after `from`.
fn first_error(ev: &[Ev], from: usize) -> Option<usize> {
    index(ev, from, 1, |e| is_log(e, Level::Error))
}

/// Test 8 (a)-(c): SSE gets auth-class, then the poller's cycle gets
/// auth-class on every leg: auth-failed, 6 probes each requested within
/// [150s, 300s], SSE and the poller off, disconnected, one ERROR, no WARN.
#[test]
fn test8_abc_auth_class_enters_auth_failed_and_probes_slowly() {
    for status in AUTH_STATUSES {
        let rig = Rig::start(
            2,
            status,
            0,
            move |_, cycle| if cycle == 1 { ok(1) } else { resp(status) },
            |b| b,
        );
        // The entering cycle (2) and 6 probes (3..8), then the 7th wait.
        let ev = rig.wait("6 probes", |ev| {
            rig.leg0_calls() >= 8 && count(ev, |e| is_wait(e, WaitKind::Probe)) >= 7
        });
        let enter = entering_cycle(&ev);
        let pre = &ev[..enter];
        // (a) before the entering cycle: SSE on its normal ladder, the
        // poller engaged on its 120s rule, no other fetch cycle.
        assert!(
            count(pre, hit_sse) >= 3,
            "{status}: too few SSE attempts before entry"
        );
        check_sse_ladder(&waits(pre, WaitKind::SseBackoff), "pre-entry");
        assert_eq!(
            waits(pre, WaitKind::Engage),
            vec![DEFAULT_THRESHOLD],
            "{status}"
        );
        let first_sse = index(&ev, 0, 1, hit_sse).unwrap();
        assert_eq!(
            count(&ev[first_sse..enter], hit(1)),
            0,
            "{status}: fetches before entry"
        );

        let err_idx = first_error(&ev, enter)
            .unwrap_or_else(|| panic!("no ERROR after entry; events:\n{}", dump(&ev)));
        let post = &ev[err_idx..];
        // (a) the next 6 probes: requested at waits in [150s, 300s].
        let probes = waits(post, WaitKind::Probe);
        assert!(probes.len() >= 7, "{probes:?}");
        check_probe_waits(&probes[..7], AUTH_PROBE_MIN, AUTH_PROBE_MAX);

        // (b) while auth-failed: no SSE attempt, no engage or poll, each
        // probe is one cycle across both legs, disconnected throughout.
        let last = index(&ev, err_idx, 7, |e| is_wait(e, WaitKind::Probe)).unwrap();
        let window = &ev[err_idx..last];
        assert_eq!(
            sse_attempts(&ev, err_idx, last),
            0,
            "{status}: SSE while auth-failed"
        );
        for k in [WaitKind::SseBackoff, WaitKind::Engage, WaitKind::Poll] {
            assert_eq!(
                count(window, |e| is_wait(e, k)),
                0,
                "{status}: {k:?} while auth-failed"
            );
        }
        for p in 1..=6 {
            let a = index(&ev, err_idx, p, |e| is_wait(e, WaitKind::Probe)).unwrap();
            let b = index(&ev, err_idx, p + 1, |e| is_wait(e, WaitKind::Probe)).unwrap();
            let seg = &ev[a..b];
            assert_eq!(
                (count(seg, hit(0)), count(seg, hit(1))),
                (1, 1),
                "{status}: probe {p} legs"
            );
        }
        for e in window {
            if matches!(e.kind, Kind::Hit(_)) {
                assert_eq!(e.state, Some(ConnectionState::Disconnected), "{status}");
                assert!(!e.active, "{status}: poller active during a probe");
            }
        }

        // (c) from entry through the 6 probes: one ERROR naming the status
        // (never the key), no other ERROR, no WARN.
        let counted = &ev[enter..last];
        let errs = logs(counted, Level::Error);
        assert!(
            errs.len() == 1 && errs[0].contains(&status.to_string()),
            "{status}: ERROR lines {errs:?}"
        );
        assert_eq!(logs(counted, Level::Warn), Vec::<String>::new(), "{status}");
        for e in &ev {
            if let Kind::Log(_, m) = &e.kind {
                assert!(!m.contains(KEY), "a log line holds the SDK key: {m}");
            }
        }
    }
}

/// Test 8 (d): a probe with a valid 200 on the secondary only, or a 304
/// on either leg, exits: install, one INFO, SSE restarts from its base
/// backoff, the poller back on its normal schedule.
#[test]
fn test8_d_auth_failed_exits_on_first_valid_answer() {
    for status in AUTH_STATUSES {
        let exit_cases = [
            (
                "secondary-200",
                resp(status),
                Resp {
                    exit: true,
                    ..ok(2)
                },
                2,
            ),
            (
                "primary-304",
                Resp {
                    exit: true,
                    ..resp(304)
                },
                resp(status),
                1,
            ),
            (
                "secondary-304",
                resp(status),
                Resp {
                    exit: true,
                    ..resp(304)
                },
                1,
            ),
        ];
        for (name, primary, second, want_gen) in exit_cases {
            // Cycle 2 enters, cycle 3 is a rejected probe, cycle 4 exits.
            let rig = Rig::start(
                2,
                status,
                503,
                move |leg, cycle| match (cycle, leg) {
                    (1, _) => ok(1),
                    (4, 0) => primary,
                    (4, _) => second,
                    _ => resp(status),
                },
                |b| b,
            );
            let inner = Arc::clone(&rig.inner);
            let ev = rig.wait("exit and an SSE restart", |ev| {
                let Some(i) = index(ev, 0, 2, |e| is_wait(e, WaitKind::Probe)) else {
                    return false;
                };
                if !inner.exited.load(Ordering::Acquire) {
                    return false;
                }
                let Some(h) = index(ev, i, 1, hit_sse) else {
                    return false;
                };
                index(ev, h, 1, |e| is_wait(e, WaitKind::SseBackoff)).is_some()
                    && index(ev, i, 1, |e| is_wait(e, WaitKind::Engage)).is_some()
            });
            let label = format!("{status}/{name}");
            assert_eq!(rig.client.held_generation(), want_gen, "{label}");
            let enter = entering_cycle(&ev);
            let err_idx = first_error(&ev, enter).expect("entry ERROR");
            let exit_idx = index(&ev, err_idx, 1, |e| is_log(e, Level::Info))
                .unwrap_or_else(|| panic!("{label}: no exit INFO; events:\n{}", dump(&ev)));
            let restart = index(&ev, exit_idx, 1, hit_sse).expect("SSE restart");
            assert_eq!(
                sse_attempts(&ev, err_idx, exit_idx),
                0,
                "{label}: SSE while auth-failed"
            );
            assert_eq!(
                count(&ev[err_idx..exit_idx], |e| is_wait(e, WaitKind::Probe)),
                2,
                "{label}: probe waits while auth-failed (cycles 3 and 4)"
            );
            assert_eq!(logs(&ev[enter..restart], Level::Info).len(), 1, "{label}");
            assert_eq!(logs(&ev[enter..restart], Level::Error).len(), 1, "{label}");
            // SSE restarts from its base: the next failure requests the
            // Test 2 first backoff.
            let after = waits(&ev[restart..], WaitKind::SseBackoff);
            assert!(!after.is_empty(), "{label}: no SSE sleep after the restart");
            check_sse_ladder(&after[..1], "post-exit");
            // The poller is back on its normal rule (engage after 120s).
            assert_eq!(
                waits(&ev[exit_idx..], WaitKind::Engage),
                vec![DEFAULT_THRESHOLD],
                "{label}"
            );
            assert_eq!(
                count(&ev[exit_idx..], |e| is_wait(e, WaitKind::Probe)),
                0,
                "{label}"
            );
            let st = rig.client.connection_state();
            assert!(
                st != ConnectionState::FallingBack || rig.client.fallback_poller_active(),
                "{label}: falling_back with the poller idle"
            );
        }
    }
}

/// A run never entered auth-failed: no ERROR, no probe, the SSE ladder
/// continues across the poller's cycles, and the poller keeps its normal
/// interval.
fn check_normal_regime(rig: &Rig, label: &str) {
    let ev = rig.wait("3 poller cycles", |_| rig.leg0_calls() >= 4);
    assert_eq!(logs(&ev, Level::Error), Vec::<String>::new(), "{label}");
    assert_eq!(count(&ev, |e| is_wait(e, WaitKind::Probe)), 0, "{label}");
    check_sse_ladder(&waits(&ev, WaitKind::SseBackoff), label);
    let first_poll = entering_cycle(&ev);
    assert!(
        count(&ev[first_poll..], hit_sse) > 0,
        "{label}: SSE stopped after the poller's cycle"
    );
    assert_eq!(
        waits(&ev, WaitKind::Poll),
        vec![DEFAULT_INTERVAL],
        "{label}"
    );
    for e in &ev[first_poll..] {
        if e.kind == Kind::Hit(0) {
            assert_eq!(
                e.state,
                Some(ConnectionState::FallingBack),
                "{label}: state during a poll"
            );
        }
    }
}

/// Test 8 (e): SSE auth-class, then a poller cycle with a 200 on any leg:
/// no auth-failed, no ERROR, SSE and the poller stay on schedule.
#[test]
fn test8_e_transient_primary_rejection_stays_normal() {
    for status in AUTH_STATUSES {
        for primary_200 in [false, true] {
            let rig = Rig::start(
                2,
                status,
                0,
                move |leg, cycle| {
                    if cycle == 1 || primary_200 || leg == 1 {
                        ok(1)
                    } else {
                        resp(status)
                    }
                },
                |b| b,
            );
            check_normal_regime(&rig, &format!("{status}/primary_200={primary_200}"));
        }
    }
}

/// Test 8 (f): primary auth-class + secondary 503 or timeout enters;
/// primary 503 + secondary auth-class does not.
#[test]
fn test8_f_mixed_legs() {
    for status in AUTH_STATUSES {
        for timeout in [false, true] {
            let rig = Rig::start(
                2,
                status,
                0,
                move |leg, cycle| match (cycle, leg) {
                    (1, _) => ok(1),
                    (_, 0) => resp(status),
                    _ if timeout => Resp {
                        delay: Duration::from_millis(400),
                        ..ok(9)
                    },
                    _ => resp(503),
                },
                |b| b.config_fetch_hedge_abort(Duration::from_millis(100)),
            );
            let ev = rig.wait("a probe after entry", |ev| {
                count(ev, |e| is_wait(e, WaitKind::Probe)) >= 2
            });
            let errs = logs(&ev, Level::Error);
            assert!(
                errs.len() == 1 && errs[0].contains(&status.to_string()),
                "{status}/timeout={timeout}: ERROR lines {errs:?}"
            );
            check_probe_waits(&waits(&ev, WaitKind::Probe), AUTH_PROBE_MIN, AUTH_PROBE_MAX);
        }
        let rig = Rig::start(
            2,
            status,
            0,
            move |leg, cycle| match (cycle, leg) {
                (1, _) => ok(1),
                (_, 0) => resp(503),
                _ => resp(status),
            },
            |b| b,
        );
        check_normal_regime(&rig, &format!("{status}/primary-503+secondary-auth"));
    }
}

/// Test 8 (g): a 503 on every leg (and on SSE) stays on the normal ladder
/// and never enters auth-failed.
#[test]
fn test8_g_non_auth_status_stays_on_ladder() {
    let rig = Rig::start(
        2,
        503,
        0,
        |_, cycle| if cycle == 1 { ok(1) } else { resp(503) },
        |b| b,
    );
    check_normal_regime(&rig, "503");
}

/// Test 8, polling mode (R2/R3): with SSE off the first rejected poll
/// enters; the probe wait is max(T, poll interval). A single-leg client's
/// only leg is the primary.
#[test]
fn test8_polling_mode_waits_max_of_period_and_interval() {
    for status in AUTH_STATUSES {
        for interval in [Duration::from_secs(60), Duration::from_secs(400)] {
            let rig = Rig::start(
                1,
                503,
                0,
                move |_, cycle| match cycle {
                    1 => ok(1),
                    c if c >= 5 => Resp {
                        exit: true,
                        ..ok(2)
                    },
                    _ => resp(status),
                },
                |b| b.sse(false).fallback_poll(true, interval),
            );
            let label = format!("{status}/{interval:?}");
            let ev = rig.wait("exit", |_| rig.leg0_calls() >= 6);
            assert_eq!(count(&ev, hit_sse), 0, "{label}: SSE in polling mode");
            let errs = logs(&ev, Level::Error);
            assert!(
                errs.len() == 1 && errs[0].contains(&status.to_string()),
                "{label}: ERROR lines {errs:?}"
            );
            let probes = waits(&ev, WaitKind::Probe);
            assert_eq!(probes.len(), 3, "{label}: probe waits (cycles 3, 4, 5)");
            let (lo, hi) = if interval > AUTH_PROBE_MAX {
                (interval, interval)
            } else {
                (AUTH_PROBE_MIN, AUTH_PROBE_MAX)
            };
            check_probe_waits(&probes, lo, hi);
            let enter = index(&ev, 0, 2, hit(0)).unwrap();
            let exit = index(&ev, 0, 5, hit(0)).unwrap();
            for e in &ev[enter + 1..=exit] {
                if e.kind == Kind::Hit(0) {
                    assert_eq!(e.state, Some(ConnectionState::Disconnected), "{label}");
                    assert!(!e.active, "{label}: poller active during a probe");
                }
            }
            assert_eq!(rig.client.held_generation(), 2, "{label}");
            assert_eq!(
                logs(&ev[enter..], Level::Info).len(),
                1,
                "{label}: INFO from entry"
            );
        }
    }
}

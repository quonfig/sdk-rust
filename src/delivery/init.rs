//! Delivery-mode init (plan section 5.2), ported from sdk-go `init.go`.
//!
//! Each attempt is one hedged fetch cycle; between attempts the loop backs
//! off 0.5s doubling to 30s with +/-20% jitter. At the init timeout (or at
//! once when every leg rejects the key) the `on_init_failure` policy
//! decides: fail returns an [`InitError`], wait keeps blocking, continue
//! returns an empty client and keeps retrying in the background. Log text
//! is Go's, verbatim, with Go's `event=` attribute appended.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use log::Level;
use tokio::time::Instant;

use super::Transport;
use super::cycle::fetch_cycle;
use crate::client::Shared;
use crate::error::{FetchError, InitError, InitErrorReason};
use crate::sync::lock;
use crate::telemetry::transport::Logger;

/// The canonical init policies (aliases resolved).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    Fail,
    Wait,
    Continue,
}

impl Mode {
    fn name(self) -> &'static str {
        match self {
            Self::Fail => "fail",
            Self::Wait => "wait",
            Self::Continue => "continue",
        }
    }
}

/// Backoff and log cadences (Go's package vars; tests shrink them).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Cadence {
    pub(crate) backoff_base: Duration,
    pub(crate) backoff_max: Duration,
    /// Progress lines before the timeout.
    pub(crate) progress: Duration,
    /// Progress lines under wait, after the timeout.
    pub(crate) wait_progress: Duration,
    /// Background lines under continue, for the first `background_slow_from`.
    pub(crate) background: Duration,
    pub(crate) background_slow_from: Duration,
    pub(crate) background_slow: Duration,
}

impl Default for Cadence {
    fn default() -> Self {
        Self {
            backoff_base: Duration::from_millis(500),
            backoff_max: Duration::from_secs(30),
            progress: Duration::from_secs(5),
            wait_progress: Duration::from_secs(30),
            background: Duration::from_secs(30),
            background_slow_from: Duration::from_secs(300),
            background_slow: Duration::from_secs(300),
        }
    }
}

/// What the init loop needs.
#[derive(Debug)]
pub(crate) struct InitConfig {
    pub(crate) mode: Mode,
    pub(crate) timeout: Duration,
    pub(crate) cadence: Cadence,
    pub(crate) log: Logger,
    /// Starts the background workers (the SSE stream) once, when init
    /// decides the client is usable: at the first install or the continue
    /// decision, never after a fail. So the first HTTP fetch always beats
    /// SSE (Go `startBackgroundWorkers`).
    pub(crate) background: Background,
}

/// A one-shot starter for the background workers.
#[derive(Default)]
pub(crate) struct Background(Option<Box<dyn FnOnce() + Send + Sync>>);

impl Background {
    pub(crate) fn new(f: impl FnOnce() + Send + Sync + 'static) -> Self {
        Self(Some(Box::new(f)))
    }

    fn start(&mut self) {
        if let Some(f) = self.0.take() {
            f();
        }
    }
}

impl std::fmt::Debug for Background {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.0.is_some() {
            "Background(pending)"
        } else {
            "Background(none)"
        })
    }
}

/// One attempt, summarized (Go `initAttempt`).
#[derive(Debug, Default)]
struct Attempt {
    installed: bool,
    err: Option<FetchError>,
    /// `primary=<host>: <err>; secondary=<host>: <err>`.
    legs: String,
    /// Every configured leg answered auth-class.
    all_auth: bool,
    auth_code: u16,
    /// Every leg that answered ended on a deadline.
    hung: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Waiting,
    WaitPast,
    Background,
    Done,
}

/// Shared between the loop and its reporter (Go `initState`).
#[derive(Debug)]
struct State {
    start: Instant,
    attempts: u32,
    legs: String,
    /// A WARN-or-above init-failure line was logged.
    failure_logged: bool,
    phase: Phase,
    phase_at: Instant,
}

struct Loop {
    shared: Arc<Shared>,
    transport: Arc<Transport>,
    cfg: InitConfig,
    st: Arc<Mutex<State>>,
    decided: bool,
    reporter: bool,
}

/// Runs init until a config is installed, the client closes, or (fail)
/// the policy decided. The decision reaches `build()` through the
/// readiness latch.
pub(crate) async fn run(shared: Arc<Shared>, transport: Arc<Transport>, cfg: InitConfig) {
    cfg.log.log(
        Level::Debug,
        format!(
            "[quonfig] init: fetching config (initTimeout={}, onInitFailure={}) event=quonfig.init.start",
            fmt_timeout(cfg.timeout),
            cfg.mode.name()
        ),
    );
    let start = Instant::now();
    let st = Arc::new(Mutex::new(State {
        start,
        attempts: 0,
        legs: String::new(),
        failure_logged: false,
        phase: Phase::Waiting,
        phase_at: start,
    }));
    let mut l = Loop {
        shared,
        transport,
        cfg,
        st,
        decided: false,
        reporter: false,
    };
    l.run(start).await;
    let mut s = lock(&l.st);
    s.phase = Phase::Done;
    s.phase_at = Instant::now();
}

impl Loop {
    fn decide(&mut self, d: Result<(), InitError>) {
        if !self.decided {
            self.decided = true;
            if d.is_ok() {
                self.cfg.background.start();
            }
            self.shared.ready_latch.decide(d);
        }
    }

    fn set_phase(&self, p: Phase) {
        let mut s = lock(&self.st);
        s.phase = p;
        s.phase_at = Instant::now();
    }

    fn start_reporter(&mut self) {
        if !self.reporter {
            self.reporter = true;
            tokio::spawn(reporter(
                Arc::clone(&self.shared),
                Arc::clone(&self.st),
                self.cfg.cadence,
                self.cfg.timeout,
                self.cfg.log.clone(),
            ));
        }
    }

    fn done(&self) -> bool {
        self.shared.ready_latch.is_ready() || self.shared.ready_latch.is_closed()
    }

    async fn run(&mut self, start: Instant) {
        let timeout = self.cfg.timeout;
        let mode = self.cfg.mode;
        let deadline = (!timeout.is_zero()).then(|| start + timeout);
        let mut timed_out = false;
        let mut backoff = self.cfg.cadence.backoff_base;
        let mut last = Attempt::default();
        let mut attempts_so_far = 0;
        let mut auth_logged = false;
        loop {
            if self.done() {
                // SSE or the fallback poller healed a continue client.
                return;
            }
            // The deadline may have passed while we slept.
            if !timed_out && deadline.is_some_and(|d| Instant::now() >= d) {
                timed_out = true;
                if self.on_timeout(&last, attempts_so_far) {
                    return;
                }
                self.start_reporter();
            }
            let attempt_deadline = if !timed_out && mode != Mode::Wait {
                deadline
            } else {
                None
            };
            let a = self.attempt(attempt_deadline).await;
            let attempts = {
                let mut s = lock(&self.st);
                s.attempts += 1;
                if !a.installed && !a.legs.is_empty() {
                    s.legs.clone_from(&a.legs);
                }
                s.attempts
            };
            attempts_so_far = attempts;
            if a.installed {
                self.decide(Ok(()));
                return;
            }
            if self.shared.ready_latch.is_closed() {
                return;
            }
            last = a;

            // Every leg rejected the key: fail and continue decide now;
            // wait keeps retrying (the key may be provisioned late).
            if last.all_auth && !self.decided {
                let by = self.transport.legs_phrase();
                let code = last.auth_code;
                match mode {
                    Mode::Fail => {
                        self.log(Level::Error, format!(
                            "[quonfig] init FAILED: SDK key rejected ({code}) by {by}. Check the key and environment. onInitFailure=fail: returning quonfig::InitError now. event=quonfig.init.unauthorized"
                        ));
                        let elapsed = self.elapsed();
                        self.decide(Err(InitError::new(
                            InitErrorReason::Unauthorized,
                            elapsed,
                            attempts,
                            last.err.clone(),
                            last.legs.clone(),
                        )));
                        return;
                    }
                    Mode::Continue => {
                        self.log(Level::Error, format!(
                            "[quonfig] init FAILED: SDK key rejected ({code}) by {by}. Check the key and environment. onInitFailure=continue: STARTING ON CODE DEFAULTS. This instance may disagree with the rest of your fleet. Retrying in background. event=quonfig.init.unauthorized"
                        ));
                        lock(&self.st).failure_logged = true;
                        timed_out = true;
                        self.set_phase(Phase::Background);
                        self.start_reporter();
                        self.decide(Ok(()));
                    }
                    Mode::Wait => {
                        if !auth_logged {
                            auth_logged = true;
                            self.log(Level::Error, format!(
                                "[quonfig] init: SDK key rejected ({code}) by {by}. Check the key and environment. onInitFailure=wait: still blocking startup and retrying. event=quonfig.init.unauthorized"
                            ));
                            lock(&self.st).failure_logged = true;
                        }
                    }
                }
            }

            if attempts == 1 && !self.decided && !timeout.is_zero() {
                let already = std::mem::replace(&mut lock(&self.st).failure_logged, true);
                if !already {
                    self.log(Level::Warn, format!(
                        "[quonfig] init: config not loaded yet, retrying until initTimeout ({}). {} event=quonfig.init.retrying",
                        fmt_timeout(timeout),
                        last.legs
                    ));
                }
                self.start_reporter();
            }

            // The timeout may have fired during the attempt (a hang).
            if !timed_out && deadline.is_none_or(|d| Instant::now() >= d) {
                timed_out = true;
                if self.on_timeout(&last, attempts) {
                    return;
                }
                self.start_reporter();
            }

            let wait = jitter(backoff);
            backoff = (backoff * 2).min(self.cfg.cadence.backoff_max);
            let dl = deadline.filter(|_| !timed_out);
            let latch = &self.shared.ready_latch;
            tokio::select! {
                () = tokio::time::sleep(wait) => {}
                _ = latch.wait_ready_async() => return,
                () = sleep_until_opt(dl) => {
                    timed_out = true;
                    if self.on_timeout(&last, attempts) {
                        return;
                    }
                    self.start_reporter();
                }
            }
        }
    }

    fn elapsed(&self) -> Duration {
        lock(&self.st).start.elapsed()
    }

    fn log(&self, level: Level, msg: String) {
        self.cfg.log.log(level, msg);
    }

    /// Applies the policy at the timeout; true when the loop must stop
    /// (Go `onInitTimeout`).
    fn on_timeout(&mut self, last: &Attempt, attempts: u32) -> bool {
        let elapsed = self.elapsed();
        lock(&self.st).failure_logged = true;
        match self.cfg.mode {
            Mode::Wait => {
                self.log(Level::Warn, format!(
                    "[quonfig] init: no config after {}. onInitFailure=wait: still blocking startup and retrying indefinitely. {}. Use onInitFailure=fail or continue to bound startup. event=quonfig.init.wait",
                    fmt_seconds(elapsed),
                    last.legs
                ));
                self.set_phase(Phase::WaitPast);
                false
            }
            Mode::Continue => {
                self.log(Level::Error, format!(
                    "[quonfig] init: no config after {}. onInitFailure=continue: STARTING ON CODE DEFAULTS. This instance may disagree with the rest of your fleet. Retrying in background. event=quonfig.init.continue",
                    fmt_seconds(elapsed)
                ));
                self.set_phase(Phase::Background);
                self.decide(Ok(()));
                false
            }
            Mode::Fail => {
                let reason = if last.hung || attempts == 0 {
                    InitErrorReason::Timeout
                } else {
                    InitErrorReason::Unavailable
                };
                self.log(Level::Error, format!(
                    "[quonfig] init FAILED: no config after {}. {}. onInitFailure=fail: returning quonfig::InitError. Options: onInitFailure=wait to keep waiting, onInitFailure=continue to start on code defaults, or raise initTimeout. event=quonfig.init.failed",
                    fmt_seconds(elapsed),
                    last.legs
                ));
                self.decide(Err(InitError::new(
                    reason,
                    elapsed,
                    attempts,
                    last.err.clone(),
                    last.legs.clone(),
                )));
                true
            }
        }
    }

    /// One hedged fetch cycle, summarized (Go `runInitAttempt`).
    async fn attempt(&self, deadline: Option<Instant>) -> Attempt {
        let (out, res) = fetch_cycle(&self.shared, &self.transport, deadline).await;
        let mut a = Attempt {
            installed: out.installed,
            err: res.err(),
            ..Attempt::default()
        };
        if out.installed {
            return a;
        }
        let mut parts = Vec::with_capacity(out.legs.len());
        let mut auth = 0;
        for l in &out.legs {
            let name = if l.index > 0 { "secondary" } else { "primary" };
            let host = self
                .transport
                .base_urls
                .get(l.index)
                .map(|u| super::host_of(u))
                .unwrap_or_default();
            let msg = match &l.err {
                None => "ok".to_owned(),
                Some(e) => leg_error_text(l.status, e),
            };
            parts.push(format!("{name}={host}: {msg}"));
            if l.err.is_some() && super::is_auth_class(l.status) {
                auth += 1;
                if l.index == 0 || a.auth_code == 0 {
                    a.auth_code = l.status;
                }
            }
        }
        a.legs = parts.join("; ");
        a.hung = !out.legs.is_empty()
            && out
                .legs
                .iter()
                .all(|l| l.err.as_ref().is_some_and(|e| e.timed_out));
        a.all_auth = !out.legs.is_empty() && auth == self.transport.base_urls.len();
        a
    }
}

/// Sleeps until `d`, or forever without one.
async fn sleep_until_opt(d: Option<Instant>) {
    match d {
        Some(d) => tokio::time::sleep_until(d).await,
        None => std::future::pending().await,
    }
}

/// The short per-leg error for the log lines (Go `legErrorText`): the
/// status for an HTTP answer, else the transport error's cause.
fn leg_error_text(status: u16, e: &super::LegError) -> String {
    if status != 0 {
        return format!("HTTP {status}");
    }
    if e.timed_out {
        return "timed out".into();
    }
    match e.message.rfind(": ") {
        Some(i) if i + 2 < e.message.len() => e.message[i + 2..].to_owned(),
        _ => e.message.clone(),
    }
}

/// Logs the periodic progress lines and the heal line (Go `initReporter`).
async fn reporter(
    shared: Arc<Shared>,
    st: Arc<Mutex<State>>,
    cad: Cadence,
    timeout: Duration,
    log: Logger,
) {
    let mut last_log = Instant::now();
    let every = cad
        .progress
        .min(cad.wait_progress)
        .min(cad.background)
        .max(Duration::from_millis(1))
        / 5;
    let mut tick = tokio::time::interval(every);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let latch = &shared.ready_latch;
    loop {
        tokio::select! {
            biased;
            w = latch.wait_ready_async() => {
                if !matches!(w, crate::ready::Wake::Ready) {
                    return;
                }
                let (logged, start) = {
                    let s = lock(&st);
                    (s.failure_logged, s.start)
                };
                if logged {
                    let (via, version) = shared.resolved_and_version();
                    log.log(Level::Warn, format!(
                        "[quonfig] init recovered: config loaded after {} via {} (version {version}). Now serving live config. event=quonfig.init.recovered",
                        fmt_seconds(start.elapsed()),
                        if via.unwrap_or(0) > 0 { "secondary" } else { "primary" },
                    ));
                }
                return;
            }
            _ = tick.tick() => {}
        }
        let (attempts, legs, elapsed, phase, phase_at) = {
            let s = lock(&st);
            (
                s.attempts,
                s.legs.clone(),
                s.start.elapsed(),
                s.phase,
                s.phase_at,
            )
        };
        let since = last_log.elapsed();
        match phase {
            Phase::Waiting => {
                if since >= cad.progress && elapsed < timeout {
                    log.log(Level::Warn, format!(
                        "[quonfig] init: still waiting for config ({} elapsed of {}, attempt {attempts}). {legs} event=quonfig.init.waiting",
                        fmt_seconds(elapsed),
                        fmt_timeout(timeout)
                    ));
                    last_log = Instant::now();
                }
            }
            Phase::WaitPast => {
                if since >= cad.wait_progress {
                    log.log(Level::Warn, format!(
                        "[quonfig] init: still blocked waiting for config ({} elapsed, attempt {attempts}). {legs} event=quonfig.init.waiting",
                        go_duration(round_secs(elapsed))
                    ));
                    last_log = Instant::now();
                }
            }
            Phase::Background => {
                let every = if phase_at.elapsed() >= cad.background_slow_from {
                    cad.background_slow
                } else {
                    cad.background
                };
                if since >= every {
                    log.log(Level::Warn, format!(
                        "[quonfig] still not connected to Quonfig delivery ({} since start); serving defaults. {legs} event=quonfig.init.not_connected",
                        go_duration(round_secs(elapsed))
                    ));
                    last_log = Instant::now();
                }
            }
            Phase::Done => return,
        }
    }
}

/// x[0.8, 1.2] (Go `jitter`).
fn jitter(d: Duration) -> Duration {
    d.mul_f64(0.8 + 0.4 * fastrand::f64())
}

/// `%.1fs` (Go `fmtSeconds`).
fn fmt_seconds(d: Duration) -> String {
    format!("{:.1}s", d.as_secs_f64())
}

/// Whole seconds as `Ns`, else Go's `Duration.String` (Go `fmtTimeout`).
pub(crate) fn fmt_timeout(d: Duration) -> String {
    if d.subsec_nanos() == 0 {
        format!("{}s", d.as_secs())
    } else {
        go_duration(d)
    }
}

/// Go `d.Round(time.Second)`.
fn round_secs(d: Duration) -> Duration {
    Duration::from_secs((d.as_secs_f64()).round() as u64)
}

/// Go's `time.Duration.String`: `1h2m3.5s`, `1.5s`, `600ms`, `1.5µs`,
/// `0s`.
pub(crate) fn go_duration(d: Duration) -> String {
    let ns = d.as_nanos();
    if ns == 0 {
        return "0s".into();
    }
    // Trailing zeros trimmed from `whole.frac` with `digits` fraction digits.
    fn frac(v: u128, digits: u32) -> String {
        let div = 10u128.pow(digits);
        let (w, f) = (v / div, v % div);
        if f == 0 {
            return w.to_string();
        }
        let f = format!("{f:0width$}", width = digits as usize);
        format!("{w}.{}", f.trim_end_matches('0'))
    }
    if ns < 1_000 {
        return format!("{ns}ns");
    }
    if ns < 1_000_000 {
        return format!("{}\u{b5}s", frac(ns, 3));
    }
    if ns < 1_000_000_000 {
        return format!("{}ms", frac(ns, 6));
    }
    let secs = ns / 1_000_000_000;
    let sub = ns % 1_000_000_000;
    let (h, m, s) = (secs / 3600, (secs / 60) % 60, secs % 60);
    let mut out = String::new();
    if h > 0 {
        out.push_str(&format!("{h}h"));
    }
    if h > 0 || m > 0 {
        out.push_str(&format!("{m}m"));
    }
    out.push_str(&frac(s * 1_000_000_000 + sub, 9));
    out.push('s');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn go_duration_matches_go() {
        let cases = [
            (Duration::ZERO, "0s"),
            (Duration::from_millis(600), "600ms"),
            (Duration::from_millis(150), "150ms"),
            (Duration::from_millis(1500), "1.5s"),
            (Duration::from_secs(70), "1m10s"),
            (Duration::from_secs(330), "5m30s"),
            (Duration::from_secs(3600), "1h0m0s"),
            (Duration::from_micros(1500), "1.5ms"),
            (Duration::from_nanos(1500), "1.5\u{b5}s"),
            (Duration::from_nanos(15), "15ns"),
        ];
        for (d, want) in cases {
            assert_eq!(go_duration(d), want, "{d:?}");
        }
    }

    #[test]
    fn fmt_timeout_matches_go() {
        assert_eq!(fmt_timeout(Duration::from_secs(10)), "10s");
        assert_eq!(fmt_timeout(Duration::ZERO), "0s");
        assert_eq!(fmt_timeout(Duration::from_millis(600)), "600ms");
        assert_eq!(fmt_seconds(Duration::from_millis(600)), "0.6s");
    }

    #[test]
    fn leg_error_text_is_the_status_or_the_cause() {
        let e = |m: &str, t| super::super::LegError {
            message: m.into(),
            timed_out: t,
        };
        assert_eq!(
            leg_error_text(503, &e("unexpected status 503 from x", false)),
            "HTTP 503"
        );
        assert_eq!(
            leg_error_text(0, &e("fetching configs from x: timed out", true)),
            "timed out"
        );
        assert_eq!(
            leg_error_text(
                0,
                &e(
                    "fetching configs from http://h: error sending request: Connection refused",
                    false
                )
            ),
            "Connection refused"
        );
    }

    #[test]
    fn jitter_stays_within_twenty_percent() {
        for _ in 0..1000 {
            let j = jitter(Duration::from_millis(1000));
            assert!((800..=1200).contains(&j.as_millis()), "{j:?}");
        }
    }
}

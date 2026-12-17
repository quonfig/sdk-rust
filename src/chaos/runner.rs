//! The single-upstream chaos runner (milestone 10b), ported from sdk-go
//! `chaos_test.go`.
//!
//! `scripts/run-chaos.sh` boots toxiproxy (ITD `chaos/start-chaos.sh`) and
//! api-delivery in fixture mode, then runs the `#[ignore]`d
//! [`chaos_single_upstream`] test. It points the seeded `sse` and `http`
//! proxies at that api-delivery and runs every scenario in ITD
//! `chaos/scenarios/` against a fresh client per test, through the proxies.
//!
//! Environment knobs (as sdk-go):
//!   `TOXIPROXY_URL`           admin API base (default `http://127.0.0.1:8474`)
//!   `CHAOS_SSE_PORT`          host SSE proxy port (default 18550)
//!   `CHAOS_HTTP_PORT`         host HTTP proxy port (default 18551)
//!   `CHAOS_API_DELIVERY_URL`  the running api-delivery (required)
//!   `CHAOS_UPSTREAM_HOST`     how toxiproxy reaches api-delivery (default
//!                             `host.docker.internal`)
//!   `CHAOS_ONLY`, `CHAOS_SKIP` comma lists of scenario numbers
//!   `CHAOS_POLL_MS`           expectation poll interval (default 250)

use std::collections::HashMap;
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::events::validate_events;
use super::expr::{EvalCtx, evaluate};
use super::probe::Probe;
use super::scenario::{Event, Inject, Process, ScenarioRun, Setup, parse_scenario};
use super::step::{ExpState, Report, SkipTally, finish, report_expectation, step};
use super::toxiproxy::{
    FailoverPlan, HTTP_PROXY, InjectionState, SSE_PROXY, ToxOp, Toxiproxy, plan_clear,
    plan_failover_inject, plan_inject,
};
use crate::sync::lock;
use crate::{Client, ClientBuilder, OnInitFailure};

/// The init-failure policy and init timeout a scenario's setup asks for;
/// `None` when it sets no `on_init_failure` (Go `chaosInitFailureMode`).
/// An unknown spelling, a missing timeout, or init keys without a mode are
/// errors: the scenario fails rather than run with the usual setup.
pub(crate) fn init_failure_mode(s: &Setup) -> Result<Option<(OnInitFailure, Duration)>, String> {
    let mode = match s.on_init_failure.as_str() {
        "" => {
            // Go `InitTimeoutMs != 0`: an explicit 0 counts as unset.
            if s.init_timeout_ms.is_some_and(|ms| ms != 0) || s.catch_init_failure {
                return Err(
                    "init_timeout_ms/catch_init_failure set without on_init_failure".to_owned(),
                );
            }
            return Ok(None);
        }
        "fail" => OnInitFailure::Fail,
        "wait" => OnInitFailure::Wait,
        "continue" => OnInitFailure::Continue,
        other => return Err(format!("unknown on_init_failure {other:?}")),
    };
    match s.init_timeout_ms {
        Some(ms) if ms > 0 => Ok(Some((mode, Duration::from_millis(ms)))),
        _ => Err(format!(
            "on_init_failure={} needs a positive init_timeout_ms",
            s.on_init_failure
        )),
    }
}

/// How long a test runs: `wall_clock_seconds`, or 30s when it is unset or
/// 0 (Go `if wallClock <= 0 { 30s }`).
pub(crate) fn wall_clock(s: &Setup) -> Duration {
    Duration::from_secs(s.wall_clock_seconds.filter(|&n| n > 0).unwrap_or(30))
}

/// How many times `kill_sse_proxy` blips the SSE proxy and how far apart
/// the blips start; an unset or 0 count is 1 and an unset or 0 interval is
/// 1s, as in Go.
pub(crate) fn kill_plan(p: &Process) -> (u32, Duration) {
    (
        p.count.filter(|&n| n > 0).unwrap_or(1),
        Duration::from_millis(p.interval_ms.filter(|&ms| ms > 0).unwrap_or(1000)),
    )
}

/// `05` for `05-sse-down.yaml`.
pub(crate) fn scenario_number(file: &str) -> &str {
    match file.find('-') {
        Some(i) if i > 0 => &file[..i],
        _ => file,
    }
}

pub(crate) fn split_csv(s: &str) -> Vec<String> {
    s.split(',')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Whether scenario `num` runs under `CHAOS_ONLY` and `CHAOS_SKIP`.
pub(crate) fn selected(num: &str, only: &[String], skip: &[String]) -> bool {
    (only.is_empty() || only.iter().any(|o| o == num)) && !skip.iter().any(|s| s == num)
}

pub(super) fn env_or(k: &str, default: &str) -> String {
    std::env::var(k)
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| default.to_owned())
}

/// The rig every scenario runs on.
struct Rig {
    tp: Toxiproxy,
    http_url: String,
    stream_url: String,
    poll: Duration,
}

/// The chaos events of one test, run on their own threads against the
/// test's t=0. A scenario that ends cancels the events still waiting, so
/// none fires into the next scenario.
pub(crate) struct Events {
    tp: Toxiproxy,
    baseline: Instant,
    injections: Mutex<HashMap<String, InjectionState>>,
    errors: Mutex<Vec<String>>,
    done: (Mutex<bool>, Condvar),
}

impl Events {
    pub(crate) fn new(tp: Toxiproxy) -> Self {
        Self {
            tp,
            baseline: Instant::now(),
            injections: Mutex::default(),
            errors: Mutex::default(),
            done: (Mutex::new(false), Condvar::new()),
        }
    }

    /// Runs `ev` on its own thread at `baseline + at_ms`, unless the
    /// scenario ends first.
    pub(crate) fn schedule(self: &Arc<Self>, ev: Event) -> JoinHandle<()> {
        let events = Arc::clone(self);
        std::thread::spawn(move || {
            if events.wait_until(events.baseline + Duration::from_millis(ev.at_ms)) {
                events.run(&ev);
            }
        })
    }

    /// Applies a failover-rig inject now (the call returns once toxiproxy
    /// has confirmed it, so a pre-init fault is in place before the
    /// client's first fetch) and returns the thread that undoes it after
    /// the alias's own duration, or at once when the scenario ends.
    pub(crate) fn failover_inject(self: &Arc<Self>, inj: &Inject) -> JoinHandle<()> {
        let plan = self.apply_failover(inj);
        let events = Arc::clone(self);
        std::thread::spawn(move || {
            if let Some((plan, at)) = plan {
                events.restore_failover(&plan, at);
            }
        })
    }

    /// Runs a failover-rig inject on its own thread at `baseline + at_ms`,
    /// unless the scenario ends first, then undoes it after its duration.
    pub(crate) fn schedule_failover(self: &Arc<Self>, ev: Event) -> JoinHandle<()> {
        let events = Arc::clone(self);
        std::thread::spawn(move || {
            let Some(inj) = &ev.inject else {
                events.fail(format!("failover event without inject: {ev:?}"));
                return;
            };
            if !events.wait_until(events.baseline + Duration::from_millis(ev.at_ms)) {
                return;
            }
            if let Some((plan, at)) = events.apply_failover(inj) {
                events.restore_failover(&plan, at);
            }
        })
    }

    fn apply_failover(&self, inj: &Inject) -> Option<(FailoverPlan, Instant)> {
        match plan_failover_inject(inj) {
            Ok(plan) => {
                let at = Instant::now() + plan.restore_after;
                self.apply_all(&plan.apply);
                self.log(&format!("inject {inj:?}"));
                Some((plan, at))
            }
            Err(e) => {
                self.fail(e);
                None
            }
        }
    }

    fn restore_failover(&self, plan: &FailoverPlan, at: Instant) {
        // Restore even when the scenario has ended: no fault outlives it.
        let _ = self.wait_until(at);
        self.apply_all(&plan.restore);
        self.log("restore");
    }

    /// The admin-API failures so far.
    pub(crate) fn errors(&self) -> Vec<String> {
        lock(&self.errors).clone()
    }

    /// Sleeps until `at`; false when the scenario ended first.
    fn wait_until(&self, at: Instant) -> bool {
        let (m, cv) = &self.done;
        let mut done = lock(m);
        loop {
            if *done {
                return false;
            }
            let now = Instant::now();
            if now >= at {
                return true;
            }
            done = cv
                .wait_timeout(done, at - now)
                .map_or_else(|p| p.into_inner().0, |(g, _)| g);
        }
    }

    pub(crate) fn cancel(&self) {
        let (m, cv) = &self.done;
        *lock(m) = true;
        cv.notify_all();
    }

    fn log(&self, msg: &str) {
        eprintln!("[{:6}ms] {msg}", self.baseline.elapsed().as_millis());
    }

    fn fail(&self, msg: String) {
        self.log(&format!("ERROR {msg}"));
        lock(&self.errors).push(msg);
    }

    fn apply_all(&self, ops: &[ToxOp]) {
        for op in ops {
            if let Err(e) = self.tp.apply(op) {
                self.fail(e);
            }
        }
    }

    fn run(&self, ev: &Event) {
        if let Some(inj) = &ev.inject {
            match plan_inject(inj) {
                Ok((ops, st)) => {
                    self.apply_all(&ops);
                    if !inj.name.is_empty() {
                        lock(&self.injections).insert(inj.name.clone(), st);
                    }
                    self.log(&format!("inject {inj:?}"));
                }
                Err(e) => self.fail(e),
            }
        } else if let Some(name) = &ev.clear {
            let st = lock(&self.injections).remove(name);
            match st {
                Some(st) => self.apply_all(&plan_clear(&st)),
                None => self.fail(format!("clear {name:?}: nothing injected under that name")),
            }
            self.log(&format!("clear {name}"));
        } else if let Some(p) = &ev.process {
            self.log(&format!("process {p:?}"));
            if p.action != "kill_sse_proxy" {
                self.fail(format!("process: unknown action {:?}", p.action));
                return;
            }
            // Toggle the SSE proxy off briefly `count` times, `interval_ms`
            // apart, so every open connection is forcibly closed.
            let (count, interval) = kill_plan(p);
            let blip = Duration::from_millis(200);
            let mut at = Instant::now();
            for i in 0..count {
                self.apply_all(&[ToxOp::SetEnabled {
                    proxy: SSE_PROXY.to_owned(),
                    enabled: false,
                }]);
                // Re-enable even when the scenario has ended.
                let _ = self.wait_until(at + blip);
                self.apply_all(&[ToxOp::SetEnabled {
                    proxy: SSE_PROXY.to_owned(),
                    enabled: true,
                }]);
                at += interval;
                if i + 1 < count && !self.wait_until(at) {
                    return;
                }
            }
        }
    }
}

/// A builder with the options every chaos client gets (sdk-go
/// `runChaosScenario`): the probe's log capture, the proxied URLs, SSE on,
/// telemetry off, a 10s SSE read deadline, the fallback poller at 30s, and
/// the scenario's `on_config_update`.
fn chaos_builder(probe: &Arc<Probe>, rig: &Rig, setup: &Setup) -> Result<ClientBuilder, String> {
    let mut b = Client::builder()
        .sdk_key("test-backend-key")
        .api_urls([rig.http_url.clone()])
        .sse(true)
        .all_telemetry_disabled()
        .quonfig_user_context(false)
        // Enable Layer 2 fallback polling: 05 and 06 expect it to engage
        // after the default 120s threshold.
        .fallback_poll(true, Duration::from_secs(30))
        // The process environment (QUONFIG_DOMAIN and the like) must not
        // reach the client.
        .with_bootstrap_env(crate::env::BootstrapEnv::Map(Arc::default()));
    b.delivery_hooks = probe.delivery_hooks();
    b.delivery_hooks.stream_url = Some(rig.stream_url.clone());
    // The production SSE read deadline is 90s ("3x the server heartbeat");
    // the rig's api-delivery heartbeats every 1s, so 10s keeps the same
    // mechanism at test cadence. 5s was too tight for 03-latency's 5000ms
    // latency toxic plus the heartbeat (sdk-go, qfg-k9at).
    b.delivery_hooks.sse_read_timeout = Some(Duration::from_secs(10));
    let hook = probe.config_update_hook();
    b = match setup.user_callback.as_str() {
        "" => b.on_config_update(hook),
        // Scenario 10: a panicking callback the SDK's callback thread must
        // catch, log at ERROR and count, without a worker restart. The
        // panic is not caught here: that would defeat the scenario.
        "throw" => b.on_config_update(move || {
            hook();
            panic!("simulated user-callback panic for chaos scenario 10");
        }),
        other => return Err(format!("unknown setup.user_callback {other:?}")),
    };
    Ok(b)
}

/// Runs one test of a scenario file against a fresh client.
fn run_scenario(rig: &Rig, run: &ScenarioRun, tally: &mut SkipTally) -> Report {
    let mut out = Report::default();
    let fail = |mut out: Report, why: String| {
        out.failed = true;
        out.lines
            .push(format!("FAIL  scenario cannot run on this rig: {why}"));
        out
    };

    // Reset the proxies: a prior scenario's toxics would start this one dirty.
    for proxy in [SSE_PROXY, HTTP_PROXY] {
        if let Err(e) = rig
            .tp
            .clear_toxics(proxy)
            .and_then(|()| rig.tp.set_enabled(proxy, true))
        {
            return fail(out, e);
        }
    }

    match validate_events(&run.chaos) {
        Err(e) => return fail(out, e),
        Ok(Some(reason)) => {
            out.lines.push(format!("SKIPPED: {reason}"));
            return out;
        }
        Ok(None) => {}
    }
    let init_mode = match init_failure_mode(&run.setup) {
        Ok(m) => m,
        Err(e) => return fail(out, e),
    };
    if run.setup.on_init_failure == "fail" && run.setup.catch_init_failure {
        // ITD chaos/README "Init-failure vocabulary"; init-failure design,
        // Decisions 4.
        out.lines.push(
            "SKIPPED: sdk-rust's OnInitFailure::Fail returns BuildError::Init and no client object, so there is no caught client to heal"
                .to_owned(),
        );
        return out;
    }

    let probe = Probe::new();
    let builder = match chaos_builder(&probe, rig, &run.setup) {
        Ok(b) => b,
        Err(e) => return fail(out, e),
    };

    let mut events = Events::new(rig.tp.clone());

    // Timeline rule 2 (ITD chaos/README): for an init-failure scenario t=0
    // is taken before the init call, an at_ms=0 outage is in place before
    // the first fetch, and the init call runs on its own thread so the
    // expectations tick while it blocks.
    let mut scheduled: Vec<Event> = run.chaos.clone();
    let mut init_done: Option<mpsc::Receiver<()>> = None;
    if let Some((mode, timeout)) = init_mode {
        scheduled.clear();
        for ev in &run.chaos {
            if ev.inject.is_some() && ev.at_ms == 0 {
                events.run(ev);
            } else {
                scheduled.push(ev.clone());
            }
        }
        let builder = builder.init_timeout(timeout).on_init_failure(mode);
        events.baseline = Instant::now();
        probe.set_init_state("pending");
        let (tx, rx) = mpsc::channel();
        let p = Arc::clone(&probe);
        let baseline = events.baseline;
        std::thread::spawn(move || {
            match builder.build() {
                Ok(c) => {
                    p.bind_returned_client(c);
                    eprintln!("[{:6}ms] init returned", baseline.elapsed().as_millis());
                }
                Err(e) => {
                    p.set_init_state("raised");
                    eprintln!("[{:6}ms] init raised: {e}", baseline.elapsed().as_millis());
                }
            }
            let _ = tx.send(());
        });
        init_done = Some(rx);
    } else {
        let builder = builder
            .init_timeout(Duration::from_secs(15))
            .on_init_failure(OnInitFailure::Continue);
        match builder.build() {
            Ok(c) => probe.set_client(Some(c)),
            Err(e) => eprintln!(
                "client init failed: {e} — continuing (the scenario may still observe disconnected state)"
            ),
        }
        events.baseline = Instant::now();
    }

    let events = Arc::new(events);
    let threads: Vec<JoinHandle<()>> = scheduled
        .into_iter()
        .map(|ev| events.schedule(ev))
        .collect();

    let states = evaluate_expectations(&probe, run, events.baseline, rig.poll);

    events.cancel();
    for t in threads {
        if t.join().is_err() {
            out.failed = true;
            out.lines
                .push("FAIL  a chaos event thread panicked".to_owned());
        }
    }
    for e in &events.errors() {
        out.failed = true;
        out.lines.push(format!("FAIL  chaos event: {e}"));
    }
    if let Some(rx) = init_done {
        if rx.recv_timeout(Duration::from_secs(10)).is_err() {
            out.failed = true;
            out.lines
                .push("FAIL  init call still blocked at scenario end".to_owned());
        }
    }

    summarize(&mut out, tally, &states, &probe);
    if let Ok(c) = probe.client() {
        c.close();
    }
    probe.set_client(None);
    out
}

/// Ticks every expectation of `run` every `poll` from `baseline` until all
/// are terminal or the wall clock runs out, then finishes the rest: still
/// open is a FAIL, or NOT_APPLICABLE under Timeline rule 5.
pub(super) fn evaluate_expectations(
    probe: &Arc<Probe>,
    run: &ScenarioRun,
    baseline: Instant,
    poll: Duration,
) -> Vec<ExpState> {
    let deadline = baseline + wall_clock(&run.setup);
    let mut states: Vec<ExpState> = run
        .expectations
        .iter()
        .cloned()
        .map(ExpState::new)
        .collect();
    let mut tick = 0u32;
    loop {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let elapsed = now - baseline;
        let rs = probe.runner_state();
        for s in &mut states {
            let assert = s.exp.assert.clone();
            step(s, elapsed, &rs, |rise| {
                evaluate(
                    &assert,
                    &mut EvalCtx {
                        probe,
                        rise: Some(rise),
                    },
                )
            });
        }
        if states.iter().all(ExpState::terminal) {
            break;
        }
        tick += 1;
        let next = baseline + poll * tick;
        if let Some(d) = next.checked_duration_since(Instant::now()) {
            std::thread::sleep(d);
        }
    }
    // Anything still not terminal is a FAIL, or NOT_APPLICABLE under
    // Timeline rule 5.
    for s in &mut states {
        finish(s);
    }

    states
}

/// Appends each expectation's verdict, the scenario summary and, when the
/// scenario failed, the last SDK log lines.
pub(super) fn summarize(
    out: &mut Report,
    tally: &mut SkipTally,
    states: &[ExpState],
    probe: &Probe,
) {
    let (mut pass, mut failed, mut skipped, mut na) = (0, 0, 0, 0);
    for (i, s) in states.iter().enumerate() {
        match s.verdict() {
            super::expr::Verdict::Pass => pass += 1,
            super::expr::Verdict::Skipped => skipped += 1,
            super::expr::Verdict::NotApplicable => na += 1,
            _ => failed += 1,
        }
        report_expectation(out, tally, i, s);
    }
    out.lines.push(format!(
        "scenario summary: {pass} passed, {failed} failed, {skipped} skipped, {na} not applicable ({})",
        probe.summary()
    ));
    if out.failed {
        let logs = probe.log_lines();
        out.lines
            .push(format!("last SDK log lines ({} captured):", logs.len()));
        for (level, msg) in logs.iter().skip(logs.len().saturating_sub(60)) {
            out.lines.push(format!("  {level} {msg}"));
        }
    }
}

/// Runs every test of every scenario file under ITD `dir` that
/// `CHAOS_ONLY`/`CHAOS_SKIP` select, through `run_one`, and fails when any
/// failed or none was selected.
pub(super) fn run_scenario_files(
    dir: &[&str],
    mut run_one: impl FnMut(&ScenarioRun, &mut SkipTally) -> Report,
) {
    let dir = crate::testitd::itd_path(dir);
    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("read {}: {e}", dir.display()))
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "yaml"))
        .collect();
    files.sort();
    let only = split_csv(&std::env::var("CHAOS_ONLY").unwrap_or_default());
    let skip = split_csv(&std::env::var("CHAOS_SKIP").unwrap_or_default());

    let mut tally = SkipTally::default();
    let mut failures = Vec::new();
    let mut ran = 0;
    for file in files {
        let base = file
            .file_name()
            .map(|f| f.to_string_lossy().into_owned())
            .unwrap_or_default();
        if !selected(scenario_number(&base), &only, &skip) {
            continue;
        }
        let yaml = std::fs::read_to_string(&file)
            .unwrap_or_else(|e| panic!("read {}: {e}", file.display()));
        // A file that does not parse fails on its own, as Go's per-file
        // t.Fatalf does; the later scenarios still run.
        let scenario = match parse_scenario(&yaml) {
            Ok(s) => s,
            Err(e) => {
                ran += 1;
                eprintln!("--- FAIL: {base}: parse: {e}");
                failures.push(format!("{base} (parse: {e})"));
                continue;
            }
        };
        for run in &scenario.tests {
            ran += 1;
            eprintln!("=== RUN {base} / {}", run.name);
            let report = run_one(run, &mut tally);
            for l in &report.lines {
                eprintln!("    {l}");
            }
            let verdict = if report.failed { "FAIL" } else { "ok" };
            eprintln!("--- {verdict}: {base} / {}", run.name);
            if report.failed {
                failures.push(format!("{base} / {}", run.name));
            }
        }
    }
    let mut end = Report::default();
    tally.report(&mut end);
    for l in &end.lines {
        eprintln!("{l}");
    }
    assert!(ran > 0, "CHAOS_ONLY/CHAOS_SKIP selected no scenario");
    assert!(
        failures.is_empty(),
        "{} chaos test(s) failed:\n  {}",
        failures.len(),
        failures.join("\n  ")
    );
}

fn port_of(url: &str) -> u16 {
    let rest = url.rsplit_once(':').map_or("", |(_, r)| r);
    let rest = rest.split(['/', '?']).next().unwrap_or_default();
    rest.parse()
        .unwrap_or_else(|e| panic!("no port in URL {url:?}: {e}"))
}

#[test]
#[ignore = "chaos: needs toxiproxy and api-delivery; run scripts/run-chaos.sh"]
fn chaos_single_upstream() {
    let tp = Toxiproxy::new(&env_or("TOXIPROXY_URL", "http://127.0.0.1:8474"));
    // Fail, never skip: an ignored test runs only when asked for, so a
    // missing toxiproxy is a broken rig, not a reason to pass.
    tp.ping().unwrap_or_else(|e| {
        panic!(
            "toxiproxy not reachable ({e}); run integration-test-data/chaos/start-chaos.sh first"
        )
    });
    let api = std::env::var("CHAOS_API_DELIVERY_URL")
        .expect("CHAOS_API_DELIVERY_URL is not set; scripts/run-chaos.sh starts api-delivery");

    // Point the seeded proxies at our api-delivery. Toxiproxy runs in a
    // container and reaches the host through host.docker.internal.
    let upstream = format!(
        "{}:{}",
        env_or("CHAOS_UPSTREAM_HOST", "host.docker.internal"),
        port_of(&api)
    );
    tp.upsert_proxy(SSE_PROXY, "0.0.0.0:18550", &upstream)
        .unwrap_or_else(|e| panic!("{e}"));
    tp.upsert_proxy(HTTP_PROXY, "0.0.0.0:18551", &upstream)
        .unwrap_or_else(|e| panic!("{e}"));

    let poll_ms: u64 = env_or("CHAOS_POLL_MS", "250").parse().unwrap_or(250);
    let rig = Rig {
        tp,
        http_url: format!("http://127.0.0.1:{}", env_or("CHAOS_HTTP_PORT", "18551")),
        stream_url: format!("http://127.0.0.1:{}", env_or("CHAOS_SSE_PORT", "18550")),
        poll: Duration::from_millis(poll_ms.max(1)),
    };

    run_scenario_files(&["chaos", "scenarios"], |run, tally| {
        run_scenario(&rig, run, tally)
    });
}

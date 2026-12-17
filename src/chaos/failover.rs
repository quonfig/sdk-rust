//! The failover and canonical-ordering chaos rigs (milestone 10c), ported
//! from sdk-go `failover_chaos_test.go`.
//!
//! `scripts/run-failover-chaos.sh` boots toxiproxy (ITD
//! `chaos/start-chaos.sh`) and builds api-delivery, then runs the two
//! `#[ignore]`d tests here. Unlike the single-upstream rig, each test spawns
//! its own api-delivery fixture upstream(s):
//!
//! - [`chaos_failover`] drives ITD `chaos/scenarios-failover/` (f01-f05)
//!   against ONE upstream behind the primary (`http`) and `secondary`
//!   proxies. Faults hit the primary leg (or the SSE leg in f05); the client
//!   must resolve off the secondary, fast, and SSE must not repoint.
//! - [`chaos_ordering`] drives ITD `chaos/scenarios-ordering/` (o01-o05)
//!   against TWO upstreams pinned per scenario to the generations its
//!   `setup.upstreams` names. A background `refresh()` loop models ongoing
//!   config polling, so the reject-older install guard is exercised on the
//!   failover/refresh install path.
//!
//! Environment knobs:
//!   `TOXIPROXY_URL`            admin API base (default `http://127.0.0.1:8474`)
//!   `CHAOS_API_DELIVERY_BIN`   the built api-delivery server (required)
//!   `CHAOS_SDK_KEYS_FILE`      api-delivery's `testdata/fixture-sdk-keys.json` (required)
//!   `CHAOS_UPSTREAM_HOST`      how toxiproxy reaches the upstreams (default
//!                              `host.docker.internal`)
//!   `CHAOS_ONLY`, `CHAOS_SKIP` comma lists of scenario numbers (`f02,o03`)
//!   `CHAOS_POLL_MS`            expectation poll interval (default 200, as Go)

use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::Arc;
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::events::validate_failover_events;
use super::probe::Probe;
use super::runner::{Events, env_or, evaluate_expectations, run_scenario_files, summarize};
use super::scenario::{Event, Inject, ScenarioRun, Setup, Upstream};
use super::step::{Report, SkipTally};
use super::toxiproxy::{HTTP_PROXY, SECONDARY_PROXY, SSE_PROXY, Toxiproxy};
use crate::{Client, ClientBuilder, OnInitFailure};

/// Host ports the launcher maps the seeded proxies to (ITD
/// `chaos/docker-compose.yml`).
const PRIMARY_PORT: u16 = 18551;
const SECONDARY_PORT: u16 = 18552;
const SSE_PORT: u16 = 18550;
/// The rig's init budget (Go `rigInitTimeout`).
const INIT_TIMEOUT: Duration = Duration::from_secs(8);
/// How often the ordering rig refreshes (Go's 750ms ticker).
const REFRESH_EVERY: Duration = Duration::from_millis(750);

/// The injects that must be in place before the client's first fetch
/// (`at_ms` 0), and the events scheduled after t=0. Applying the at-0
/// faults first closes the race in which the primary answers before its
/// fault lands (sdk-go, sdk-ruby: pre-init/scheduled partition).
pub(crate) fn split_pre_init(events: &[Event]) -> (Vec<Inject>, Vec<Event>) {
    let mut pre = Vec::new();
    let mut scheduled = Vec::new();
    for ev in events {
        match &ev.inject {
            Some(inj) if ev.at_ms == 0 => pre.push(inj.clone()),
            _ => scheduled.push(ev.clone()),
        }
    }
    (pre, scheduled)
}

/// The primary and secondary generations of an ordering scenario; `(0, 0)`
/// (api-delivery's default) for the failover rig, which names none.
pub(crate) fn upstream_generations(ups: &[Upstream]) -> Result<(i64, i64), String> {
    let (mut primary, mut secondary) = (0, 0);
    for u in ups {
        match u.role.as_str() {
            "primary" => primary = u.generation,
            "secondary" => secondary = u.generation,
            other => return Err(format!("setup.upstreams: unknown role {other:?}")),
        }
    }
    Ok((primary, secondary))
}

/// Whether the scenario keeps a live stream (Go: `sse_endpoint` set and not
/// `disabled`).
pub(crate) fn sse_enabled(s: &Setup) -> bool {
    !s.sse_endpoint.is_empty() && s.sse_endpoint != "disabled"
}

/// A spawned fixture-mode api-delivery, killed when dropped.
struct UpstreamProc {
    child: Child,
}

impl Drop for UpstreamProc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// What every scenario of both rigs shares.
struct Rig {
    tp: Toxiproxy,
    binary: PathBuf,
    fixture_dir: PathBuf,
    keys_file: PathBuf,
    upstream_host: String,
    poll: Duration,
}

impl Rig {
    fn from_env() -> Self {
        let tp = Toxiproxy::new(&env_or("TOXIPROXY_URL", "http://127.0.0.1:8474"));
        // Fail, never skip: an ignored test runs only when asked for.
        tp.ping().unwrap_or_else(|e| {
            panic!(
                "toxiproxy not reachable ({e}); run integration-test-data/chaos/start-chaos.sh first"
            )
        });
        let path_env = |k: &str| {
            let p = PathBuf::from(std::env::var(k).unwrap_or_else(|_| {
                panic!("{k} is not set; scripts/run-failover-chaos.sh sets it")
            }));
            assert!(p.exists(), "{k}={} does not exist", p.display());
            p
        };
        let poll_ms: u64 = env_or("CHAOS_POLL_MS", "200").parse().unwrap_or(200);
        Self {
            tp,
            binary: path_env("CHAOS_API_DELIVERY_BIN"),
            fixture_dir: crate::testitd::itd_path(&["data", "integration-tests"]),
            keys_file: path_env("CHAOS_SDK_KEYS_FILE"),
            upstream_host: env_or("CHAOS_UPSTREAM_HOST", "host.docker.internal"),
            poll: Duration::from_millis(poll_ms.max(1)),
        }
    }

    /// Starts a fixture-mode api-delivery on a free port, pinned to
    /// `generation` (`FIXTURE_GENERATION`), and waits for it to listen.
    fn spawn_upstream(&self, generation: i64) -> Result<(UpstreamProc, u16), String> {
        let port = free_port()?;
        let child = Command::new(&self.binary)
            .env("PORT", port.to_string())
            .env("FIXTURE_DIR", &self.fixture_dir)
            .env("SDK_KEYS_FILE", &self.keys_file)
            .env("QUONFIG_ENVIRONMENT", "development")
            // The SSE read deadline in f05 is 5s; heartbeat faster.
            .env("SSE_HEARTBEAT_INTERVAL", "1s")
            .env("FIXTURE_GENERATION", generation.to_string())
            .spawn()
            .map_err(|e| format!("start api-delivery on :{port}: {e}"))?;
        let proc = UpstreamProc { child };
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            if TcpStream::connect_timeout(&addr, Duration::from_millis(200)).is_ok() {
                std::thread::sleep(Duration::from_millis(100));
                return Ok((proc, port));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Err(format!(
            "api-delivery (gen={generation}) did not start on :{port} within 15s"
        ))
    }

    /// Repoints the seeded proxies at the spawned upstream(s). The SSE leg
    /// always tracks the primary upstream: failover is HTTP-only.
    fn point_proxies(&self, primary: u16, secondary: u16) -> Result<(), String> {
        let up = |port: u16| format!("{}:{port}", self.upstream_host);
        self.tp
            .upsert_proxy(HTTP_PROXY, &format!("0.0.0.0:{PRIMARY_PORT}"), &up(primary))?;
        self.tp.upsert_proxy(
            SECONDARY_PROXY,
            &format!("0.0.0.0:{SECONDARY_PORT}"),
            &up(secondary),
        )?;
        self.tp
            .upsert_proxy(SSE_PROXY, &format!("0.0.0.0:{SSE_PORT}"), &up(primary))
    }
}

/// An unused local TCP port. The upstream binds it a moment later; the race
/// is fine for per-scenario test upstreams (as Go `freePort`).
fn free_port() -> Result<u16, String> {
    let l = TcpListener::bind("127.0.0.1:0").map_err(|e| format!("allocate free port: {e}"))?;
    l.local_addr()
        .map(|a| a.port())
        .map_err(|e| format!("allocate free port: {e}"))
}

/// A client pointed at [primary, secondary] with the rig's options (sdk-go
/// `runRigScenario`): telemetry off, an 8s init budget that continues on
/// failure, the fallback poller off so install accounting (o01, o04) is
/// deterministic, and SSE only when the scenario asks for it.
fn rig_builder(probe: &Arc<Probe>, setup: &Setup) -> ClientBuilder {
    let sse = sse_enabled(setup);
    let mut b = Client::builder()
        .sdk_key("test-backend-key")
        .api_urls([
            format!("http://127.0.0.1:{PRIMARY_PORT}"),
            format!("http://127.0.0.1:{SECONDARY_PORT}"),
        ])
        .all_telemetry_disabled()
        .quonfig_user_context(false)
        .init_timeout(INIT_TIMEOUT)
        .on_init_failure(OnInitFailure::Continue)
        .sse(sse)
        .fallback_poll(false, Duration::ZERO)
        // The process environment must not reach the client.
        .with_bootstrap_env(crate::env::BootstrapEnv::Map(Arc::default()))
        .on_config_update(probe.config_update_hook());
    b.delivery_hooks = probe.delivery_hooks();
    if sse {
        b.delivery_hooks.stream_url = Some(format!("http://127.0.0.1:{SSE_PORT}"));
        b.delivery_hooks.sse_read_timeout = Some(Duration::from_secs(5));
    }
    b
}

/// Calls `refresh()` every 750ms until stopped (Go's Refresh ticker).
fn refresh_loop(client: Client) -> (mpsc::Sender<()>, JoinHandle<()>) {
    let (stop, rx) = mpsc::channel::<()>();
    let t = std::thread::spawn(move || {
        while let Err(mpsc::RecvTimeoutError::Timeout) = rx.recv_timeout(REFRESH_EVERY) {
            let _ = client.refresh();
        }
    });
    (stop, t)
}

/// Runs one test against a fresh client on the rig: pre-init faults first,
/// then the client, then the scheduled faults and (for the ordering rig) the
/// refresh loop, while the expectations tick.
fn run_rig_scenario(
    rig: &Rig,
    run: &ScenarioRun,
    drive_refresh: bool,
    tally: &mut SkipTally,
) -> Report {
    let mut out = Report::default();
    let fail = |mut out: Report, why: String| {
        out.failed = true;
        out.lines
            .push(format!("FAIL  scenario cannot run on this rig: {why}"));
        out
    };

    // Start clean: no leftover toxics, every leg enabled.
    for proxy in [HTTP_PROXY, SECONDARY_PROXY, SSE_PROXY] {
        if let Err(e) = rig
            .tp
            .clear_toxics(proxy)
            .and_then(|()| rig.tp.set_enabled(proxy, true))
        {
            return fail(out, e);
        }
    }
    if let Err(e) = validate_failover_events(&run.chaos) {
        return fail(out, e);
    }

    let probe = Probe::new();
    let builder = rig_builder(&probe, &run.setup);

    let (pre, scheduled) = split_pre_init(&run.chaos);
    let pre_events = Arc::new(Events::new(rig.tp.clone()));
    // Each returns once toxiproxy confirmed the fault, so it is in place
    // before the client's first fetch.
    let mut threads: Vec<JoinHandle<()>> =
        pre.iter().map(|i| pre_events.failover_inject(i)).collect();

    match builder.build() {
        Ok(c) => probe.set_client(Some(c)),
        Err(e) => eprintln!(
            "client init returned: {e} — continuing (the scenario may still observe the failure)"
        ),
    }

    // t=0 is when init returns, as in Go.
    let events = Arc::new(Events::new(rig.tp.clone()));
    let baseline = Instant::now();
    threads.extend(scheduled.into_iter().map(|ev| events.schedule_failover(ev)));
    let refresher = match probe.client() {
        Ok(c) if drive_refresh => Some(refresh_loop(c)),
        _ => None,
    };

    let states = evaluate_expectations(&probe, run, baseline, rig.poll);

    if let Some((stop, t)) = refresher {
        drop(stop);
        if t.join().is_err() {
            out.failed = true;
            out.lines
                .push("FAIL  the refresh thread panicked".to_owned());
        }
    }
    pre_events.cancel();
    events.cancel();
    for t in threads {
        if t.join().is_err() {
            out.failed = true;
            out.lines
                .push("FAIL  a chaos event thread panicked".to_owned());
        }
    }
    for e in pre_events.errors().iter().chain(&events.errors()) {
        out.failed = true;
        out.lines.push(format!("FAIL  chaos event: {e}"));
    }

    summarize(&mut out, tally, &states, &probe);
    if let Ok(c) = probe.client() {
        c.close();
    }
    probe.set_client(None);
    out
}

#[test]
#[ignore = "chaos: needs toxiproxy and api-delivery; run scripts/run-failover-chaos.sh"]
fn chaos_failover() {
    let rig = Rig::from_env();
    // One upstream behind both HTTP legs and the SSE leg: identical content
    // proves failover routing, not divergent data (that is the ordering rig).
    let (_upstream, port) = rig.spawn_upstream(0).unwrap_or_else(|e| panic!("{e}"));
    rig.point_proxies(port, port)
        .unwrap_or_else(|e| panic!("{e}"));
    run_scenario_files(&["chaos", "scenarios-failover"], |run, tally| {
        run_rig_scenario(&rig, run, false, tally)
    });
}

#[test]
#[ignore = "chaos: needs toxiproxy and api-delivery; run scripts/run-failover-chaos.sh"]
fn chaos_ordering() {
    let rig = Rig::from_env();
    run_scenario_files(&["chaos", "scenarios-ordering"], |run, tally| {
        let fail = |why: String| Report {
            failed: true,
            lines: vec![format!("FAIL  scenario cannot run on this rig: {why}")],
        };
        let (pg, sg) = match upstream_generations(&run.setup.upstreams) {
            Ok(g) => g,
            Err(e) => return fail(e),
        };
        // Fresh upstreams per scenario on fresh ports, dropped (killed) when
        // the scenario ends, so one scenario's generations never leak into
        // the next.
        let ups = rig
            .spawn_upstream(pg)
            .and_then(|p| rig.spawn_upstream(sg).map(|s| (p, s)));
        let ((_p, pport), (_s, sport)) = match ups {
            Ok(u) => u,
            Err(e) => return fail(e),
        };
        if let Err(e) = rig.point_proxies(pport, sport) {
            return fail(e);
        }
        run_rig_scenario(&rig, run, true, tally)
    });
}

//! Runner for the canonical SDK benchmark workload, integration-test-data
//! `bench/` (plan section 8, "Bench"; milestone 11), following ITD
//! `bench/README.md`. sdk-go's `bench_itd_test.go` is the model.
//!
//! Not a CI gate: wall-clock time on shared machines is too noisy. The PR
//! gate is the allocation ceilings in `tests/alloc.rs`.
//!
//! Two modes:
//!
//! - `cargo bench -p quonfig-conformance --bench itd` (what
//!   `scripts/bench.sh` runs): the full run. Correctness check, telemetry
//!   sink check, then per scenario x case x telemetry x context mode a
//!   warmup and five measured runs of at least one second each, one JSON
//!   line per combination.
//! - `cargo test -p quonfig-conformance --bench itd` (no `--bench`
//!   argument): the quick self-check `test.yaml` runs on every PR. The
//!   correctness check and one short timed run per line, no sink wait, no
//!   output file.
//!
//! Only the public client is used: the datadir loader, `global_context`,
//! the typed getters, `all_telemetry_disabled` for telemetry `off`, and
//! `sdk_key` + `telemetry_url` (a local sink) for telemetry `default`. The
//! one test seam is `bootstrap_env` with an empty map, so the process env
//! (`QUONFIG_BACKEND_SDK_KEY` and friends) cannot change the run; sdk-go
//! clears the same variables with `t.Setenv`.
//!
//! Beyond the ITD scenarios, one more line pair: scenario `many-contexts`,
//! case `distinct`. Every operation reads `bench.flag.targeted` with a
//! context no earlier operation used (`user.key` = `many-<n>`), so
//! telemetry `default` pays its full per-context cost (shape, example
//! context and dedupe) on every read instead of hitting the dedupe set.
//! It is not in ITD, so it is not comparable across SDKs, and its lines
//! never go into `QUONFIG_BENCH_OUT`: that file stays exactly the ITD
//! lines (`bench/README.md` "Output"), so cross-SDK tooling that joins on
//! scenario and case sees no stray row. They go to
//! `QUONFIG_BENCH_EXTRA_OUT` when set, else to stderr prefixed `extra: `.
//!
//! Environment:
//!
//! - `QUONFIG_ITD_DIR`: integration-test-data checkout (default
//!   `../integration-test-data` next to sdk-rust).
//! - `QUONFIG_BENCH_OUT=<file>`: ITD JSON lines go here (default stdout).
//! - `QUONFIG_BENCH_EXTRA_OUT=<file>`: the non-ITD `many-contexts` JSON
//!   lines go here (default: stderr, prefixed `extra: `).
//! - `QUONFIG_BENCH_ONLY=<scenario>`: run one scenario.
//! - `QUONFIG_BENCH_SDK_VERSION`, `QUONFIG_BENCH_CPU`,
//!   `QUONFIG_BENCH_RUNTIME`: the `sdk_version`, `cpu` and `runtime`
//!   fields (`scripts/bench.sh` fills them in).
//!
//! Allocations are exact: a counting global allocator counts every
//! allocation in the process while a measured run is in progress, the
//! SDK's background threads included, as Go's `MemAllocs` does.

// The counting allocator is the one unsafe item in this file.
#![allow(unsafe_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::HashMap;
use std::hint::black_box;
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use quonfig::test_hooks::{BootstrapEnv, TelemetryStub};
use quonfig::{Client, ContextValue, Contexts, EvalError};
use quonfig_conformance::bench::{
    BENCH_SDK_KEY, BenchLine, Case, ContextBuilder, Expected, Getter, ReadResult, Scenario,
    expected_ok, load_scenarios, median, rfc3339_utc, round1,
};

struct Counting;

static COUNTING: AtomicBool = AtomicBool::new(false);
static ALLOCS: AtomicU64 = AtomicU64::new(0);
static BYTES: AtomicU64 = AtomicU64::new(0);

fn bump(bytes: usize) {
    if COUNTING.load(Ordering::Relaxed) {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        BYTES.fetch_add(bytes as u64, Ordering::Relaxed);
    }
}

// SAFETY: every method forwards to `System` unchanged; the counter only
// touches atomics, which never allocate.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        bump(layout.size());
        // SAFETY: same contract as the caller's.
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        bump(layout.size());
        // SAFETY: same contract as the caller's.
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        bump(new_size);
        // SAFETY: same contract as the caller's.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: same contract as the caller's.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

const MEASURED_RUNS: usize = 5;
/// Every measured run lasts at least this long (README: at least 1 s).
const MIN_RUN: Duration = Duration::from_secs(1);
/// Aim a little above `MIN_RUN`, as sdk-go's `-benchtime=1200ms`.
const TARGET_RUN: Duration = Duration::from_millis(1200);
/// README: warm up for at least 10,000 operations.
const MIN_WARMUP_OPS: u64 = 10_000;
/// How long to wait for the telemetry sinks: the default sync interval
/// (60 s) plus margin, as sdk-go.
const SINK_WAIT: Duration = Duration::from_secs(75);

const MANY_CONTEXTS: &str = "many-contexts";

/// One timed run of `n` operations.
struct Run {
    n: u64,
    elapsed: Duration,
    allocs: u64,
    bytes: u64,
}

type Loop<'a> = Box<dyn FnMut(u64) + 'a>;

fn run_once(f: &mut Loop<'_>, n: u64) -> Run {
    ALLOCS.store(0, Ordering::Relaxed);
    BYTES.store(0, Ordering::Relaxed);
    COUNTING.store(true, Ordering::SeqCst);
    let start = Instant::now();
    f(n);
    let elapsed = start.elapsed();
    COUNTING.store(false, Ordering::SeqCst);
    Run {
        n,
        elapsed,
        allocs: ALLOCS.load(Ordering::Relaxed),
        bytes: BYTES.load(Ordering::Relaxed),
    }
}

/// Grows `n` until one run lasts at least `target`, the way Go's
/// `testing.Benchmark` does, and returns that run.
fn benchmark(f: &mut Loop<'_>, target: Duration) -> Run {
    let mut n: u64 = 1;
    loop {
        let r = run_once(f, n);
        if r.elapsed >= target || n >= 1_000_000_000 {
            return r;
        }
        let prev = r.elapsed.as_nanos().max(1);
        let goal = target.as_nanos() * u128::from(n) * 6 / 5 / prev;
        let next = u64::try_from(goal).unwrap_or(u64::MAX);
        n = next.min(n.saturating_mul(100)).max(n + 1);
    }
}

/// The client for one scenario and telemetry setting.
struct Target {
    scenario: Scenario,
    telemetry: &'static str,
    client: Client,
    sink: Option<TelemetryStub>,
}

fn build_client(
    workspace: &std::path::Path,
    environment: &str,
    sc: &Scenario,
    sink: Option<&TelemetryStub>,
) -> Client {
    let mut b = Client::builder()
        .bootstrap_env(BootstrapEnv::from_map(HashMap::new()))
        .datadir(workspace)
        .environment(environment)
        .quonfig_user_context(false);
    if let Some(g) = &sc.global_context {
        b = b.global_context(ContextBuilder::new(g).build());
    }
    b = match sink {
        None => b.all_telemetry_disabled(),
        Some(s) => b.sdk_key(BENCH_SDK_KEY).telemetry_url(s.url()),
    };
    b.build()
        .unwrap_or_else(|e| panic!("{}: build the client: {e}", sc.id))
}

/// The synthetic `many-contexts` scenario (not in ITD).
fn many_contexts_scenario() -> Scenario {
    Scenario {
        id: MANY_CONTEXTS.into(),
        key: "bench.flag.targeted".into(),
        getter: Getter::Bool,
        global_context: None,
        headline_case: "distinct".into(),
        cases: vec![Case {
            id: "distinct".into(),
            // Read by nothing: the loop builds its own contexts.
            context: None,
            expected: Expected {
                value: Some(serde_json::Value::Bool(false)),
                ..Expected::default()
            },
        }],
    }
}

/// The `n`-th distinct context of `many-contexts`: a user no rule lists,
/// in no segment, outside the rollout countries, so the flag is false.
fn many_context(n: u64) -> Contexts {
    Contexts::new().with(
        "user",
        [
            ("key", ContextValue::from(format!("many-{n}"))),
            ("country", ContextValue::from("DE")),
            ("plan", ContextValue::from("free")),
        ],
    )
}

/// One read through the `Result` getter, for the correctness check.
fn read(client: &Client, sc: &Scenario, ctx: Option<&Contexts>) -> ReadResult {
    let r = match sc.getter {
        Getter::Bool => client
            .get_bool(&sc.key, ctx)
            .map(|v| v.map(serde_json::Value::Bool)),
        Getter::String => client
            .get_string(&sc.key, ctx)
            .map(|v| v.map(serde_json::Value::String)),
    };
    match r {
        Ok(Some(v)) => ReadResult::Value(v),
        Ok(None) => ReadResult::NoValue,
        Err(EvalError::NotFound) => ReadResult::NotFound,
        Err(e) => ReadResult::Error(e.to_string()),
    }
}

/// The timed body for one case and context mode: the `_or` getter (the
/// primary getter; `miss` passes `false` as the README asks), called
/// directly so the loop measures only the read.
fn bench_loop<'a>(client: &'a Client, sc: &Scenario, case: &Case, mode: &str) -> Loop<'a> {
    let key = sc.key.clone();
    if sc.id == MANY_CONTEXTS {
        let mut i: u64 = 1 << 32;
        return Box::new(move |n| {
            for _ in 0..n {
                i += 1;
                black_box(client.get_bool_or(&key, Some(&many_context(i)), false));
            }
        });
    }
    let builder = case.context.as_ref().map(ContextBuilder::new);
    match (sc.getter, mode) {
        (Getter::Bool, "per_call") => {
            let b = builder.expect("per_call has a context");
            Box::new(move |n| {
                for _ in 0..n {
                    black_box(client.get_bool_or(&key, Some(&b.build()), false));
                }
            })
        }
        (Getter::String, "per_call") => {
            let b = builder.expect("per_call has a context");
            Box::new(move |n| {
                for _ in 0..n {
                    black_box(client.get_string_or(&key, Some(&b.build()), ""));
                }
            })
        }
        (Getter::Bool, _) => {
            let ctx = builder.map(|b| b.build());
            Box::new(move |n| {
                for _ in 0..n {
                    black_box(client.get_bool_or(&key, ctx.as_ref(), false));
                }
            })
        }
        (Getter::String, _) => {
            let ctx = builder.map(|b| b.build());
            Box::new(move |n| {
                for _ in 0..n {
                    black_box(client.get_string_or(&key, ctx.as_ref(), ""));
                }
            })
        }
    }
}

fn modes(sc: &Scenario, case: &Case) -> &'static [&'static str] {
    if sc.id == MANY_CONTEXTS {
        &["per_call"]
    } else if case.context.is_none() {
        &["none"]
    } else {
        &["per_call", "reused"]
    }
}

/// Correctness first (README): every case once, `one_of` cases 200 times.
/// `many-contexts` reads 1,000 distinct contexts.
fn check_correctness(targets: &[Target]) {
    for tg in targets {
        let sc = &tg.scenario;
        for case in &sc.cases {
            if sc.id == MANY_CONTEXTS {
                for i in 0..1000 {
                    let got = read(&tg.client, sc, Some(&many_context(i)));
                    assert!(
                        expected_ok(&case.expected, &got),
                        "{}/{}/{}: read {got:?}, want {:?}",
                        sc.id,
                        case.id,
                        tg.telemetry,
                        case.expected
                    );
                }
                continue;
            }
            let ctx = case
                .context
                .as_ref()
                .map(|c| ContextBuilder::new(c).build());
            let n = if case.expected.one_of.is_some() {
                200
            } else {
                1
            };
            for _ in 0..n {
                let got = read(&tg.client, sc, ctx.as_ref());
                assert!(
                    expected_ok(&case.expected, &got),
                    "{}/{}/{}: read {got:?}, want {:?}",
                    sc.id,
                    case.id,
                    tg.telemetry,
                    case.expected
                );
            }
        }
    }
    eprintln!("correctness: every case matches scenarios.yaml");
}

/// Telemetry `default` must really be sending (README): wait up to one
/// default sync interval plus margin for every sink to see a POST, reading
/// meanwhile so there is something to send, and fail when no sink saw any.
/// A scenario whose reads give the SDK nothing to report (`miss`) may
/// legitimately send nothing; its count is logged.
fn check_sinks(targets: &[Target]) {
    let deadline = Instant::now() + SINK_WAIT;
    loop {
        let mut waiting = false;
        for tg in targets {
            if let Some(sink) = &tg.sink {
                if telemetry_posts(sink) == 0 {
                    waiting = true;
                    let case = &tg.scenario.cases[0];
                    let ctx = case
                        .context
                        .as_ref()
                        .map(|c| ContextBuilder::new(c).build());
                    let _ = read(&tg.client, &tg.scenario, ctx.as_ref());
                }
            }
        }
        if !waiting || Instant::now() > deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let mut posts = 0;
    for tg in targets {
        if let Some(sink) = &tg.sink {
            let n = telemetry_posts(sink);
            posts += n;
            eprintln!(
                "telemetry sink for {}: {n} POSTs before measuring",
                tg.scenario.id
            );
        }
    }
    assert!(
        posts > 0,
        "the telemetry sink received no POST: telemetry \"default\" is not sending, so its \
         lines would be mislabeled"
    );
}

/// How many POSTs the sink received. Other methods do not count: sdk-go's
/// benchSink counts only `r.Method == POST`, and the README asks for a
/// telemetry POST.
fn telemetry_posts(sink: &TelemetryStub) -> usize {
    sink.requests()
        .iter()
        .filter(|r| r.line.starts_with("POST "))
        .count()
}

fn env_or(name: &str, default: &str) -> String {
    std::env::var(name)
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| default.to_string())
}

fn main() {
    // `cargo bench` passes `--bench`; `cargo test --bench itd` does not.
    let full = std::env::args().any(|a| a == "--bench");
    let only = env_or("QUONFIG_BENCH_ONLY", "");
    let out_path = env_or("QUONFIG_BENCH_OUT", "");
    let extra_path = env_or("QUONFIG_BENCH_EXTRA_OUT", "");
    let sdk_version = env_or("QUONFIG_BENCH_SDK_VERSION", "unknown");
    let cpu = env_or("QUONFIG_BENCH_CPU", std::env::consts::ARCH);
    let runtime = env_or("QUONFIG_BENCH_RUNTIME", "rustc unknown");
    if full && cfg!(debug_assertions) {
        panic!("run the benchmark with the bench profile (cargo bench), not a debug build");
    }

    let (file, workspace) = load_scenarios().unwrap_or_else(|e| panic!("{e}"));
    let mut scenarios = file.scenarios.clone();
    scenarios.push(many_contexts_scenario());

    let mut targets = Vec::new();
    for sc in scenarios {
        if !only.is_empty() && sc.id != only {
            continue;
        }
        for telemetry in ["off", "default"] {
            let sink = (telemetry == "default").then(TelemetryStub::start);
            let client = build_client(&workspace, &file.environment, &sc, sink.as_ref());
            targets.push(Target {
                scenario: sc.clone(),
                telemetry,
                client,
                sink,
            });
        }
    }
    assert!(
        !targets.is_empty(),
        "no scenario matches QUONFIG_BENCH_ONLY={only:?}"
    );

    check_correctness(&targets);
    if full {
        check_sinks(&targets);
    }

    let mut out: Box<dyn Write> = if out_path.is_empty() || !full {
        Box::new(std::io::stdout())
    } else {
        Box::new(
            std::fs::File::create(&out_path).unwrap_or_else(|e| panic!("create {out_path}: {e}")),
        )
    };
    // Non-ITD lines: their own file, or stderr. Never the ITD output.
    let mut extra: Option<std::fs::File> = (full && !extra_path.is_empty()).then(|| {
        std::fs::File::create(&extra_path).unwrap_or_else(|e| panic!("create {extra_path}: {e}"))
    });
    let date = rfc3339_utc(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("the clock is after 1970")
            .as_secs(),
    );
    let (min_run, target_run, runs) = if full {
        (MIN_RUN, TARGET_RUN, MEASURED_RUNS)
    } else {
        (Duration::ZERO, Duration::from_millis(5), 1)
    };

    for tg in &targets {
        let sc = &tg.scenario;
        for case in &sc.cases {
            for &mode in modes(sc, case) {
                let mut f = bench_loop(&tg.client, sc, case, mode);
                if full {
                    let w = benchmark(&mut f, target_run);
                    assert!(
                        w.n >= MIN_WARMUP_OPS,
                        "{}/{}: warmup ran only {} ops",
                        sc.id,
                        case.id,
                        w.n
                    );
                }
                let (mut ns, mut allocs, mut bytes) = (Vec::new(), Vec::new(), Vec::new());
                while ns.len() < runs {
                    let r = benchmark(&mut f, target_run);
                    if r.elapsed < min_run {
                        continue; // too short for the README's rule; run it again
                    }
                    let n = r.n as f64;
                    ns.push(r.elapsed.as_nanos() as f64 / n);
                    allocs.push(r.allocs as f64 / n);
                    bytes.push(r.bytes as f64 / n);
                }
                let line = BenchLine {
                    scenario: sc.id.clone(),
                    case: case.id.clone(),
                    telemetry: tg.telemetry.into(),
                    context_mode: mode.into(),
                    ns_per_op: round1(median(&ns)),
                    allocs_per_op: Some(round1(median(&allocs))),
                    bytes_per_op: Some(round1(median(&bytes))),
                    alloc_method: "exact".into(),
                    sdk: "sdk-rust".into(),
                    sdk_version: sdk_version.clone(),
                    runtime: runtime.clone(),
                    cpu: cpu.clone(),
                    date: date.clone(),
                    scenarios_version: file.version,
                };
                if full {
                    if sc.id != MANY_CONTEXTS {
                        writeln!(out, "{}", line.to_json()).expect("write a bench line");
                        out.flush().expect("flush the bench output");
                    } else if let Some(f) = extra.as_mut() {
                        writeln!(f, "{}", line.to_json()).expect("write an extra bench line");
                        f.flush().expect("flush the extra bench output");
                    } else {
                        eprintln!("extra: {}", line.to_json());
                    }
                    let runs: Vec<String> = ns.iter().map(|x| format!("{x:.1}")).collect();
                    eprintln!(
                        "{}/{} telemetry={} {mode}: {} ns/op, {} allocs/op, {} B/op (runs: {})",
                        sc.id,
                        case.id,
                        tg.telemetry,
                        line.ns_per_op,
                        line.allocs_per_op.unwrap_or_default(),
                        line.bytes_per_op.unwrap_or_default(),
                        runs.join(" ")
                    );
                } else {
                    eprintln!("quick: {}", line.to_json());
                }
            }
        }
    }
    for tg in &targets {
        tg.client.close();
    }
    if !full {
        eprintln!(
            "quick self-check passed ({} clients); run cargo bench for numbers",
            targets.len()
        );
    }
}

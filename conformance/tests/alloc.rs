//! Allocation ceilings for the read path (plan section 6.7), the PR gate in
//! place of Go's `TestLogLevelLookupAllocations`.
//!
//! Reads ITD bench scenario `log-level` (`bench/scenarios.yaml`): key
//! `log-level.app`, global context `app{key: api, role: primary}`, cases
//! a to d, telemetry off (a datadir client), and the per-call context built
//! once outside the measured loop. A counting global allocator counts the
//! allocations made on the measuring thread only.

// The counting allocator is the one unsafe item in this crate.
#![allow(unsafe_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use quonfig::{Client, Contexts, LogLevel};
use quonfig_conformance::itd_path;

struct Counting;

thread_local! {
    static COUNTING: Cell<bool> = const { Cell::new(false) };
    static COUNT: Cell<u64> = const { Cell::new(0) };
}

fn bump() {
    // try_with: the thread-locals may be gone while a thread exits.
    let _ = COUNTING.try_with(|on| {
        if on.get() {
            let _ = COUNT.try_with(|c| c.set(c.get() + 1));
        }
    });
}

// SAFETY: every method forwards to `System` unchanged; the counter only
// touches const-initialized thread-locals, which never allocate.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        bump();
        // SAFETY: same contract as the caller's.
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        bump();
        // SAFETY: same contract as the caller's.
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        bump();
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

const ITERATIONS: u64 = 1_000;

/// Average allocations per call of `f` on this thread, after a warm-up
/// call (which may log a once-per-key WARN).
fn allocs_per_op<R>(mut f: impl FnMut() -> R) -> f64 {
    drop(f());
    COUNT.with(|c| c.set(0));
    COUNTING.with(|on| on.set(true));
    for _ in 0..ITERATIONS {
        drop(std::hint::black_box(f()));
    }
    COUNTING.with(|on| on.set(false));
    COUNT.with(Cell::get) as f64 / ITERATIONS as f64
}

fn bench_client() -> Client {
    let dir = itd_path(&["bench", "workspace"]).expect("ITD bench workspace");
    Client::builder()
        .bootstrap_env(quonfig::test_hooks::BootstrapEnv::from_map(
            std::collections::HashMap::new(),
        ))
        .datadir(dir)
        .environment("Production")
        .global_context(Contexts::new().with("app", [("key", "api"), ("role", "primary")]))
        .build()
        .expect("bench client")
}

fn request(status: i64, method: &str, route: &str) -> Contexts {
    Contexts::new().with(
        "request",
        [
            ("status", quonfig::ContextValue::from(status)),
            ("method", method.into()),
            ("route", route.into()),
        ],
    )
}

/// The log-level cases a to d.
fn cases() -> Vec<(&'static str, Contexts)> {
    vec![
        ("a", request(500, "GET", "configs")),
        ("b", request(204, "OPTIONS", "configs")),
        ("c", request(200, "GET", "eval-with-context")),
        ("d", request(200, "GET", "configs")),
    ]
}

#[test]
fn log_level_get_string_stays_under_the_ceiling() {
    // The owned String plus headroom (plan section 6.7).
    const CEILING: f64 = 3.0;
    let client = bench_client();
    for (id, ctx) in cases() {
        assert!(
            client
                .get_string("log-level.app", Some(&ctx))
                .unwrap()
                .is_some()
        );
        let n = allocs_per_op(|| client.get_string_or("log-level.app", Some(&ctx), "INFO"));
        assert!(
            n <= CEILING,
            "case {id}: {n} allocations per get_string, ceiling {CEILING}"
        );
        let n = allocs_per_op(|| client.get_string("log-level.app", Some(&ctx)));
        assert!(
            n <= CEILING,
            "case {id}: {n} allocations per get_string, ceiling {CEILING}"
        );
    }
}

#[test]
fn should_log_and_scalar_reads_do_not_allocate() {
    let client = bench_client();
    for (id, ctx) in cases() {
        let n = allocs_per_op(|| client.should_log("log-level.app", LogLevel::Info, Some(&ctx)));
        assert_eq!(n, 0.0, "case {id}: should_log allocated");
    }
    let flag = request(200, "GET", "configs");
    let n = allocs_per_op(|| client.get_bool_or("bench.flag.static", Some(&flag), false));
    assert_eq!(n, 0.0, "get_bool allocated");
    let n = allocs_per_op(|| client.is_enabled("bench.flag.targeted", Some(&flag)));
    assert_eq!(n, 0.0, "is_enabled allocated");
    // A missing key is not logged, so it does not allocate either.
    let n = allocs_per_op(|| client.get_int_or("bench.missing", None, 0));
    assert_eq!(n, 0.0, "get_int on a missing key allocated");
    let n = allocs_per_op(|| client.get_float_or("bench.missing", None, 0.0));
    assert_eq!(n, 0.0, "get_float on a missing key allocated");
}

/// The bench client with telemetry at its defaults (summaries and
/// periodic example contexts) against a local stub. The plan's second
/// gate: a repeated context skips the telemetry record (Go
/// `TestLogLevelLookupAllocationsWithTelemetry`, ceiling 8 there).
#[test]
fn reads_with_telemetry_on_stay_under_the_ceiling() {
    let stub = quonfig::test_hooks::TelemetryStub::start();
    let dir = itd_path(&["bench", "workspace"]).expect("ITD bench workspace");
    let client = Client::builder()
        .bootstrap_env(quonfig::test_hooks::BootstrapEnv::from_map(
            std::collections::HashMap::new(),
        ))
        .sdk_key("alloc-gate-key")
        .telemetry_url(stub.url())
        .telemetry_sync_interval(std::time::Duration::from_secs(3600))
        .datadir(dir)
        .environment("Production")
        .global_context(Contexts::new().with("app", [("key", "api"), ("role", "primary")]))
        .build()
        .expect("bench client");
    let diag = client.diagnostics().expect("telemetry is on");
    let flag = request(200, "GET", "configs");
    for (id, ctx) in cases() {
        // First sight of a context records it; wait until the telemetry
        // task has taken it in, then every repeat skips the record.
        let _ = client.get_string("log-level.app", Some(&ctx));
        let _ = client.get_bool_or("bench.flag.static", Some(&ctx), false);
        diag.wait_telemetry_recorded();
        let n = allocs_per_op(|| client.get_string_or("log-level.app", Some(&ctx), "INFO"));
        assert!(n <= 3.0, "case {id}: {n} allocations per get_string");
        let n = allocs_per_op(|| client.should_log("log-level.app", LogLevel::Info, Some(&ctx)));
        assert_eq!(n, 0.0, "case {id}: should_log allocated");
    }
    let _ = client.get_bool_or("bench.flag.static", Some(&flag), false);
    diag.wait_telemetry_recorded();
    // An evaluation summary is one queue send of shared data.
    let n = allocs_per_op(|| client.get_bool_or("bench.flag.static", Some(&flag), false));
    assert_eq!(n, 0.0, "get_bool allocated with telemetry on");
    let n = allocs_per_op(|| client.is_enabled("bench.flag.targeted", Some(&flag)));
    assert_eq!(n, 0.0, "is_enabled allocated with telemetry on");
    client.close();
}

#[test]
fn the_counter_counts() {
    let n = allocs_per_op(|| String::from("x"));
    assert_eq!(n, 1.0);
}

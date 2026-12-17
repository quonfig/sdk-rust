//! Client lifecycle: dropping clients leaves no SDK thread behind (plan
//! sections 5.7 and 10, milestone 4). Its own test binary, so no other
//! test's clients are counted.

use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Waker};
use std::time::{Duration, Instant};

use quonfig::test_hooks::{BootstrapEnv, HttpStub, StubReply, live_sdk_threads};
use quonfig::{Client, OnInitFailure};
use quonfig_conformance::itd_path;

fn wait_for(what: &str, cond: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !cond() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The tests count process-wide SDK threads, so they run one at a time.
static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    loop {
        match SERIAL.try_lock() {
            Ok(g) => return g,
            Err(std::sync::TryLockError::Poisoned(p)) => return p.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }
}

#[test]
fn dropping_100_clients_leaves_no_sdk_threads() {
    let _serial = serial();
    let dir = itd_path(&["data", "integration-tests"]).expect("ITD workspace");
    let baseline = live_sdk_threads();
    let calls = Arc::new(AtomicU64::new(0));
    let clients: Vec<Client> = (0..100)
        .map(|_| {
            let calls = Arc::clone(&calls);
            Client::builder()
                .bootstrap_env(BootstrapEnv::from_map(HashMap::new()))
                .datadir(&dir)
                .environment("Production")
                .on_config_update(move || {
                    calls.fetch_add(1, Ordering::SeqCst);
                })
                .build()
                .expect("datadir client")
        })
        .collect();
    // build() returned after each init delivery.
    assert_eq!(calls.load(Ordering::SeqCst), 100);
    assert_eq!(live_sdk_threads(), baseline + 100);
    // Clones share one client: dropping one does not stop it.
    let survivor = clients[0].clone();
    drop(clients);
    wait_for("99 callback threads to exit", || {
        live_sdk_threads() == baseline + 1
    });
    assert!(survivor.is_ready());
    drop(survivor);
    wait_for("every callback thread to exit", || {
        live_sdk_threads() == baseline
    });
}

/// Dropping a pending `build_async` future shuts the half-built client
/// down: its SDK runtime thread exits (plan section 5.2, cancel safety).
#[test]
fn dropping_a_pending_build_async_stops_its_sdk_thread() {
    let _serial = serial();
    let hang = HttpStub::start(|_| StubReply::hang());
    let baseline = live_sdk_threads();
    let mut fut = Box::pin(
        Client::builder()
            .bootstrap_env(BootstrapEnv::from_map(HashMap::new()))
            .sdk_key("test-backend-key")
            .api_urls([hang.url()])
            .all_telemetry_disabled()
            .quonfig_user_context(false)
            .on_init_failure(OnInitFailure::Wait)
            .build_async(),
    );
    let mut cx = Context::from_waker(Waker::noop());
    assert!(
        fut.as_mut().poll(&mut cx).is_pending(),
        "init cannot finish"
    );
    assert_eq!(live_sdk_threads(), baseline + 1, "the SDK runtime thread");
    wait_for("the hung delivery request", || hang.hits() >= 1);
    drop(fut);
    wait_for("the SDK runtime thread to exit", || {
        live_sdk_threads() == baseline
    });
}

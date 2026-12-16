//! Client lifecycle: dropping clients leaves no SDK thread behind (plan
//! sections 5.7 and 10, milestone 4). Its own test binary, so no other
//! test's clients are counted.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use quonfig::Client;
use quonfig::test_hooks::{BootstrapEnv, live_sdk_threads};
use quonfig_conformance::itd_path;

fn wait_for(what: &str, cond: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !cond() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn dropping_100_clients_leaves_no_sdk_threads() {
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

//! `on_config_update`, `close()` and the dev context, ported from sdk-go
//! `on_config_update_reentrancy_test.go` and `dev_context_test.go`.
//!
//! Go drives the reentrancy tests through HTTP `Refresh()`. Delivery mode
//! arrives in milestone 8, so here a second install goes through
//! [`Client::install_and_deliver`], the same install-then-deliver path a
//! refresh takes. Every wait is bounded so a regression fails instead of
//! hanging.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};

use super::*;
use crate::config::decode_envelope;
use crate::workspace::tests::{TempDir, write_workspace};

const REENTRANCY_TIMEOUT: Duration = Duration::from_secs(3);

fn flag_doc(on: bool) -> String {
    format!(
        r#"{{"id":"1","key":"flag.content","type":"feature_flag","valueType":"bool","default":{{"rules":[{{"criteria":[{{"operator":"ALWAYS_TRUE"}}],"value":{{"type":"bool","value":{on}}}}}]}}}}"#
    )
}

/// The envelope a refresh would install: `flag.content` at generation
/// `generation`.
fn envelope(generation: i64, on: bool) -> ConfigEnvelope {
    let json = format!(
        r#"{{"configs":[{}],"meta":{{"version":"v{generation}","environment":"Production","generation":{generation}}}}}"#,
        flag_doc(on)
    );
    decode_envelope(json.as_bytes()).unwrap()
}

fn env_map(vars: &[(&str, &str)]) -> BootstrapEnv {
    BootstrapEnv::Map(Arc::new(
        vars.iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect::<HashMap<_, _>>(),
    ))
}

/// A datadir client whose callback runs `cb` once a client handle is
/// available. The init delivery runs inside `build()`, before there is a
/// handle, so it only counts (Go spins for the handle instead, which
/// `build()` waiting on the delivery would turn into a deadlock).
fn reentrancy_client(
    cb: impl Fn(&Client) + Send + Sync + 'static,
) -> (TempDir, Client, Arc<AtomicU64>) {
    let dir = write_workspace(&[("feature-flags/flag.content.json", &flag_doc(false))]);
    let calls = Arc::new(AtomicU64::new(0));
    let weak: Arc<OnceLock<WeakClient>> = Arc::new(OnceLock::new());
    let (cb_calls, cb_weak) = (Arc::clone(&calls), Arc::clone(&weak));
    let client = Client::builder()
        .with_bootstrap_env(env_map(&[]))
        .datadir(dir.path())
        .environment("Production")
        .on_config_update(move || {
            cb_calls.fetch_add(1, Ordering::SeqCst);
            if let Some(c) = cb_weak.get().and_then(WeakClient::upgrade) {
                cb(&c);
            }
        })
        .build()
        .unwrap();
    weak.set(client.downgrade()).unwrap();
    (dir, client, calls)
}

/// Runs `f` on another thread and fails if it does not return in time.
fn run_bounded<T: Send + 'static>(what: &str, f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(REENTRANCY_TIMEOUT)
        .unwrap_or_else(|_| panic!("{what} still blocked after {REENTRANCY_TIMEOUT:?}"))
}

/// (deliveries, panics) of `client`'s callback.
fn counts(client: &Client) -> (u64, u64) {
    let cb = client.shared().callbacks.as_ref().unwrap();
    (
        cb.stats.deliveries.load(Ordering::SeqCst),
        cb.stats.errors.load(Ordering::SeqCst),
    )
}

fn poll_true(cond: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + REENTRANCY_TIMEOUT;
    while Instant::now() < deadline {
        if cond() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    cond()
}

#[test]
fn build_returns_after_the_init_delivery_ran() {
    let (_d, client, calls) = reentrancy_client(|_| {});
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(counts(&client), (1, 0));
}

/// Go `TestOnConfigUpdateCanCallRefreshOnInit`, on the first install the
/// callback can reach: an install from inside the callback is queued, not
/// deadlocked, and the client goes on taking installs.
#[test]
fn on_config_update_can_install_from_the_callback() {
    let once = Arc::new(AtomicBool::new(false));
    let returned = Arc::new(AtomicBool::new(false));
    let (o, r) = (Arc::clone(&once), Arc::clone(&returned));
    let (_d, client, calls) = reentrancy_client(move |c| {
        if o.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            c.install_and_deliver(envelope(2, true));
            r.store(true, Ordering::SeqCst);
        }
    });
    let c = client.clone();
    run_bounded("install that triggers a re-entrant install", move || {
        c.install_and_deliver(envelope(1, false));
    });
    assert!(
        poll_true(|| returned.load(Ordering::SeqCst)),
        "callback's install never returned"
    );
    assert!(poll_true(|| client.held_generation() == 2));
    assert!(client.get_bool_or("flag.content", None, false));
    // The queued delivery for the callback's own install ran too.
    assert!(poll_true(|| calls.load(Ordering::SeqCst) >= 3));
    let c = client.clone();
    run_bounded("a later install", move || {
        c.install_and_deliver(envelope(3, false))
    });
    assert!(!client.get_bool_or("flag.content", None, true));
}

/// Go `TestOnConfigUpdateCanCallRefreshOnLaterInstall`.
#[test]
fn on_config_update_can_install_on_a_later_install() {
    let armed = Arc::new(AtomicBool::new(false));
    let refreshes = Arc::new(AtomicU64::new(0));
    let (a, n) = (Arc::clone(&armed), Arc::clone(&refreshes));
    let (_d, client, calls) = reentrancy_client(move |c| {
        if a.compare_exchange(true, false, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            c.install_and_deliver(envelope(2, true));
            n.fetch_add(1, Ordering::SeqCst);
        }
    });
    assert!(!client.get_bool_or("flag.content", None, true));
    armed.store(true, Ordering::SeqCst);
    let c = client.clone();
    run_bounded("install that triggers a re-entrant callback", move || {
        c.install_and_deliver(envelope(2, true));
    });
    assert!(poll_true(|| refreshes.load(Ordering::SeqCst) == 1));
    assert!(client.get_bool_or("flag.content", None, false));
    assert!(calls.load(Ordering::SeqCst) >= 2);
}

/// Go `TestOnConfigUpdateCanCallGetterAndClose`.
#[test]
fn on_config_update_can_call_a_getter_and_close() {
    let seen = Arc::new(AtomicBool::new(false));
    let closed = Arc::new(AtomicBool::new(false));
    let (s, cl) = (Arc::clone(&seen), Arc::clone(&closed));
    let (_d, client, _calls) = reentrancy_client(move |c| {
        if c.get_bool("flag.content", None) == Ok(Some(true)) {
            s.store(true, Ordering::SeqCst);
        }
        if !cl.swap(true, Ordering::SeqCst) {
            c.close();
        }
    });
    let c = client.clone();
    run_bounded("install", move || c.install_and_deliver(envelope(2, true)));
    assert!(
        poll_true(|| seen.load(Ordering::SeqCst)),
        "getter inside the callback never saw the value"
    );
    // close() from outside after the callback closed: idempotent, returns.
    let c = client.clone();
    run_bounded("close", move || c.close());
    // Getters keep answering after close.
    assert!(client.get_bool_or("flag.content", None, false));
}

/// Go `TestOnConfigUpdatePanicDoesNotStopLaterDeliveries`.
#[test]
fn on_config_update_panic_does_not_stop_later_deliveries() {
    let (_d, client, calls) = reentrancy_client(|_| panic!("boom from on_config_update"));
    let c = client.clone();
    run_bounded("install after a panicking callback", move || {
        c.install_and_deliver(envelope(2, true));
    });
    let c = client.clone();
    run_bounded("another install", move || {
        c.install_and_deliver(envelope(3, false))
    });
    assert!(poll_true(|| calls.load(Ordering::SeqCst) >= 3));
    let (deliveries, errors) = counts(&client);
    assert_eq!(deliveries, 3);
    assert_eq!(
        errors, 2,
        "the init delivery has no handle yet, so it does not panic"
    );
}

#[test]
fn deliveries_run_in_install_order_on_the_callback_thread() {
    let seen = Arc::new(Mutex::new(Vec::<(i64, String)>::new()));
    let s = Arc::clone(&seen);
    let (_d, client, _calls) = reentrancy_client(move |c| {
        let name = std::thread::current().name().unwrap_or("").to_owned();
        crate::sync::lock(&s).push((c.held_generation(), name));
    });
    for g in 2..6 {
        client.install_and_deliver(envelope(g, g % 2 == 0));
    }
    let seen = crate::sync::lock(&seen).clone();
    assert_eq!(
        seen.iter().map(|(g, _)| *g).collect::<Vec<_>>(),
        vec![2, 3, 4, 5]
    );
    assert!(
        seen.iter()
            .all(|(_, n)| n == crate::callbacks::CALLBACK_THREAD_NAME)
    );
}

#[test]
fn close_is_idempotent_and_joins_the_callback_thread() {
    // The callback thread owns the only other clone of `sentinel`; it is
    // dropped when the thread's closure returns.
    let sentinel = Arc::new(());
    let held = Arc::clone(&sentinel);
    let (_d, client, _calls) = reentrancy_client(move |_| {
        let _ = &held;
    });
    assert_eq!(Arc::strong_count(&sentinel), 2);
    client.close();
    assert!(crate::sync::lock(&client.handle.callback_thread).is_none());
    assert_eq!(
        Arc::strong_count(&sentinel),
        1,
        "close() returned before the callback thread finished"
    );
    client.close();
    // Installs after close no longer deliver.
    client.install_and_deliver(envelope(2, true));
    assert_eq!(counts(&client).0, 1);
}

/// A close() from inside the callback only signals; a later close() from
/// the application must still wait for the running delivery to finish.
#[test]
fn close_after_a_close_from_the_callback_still_joins() {
    let closed_inside = Arc::new(AtomicBool::new(false));
    let finished = Arc::new(AtomicBool::new(false));
    let (ci, fin) = (Arc::clone(&closed_inside), Arc::clone(&finished));
    let (_d, client, _calls) = reentrancy_client(move |c| {
        c.close();
        ci.store(true, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(300));
        fin.store(true, Ordering::SeqCst);
    });
    let c = client.clone();
    std::thread::spawn(move || c.install_and_deliver(envelope(2, true)));
    assert!(poll_true(|| closed_inside.load(Ordering::SeqCst)));
    let c = client.clone();
    run_bounded("close", move || c.close());
    assert!(
        finished.load(Ordering::SeqCst),
        "close() returned while a delivery was still running"
    );
    assert!(crate::sync::lock(&client.handle.callback_thread).is_none());
}

#[test]
fn a_client_without_a_callback_starts_no_thread() {
    let dir = write_workspace(&[("feature-flags/flag.content.json", &flag_doc(true))]);
    let client = Client::builder()
        .with_bootstrap_env(env_map(&[]))
        .datadir(dir.path())
        .environment("Production")
        .build()
        .unwrap();
    assert!(crate::sync::lock(&client.handle.callback_thread).is_none());
    assert!(client.shared().callbacks.is_none());
}

#[test]
fn weak_client_does_not_keep_the_client_alive() {
    let (_d, client, _calls) = reentrancy_client(|_| {});
    let weak = client.downgrade();
    assert!(weak.upgrade().is_some());
    drop(client);
    assert!(weak.upgrade().is_none());
    assert!(WeakClient::default().upgrade().is_none());
}

// --- dev context (dev_context_test.go) ---------------------------------------

const DEV_FLAG: &str = r#"{"id":"2","key":"dev.flag","type":"feature_flag","valueType":"bool","default":{"rules":[
    {"criteria":[{"propertyName":"quonfig-user.email","operator":"PROP_IS_ONE_OF","valueToMatch":{"type":"string_list","value":["dev@quonfig.test"]}}],"value":{"type":"bool","value":true}},
    {"criteria":[{"operator":"ALWAYS_TRUE"}],"value":{"type":"bool","value":false}}]}}"#;

/// A home directory holding `.quonfig/<file>` with `body`.
fn home_with(file: &str, body: &str) -> TempDir {
    let home = write_workspace(&[]);
    std::fs::create_dir_all(home.path().join(".quonfig")).unwrap();
    std::fs::write(home.path().join(".quonfig").join(file), body).unwrap();
    home
}

fn dev_client(
    home: &TempDir,
    extra: &[(&str, &str)],
    b: impl FnOnce(ClientBuilder) -> ClientBuilder,
) -> (TempDir, Client) {
    let dir = write_workspace(&[("feature-flags/dev.flag.json", DEV_FLAG)]);
    let home_var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    let home_path = home.path().to_str().unwrap().to_owned();
    let mut vars = vec![(home_var, home_path.as_str())];
    vars.extend_from_slice(extra);
    let client = b(Client::builder().with_bootstrap_env(env_map(&vars)))
        .datadir(dir.path())
        .environment("Production")
        .build()
        .unwrap();
    (dir, client)
}

#[test]
fn dev_context_is_injected_from_the_tokens_file_by_default() {
    let home = home_with(
        "tokens.json",
        r#"{"userEmail":"dev@quonfig.test","accessToken":"secret"}"#,
    );
    let (_d, c) = dev_client(&home, &[], |b| b);
    assert!(c.is_enabled("dev.flag", None));
    assert_eq!(
        c.shared()
            .base_context
            .named("quonfig-user")
            .and_then(|n| n.get("email")),
        Some(&crate::ContextValue::from("dev@quonfig.test"))
    );
}

#[test]
fn dev_context_option_false_disables() {
    let home = home_with("tokens.json", r#"{"userEmail":"dev@quonfig.test"}"#);
    let (_d, c) = dev_client(&home, &[], |b| b.quonfig_user_context(false));
    assert!(!c.is_enabled("dev.flag", None));
    assert!(c.shared().base_context.is_empty());
}

#[test]
fn dev_context_env_false_disables_and_option_true_overrides_it() {
    let home = home_with("tokens.json", r#"{"userEmail":"dev@quonfig.test"}"#);
    let (_d, c) = dev_client(&home, &[("QUONFIG_DEV_CONTEXT", "false")], |b| b);
    assert!(!c.is_enabled("dev.flag", None));
    let (_d, c) = dev_client(&home, &[("QUONFIG_DEV_CONTEXT", "false")], |b| {
        b.quonfig_user_context(true)
    });
    assert!(c.is_enabled("dev.flag", None));
}

#[test]
fn dev_context_missing_unparseable_or_emailless_file_is_a_no_op() {
    let empty_home = write_workspace(&[]);
    let (_d, c) = dev_client(&empty_home, &[], |b| b);
    assert!(c.shared().base_context.is_empty());
    for body in [
        "not json {",
        r#"{"accessToken":"x"}"#,
        r#"{"userEmail":""}"#,
    ] {
        let home = home_with("tokens.json", body);
        let (_d, c) = dev_client(&home, &[], |b| b);
        assert!(c.shared().base_context.is_empty(), "{body}");
        assert!(!c.is_enabled("dev.flag", None));
    }
}

#[test]
fn dev_context_reads_the_domain_tokens_file() {
    let home = home_with(
        "tokens-quonfig-staging-com.json",
        r#"{"userEmail":"dev@quonfig.test"}"#,
    );
    let (_d, c) = dev_client(&home, &[("QUONFIG_DOMAIN", "quonfig-staging.com")], |b| b);
    assert!(c.is_enabled("dev.flag", None));
    // The production file name is not read for another domain.
    let (_d, c) = dev_client(&home, &[], |b| b);
    assert!(!c.is_enabled("dev.flag", None));
}

#[test]
fn customer_global_context_wins_on_collision() {
    let home = home_with("tokens.json", r#"{"userEmail":"dev@quonfig.test"}"#);
    let (_d, c) = dev_client(&home, &[], |b| {
        b.global_context(
            Contexts::new()
                .with("quonfig-user", [("email", "someone@else.test")])
                .with("app", [("key", "api")]),
        )
    });
    assert!(!c.is_enabled("dev.flag", None));
    assert!(c.shared().base_context.named("app").is_some());
}

/// A delivery client (polling mode, poller off) whose supervisor is
/// replaced by one running a worker that takes 300ms to exit after the
/// stop signal and then sets the returned flag: an in-flight fetch cycle
/// finishing its install.
fn client_with_slow_worker() -> (crate::test_stub::HttpStub, Client, Arc<AtomicBool>) {
    use crate::delivery::supervisor::{Supervisor, SupervisorConfig, Worker};
    let srv = crate::test_stub::HttpStub::start(|r| {
        if r.line.contains("/api/v2/configs") {
            return crate::test_stub::StubReply::json(crate::delivery::sse::tests::envelope_json(
                1, "v1",
            ));
        }
        crate::test_stub::StubReply::status(503)
    });
    let client = Client::builder()
        .sdk_key("test-key")
        .api_urls([srv.url()])
        .all_telemetry_disabled()
        .quonfig_user_context(false)
        .init_timeout(Duration::from_secs(5))
        .sse(false)
        .fallback_poll(false, Duration::from_secs(60))
        .with_bootstrap_env(env_map(&[]))
        .build()
        .expect("build");
    let done = Arc::new(AtomicBool::new(false));
    let running = Arc::new(AtomicBool::new(false));
    let (flag, up) = (Arc::clone(&done), Arc::clone(&running));
    let sup = Supervisor::new(
        SupervisorConfig::default(),
        vec![Worker {
            layer: 2,
            run: Arc::new(move |mut stop| {
                let (flag, up) = (Arc::clone(&flag), Arc::clone(&up));
                Box::pin(async move {
                    up.store(true, Ordering::SeqCst);
                    crate::delivery::sse::stopped(&mut stop).await;
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    flag.store(true, Ordering::SeqCst);
                    Ok(())
                })
            }),
        }],
    );
    let h = &client.handle;
    // The background workers start after init, on the SDK runtime; wait
    // for them so that start cannot overwrite the replacement below.
    assert!(poll_true(|| lock(&h.shared.supervisor).is_some()));
    let rt = h
        .tasks
        .as_ref()
        .expect("a delivery client has a runtime")
        .rt
        .clone();
    sup.start(&rt);
    if let Some(old) = lock(&h.shared.supervisor).replace(sup) {
        old.signal_stop();
    }
    // A worker that has not started yet has nothing in flight; wait until
    // this one runs.
    assert!(poll_true(|| running.load(Ordering::SeqCst)));
    (srv, client, done)
}

#[test]
fn close_waits_for_the_supervised_workers() {
    let (_srv, client, done) = client_with_slow_worker();
    client.close();
    assert!(
        done.load(Ordering::SeqCst),
        "close() returned before the supervised worker exited"
    );
}

#[test]
fn close_async_waits_for_the_supervised_workers() {
    let (_srv, client, done) = client_with_slow_worker();
    // Not a tokio executor: close_async works on any executor.
    futures::executor::block_on(client.close_async());
    assert!(
        done.load(Ordering::SeqCst),
        "close_async() returned before the supervised worker exited"
    );
}

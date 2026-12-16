//! The telemetry transport contract tests T1-T8 and the aggregator caps
//! (ITD `chaos/telemetry-transport-contract.md`), ported from
//! `sdk-go/telemetry_transport_test.go`.
//!
//! A real client sends to a local stub. Its SDK runtime runs on a paused
//! clock that moves only through `Diagnostics::advance`, so a minute of
//! ticks takes no real time and every requested deadline is exercised.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use log::Level;
use regex::Regex;
use serde_json::Value as Json;
use sha2::{Digest as _, Sha256};

use crate::client::TelemetryTestHooks;
use crate::env::BootstrapEnv;
use crate::test_hooks::{Diagnostics, StubStep, TelemetryState, TelemetryStub};

use crate::workspace::tests::{TempDir, write_workspace};
use crate::{Client, ClientBuilder, Contexts};

use super::ContextTelemetryMode;

const FIXTURE_CONFIGS: usize = 60;
const SEC: Duration = Duration::from_secs(1);

fn workspace() -> TempDir {
    let files: Vec<(String, String)> = (0..FIXTURE_CONFIGS)
        .map(|i| {
            let key = format!("cfg-{i:02}");
            (
                format!("configs/{key}.json"),
                format!(
                    r#"{{"id":"{key}-id","key":"{key}","type":"config","valueType":"string","sendToClientSdk":false,
                    "default":{{"rules":[{{"criteria":[{{"operator":"ALWAYS_TRUE"}}],"value":{{"type":"string","value":"v-{key}"}}}}]}},
                    "environments":[]}}"#
                ),
            )
        })
        .collect();
    let refs: Vec<(&str, &str)> = files
        .iter()
        .map(|(a, b)| (a.as_str(), b.as_str()))
        .collect();
    write_workspace(&refs)
}

type Logs = Arc<Mutex<Vec<(Level, String)>>>;

struct Harness {
    stub: TelemetryStub,
    logs: Logs,
    client: Client,
    diag: Diagnostics,
    _dir: TempDir,
}

impl Harness {
    fn new() -> Self {
        Self::with(|b| b)
    }

    fn with(f: impl FnOnce(ClientBuilder) -> ClientBuilder) -> Self {
        Self::with_dedupe(true, f)
    }

    fn with_dedupe(dedupe: bool, f: impl FnOnce(ClientBuilder) -> ClientBuilder) -> Self {
        let stub = TelemetryStub::start();
        let logs: Logs = Arc::default();
        let dir = workspace();
        let b = Client::builder()
            .with_bootstrap_env(BootstrapEnv::Map(Arc::new(HashMap::new())))
            .sdk_key("test-sdk-key")
            .datadir(dir.path())
            .environment("Production")
            .telemetry_url(stub.url())
            .quonfig_user_context(false)
            .with_telemetry_hooks(TelemetryTestHooks {
                paused_clock: true,
                log: Some(Arc::clone(&logs)),
                disable_context_dedupe: !dedupe,
                ..TelemetryTestHooks::default()
            });
        let client = f(b).build().expect("build");
        let diag = client.diagnostics().expect("telemetry did not start");
        Self {
            stub,
            logs,
            client,
            diag,
            _dir: dir,
        }
    }

    /// Advances the SDK clock, then waits (real time) until the work it
    /// started has finished, or only a POST the stub is holding is left.
    fn advance(&self, d: Duration) {
        self.diag.advance(d);
        self.settle();
    }

    fn settle(&self) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let st = self.state();
            // A POST the stub holds counts as settled, once the stub has
            // seen every POST started (an old held request may linger).
            let held = st.post_in_flight
                && self.stub.holding() >= 1
                && self.stub.post_count() as u64 >= st.posts_started;
            if !st.tick_running || held {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "SDK did not settle: {st:?}"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn tick(&self) {
        self.diag.telemetry_tick();
        self.settle();
    }

    /// Evaluates set `k` (two configs, user `set-k`) and waits until the
    /// records reached the aggregators.
    fn record(&self, k: usize) {
        let ctx = Contexts::new().with("user", [("key", format!("set-{k}"))]);
        for j in 0..2 {
            let key = format!("cfg-{:02}", (2 * k + j) % FIXTURE_CONFIGS);
            assert!(matches!(
                self.client.get_string(&key, Some(&ctx)),
                Ok(Some(_))
            ));
        }
        self.diag.wait_telemetry_recorded();
    }

    fn state(&self) -> TelemetryState {
        self.diag.telemetry_state()
    }

    fn sha(&self, i: usize) -> Vec<u8> {
        Sha256::digest(self.stub.body(i)).to_vec()
    }

    fn body(&self, i: usize) -> Json {
        serde_json::from_slice(&self.stub.body(i)).expect("body is JSON")
    }

    fn log_count(&self, level: Level, re: &str) -> usize {
        let rx = Regex::new(re).unwrap();
        crate::sync::lock(&self.logs)
            .iter()
            .filter(|(l, m)| *l == level && rx.is_match(m))
            .count()
    }

    fn dump(&self) -> String {
        crate::sync::lock(&self.logs)
            .iter()
            .fold(String::new(), |mut s, (l, m)| {
                use std::fmt::Write as _;
                let _ = writeln!(s, "  {l} {m}");
                s
            })
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        // close() gives the live window one POST; answer it at once.
        self.stub.reset();
        self.client.close();
    }
}

/// The evaluation sets (`set-k` user keys) a body carries, sorted.
fn body_sets(body: &Json) -> Vec<usize> {
    let mut seen = BTreeSet::new();
    for ev in body["events"].as_array().unwrap() {
        let Some(sums) = ev["summaries"]["summaries"].as_array() else {
            continue;
        };
        for s in sums {
            if let Some(n) = s["key"].as_str().and_then(|k| k.strip_prefix("cfg-")) {
                seen.insert(n.parse::<usize>().unwrap() / 2);
            }
        }
    }
    seen.into_iter().collect()
}

// --- T1 - Timeout aborts and retains (P1, P5, P7) --------------------------

#[test]
fn t1_timeout_aborts_and_retains() {
    let h = Harness::new();
    h.stub.script([StubStep::hang(), StubStep::status(200)]);
    h.record(1);

    h.advance(60 * SEC); // tick 1: POST 0 hangs
    h.stub.wait_posts(1);
    h.advance(15 * SEC); // the 15s deadline aborts it

    assert_eq!(h.stub.post_count(), 1);
    assert_eq!(h.state().retained_count, 1);
    assert_eq!(h.log_count(Level::Warn, ".*"), 0, "{}", h.dump());
    assert_eq!(h.log_count(Level::Error, ".*"), 0, "{}", h.dump());
    assert!(h.log_count(Level::Debug, ".*") >= 1, "{}", h.dump());

    h.advance(45 * SEC); // tick 2, 45s after the failure
    assert_eq!(h.stub.post_count(), 2);
    assert_eq!(h.sha(1), h.sha(0), "resend is not byte-identical");
    assert_eq!(h.state().retained_count, 0);
    assert_eq!(h.log_count(Level::Info, "(?i)recover"), 1, "{}", h.dump());
    assert_eq!(h.log_count(Level::Warn, ".*"), 0, "{}", h.dump());
}

#[test]
fn t1_requests_carry_the_contract_headers() {
    let h = Harness::new();
    h.record(1);
    h.advance(60 * SEC);
    let req = &h.stub.requests()[0];
    assert_eq!(req.line, "POST /api/v1/telemetry/");
    assert_eq!(req.header("content-type"), Some("application/json"));
    assert_eq!(
        req.header("x-quonfig-sdk-version"),
        Some(crate::SDK_VERSION_HEADER)
    );
    // base64("1:test-sdk-key")
    assert_eq!(
        req.header("authorization"),
        Some("Basic MTp0ZXN0LXNkay1rZXk=")
    );
    let body = h.body(0);
    assert_eq!(body["instanceHash"].as_str().map(str::len), Some(36));
}

// --- T2 - 5xx retains verbatim and resends (P4, P5) ------------------------

#[test]
fn t2_5xx_retains_verbatim_and_resends() {
    let h = Harness::new();
    h.stub.script([503, 503, 200, 200].map(StubStep::status));
    h.record(1); // A
    h.advance(60 * SEC);
    assert_eq!(h.state().retained_count, 1);
    h.record(2); // B
    h.advance(60 * SEC);
    assert_eq!(h.state().retained_count, 2);
    h.advance(60 * SEC);

    assert_eq!(h.stub.post_count(), 4);
    assert_eq!(h.sha(0), h.sha(1));
    assert_eq!(h.sha(1), h.sha(2));
    assert_eq!(body_sets(&h.body(0)), [1]);
    assert_eq!(body_sets(&h.body(3)), [2], "B only, never merged with A");
    assert_eq!(h.state().retained_count, 0);
}

// --- T3 - Non-retryable 4xx (P3) -------------------------------------------

#[test]
fn t3a_auth_disables() {
    for status in [401, 403, 404] {
        let h = Harness::new();
        h.stub
            .script([StubStep::status(503), StubStep::status(status)]);
        h.record(1);
        h.advance(60 * SEC); // 503: retained
        h.record(2);
        h.advance(60 * SEC); // status: disable

        assert_eq!(
            h.log_count(Level::Error, &format!("answered {status}")),
            1,
            "{}",
            h.dump()
        );
        let st = h.state();
        assert!(!st.enabled);
        assert_eq!(st.retained_count, 0);
        assert_eq!(h.log_count(Level::Warn, ".*"), 0, "{}", h.dump());
        let posts = h.stub.post_count();
        for k in 3..6 {
            // Recording stops once disabled: nothing is pending.
            let ctx = Contexts::new().with("user", [("key", format!("set-{k}"))]);
            let _ = h.client.get_string("cfg-00", Some(&ctx));
            h.advance(60 * SEC);
        }
        assert_eq!(h.stub.post_count(), posts, "posted after disable");
        assert_eq!(h.log_count(Level::Error, ".*"), 1);
    }
}

#[test]
fn t3b_payload_reject_drops_batch() {
    for status in [400, 413, 422] {
        let h = Harness::new();
        h.stub
            .script([StubStep::status(status), StubStep::status(200)]);
        h.record(1);
        h.advance(60 * SEC);

        let st = h.state();
        assert_eq!(st.retained_count, 0);
        assert_eq!(h.log_count(Level::Error, ".*"), 1, "{}", h.dump());
        assert_eq!(h.log_count(Level::Warn, ".*"), 0, "{}", h.dump());
        assert!(st.enabled);
        h.record(2);
        h.advance(60 * SEC);
        assert_eq!(h.stub.post_count(), 2);
        assert_ne!(h.sha(0), h.sha(1), "the rejected batch was resent");
    }
}

#[test]
fn t3_408_is_retryable() {
    let h = Harness::new();
    h.stub.script([StubStep::status(408)]);
    h.record(1);
    h.advance(60 * SEC);
    let st = h.state();
    assert_eq!((st.retained_count, st.enabled), (1, true));
}

// --- T4 - Retry-After and the 30s floor (P4) -------------------------------

#[test]
fn t4a_30s_floor() {
    let h = Harness::with(|b| b.telemetry_sync_interval(8 * SEC));
    h.stub
        .script([StubStep::status(503), StubStep::status(200)]);
    h.record(1);
    h.advance(8 * SEC); // POST 0 fails at F
    assert_eq!(h.stub.post_count(), 1);
    for i in 1..=3 {
        h.advance(8 * SEC); // F+8, F+16, F+24
        assert_eq!(h.stub.post_count(), 1, "tick at F+{}s sent", 8 * i);
    }
    h.advance(8 * SEC); // F+32
    assert_eq!(h.stub.post_count(), 2);
    assert_eq!(h.sha(1), h.sha(0));
}

#[test]
fn t4b_retry_after_honored() {
    let h = Harness::new();
    h.stub
        .script([StubStep::retry_after(429, "120"), StubStep::status(200)]);
    h.record(1);
    h.advance(60 * SEC); // F = 60s
    h.advance(59 * SEC); // F+59
    h.advance(60 * SEC); // F+119: the tick at F+60 was blocked
    assert_eq!(h.stub.post_count(), 1);
    h.advance(SEC); // F+120
    assert_eq!(h.stub.post_count(), 2);
    assert_eq!(h.sha(1), h.sha(0));
}

#[test]
fn t4c_retry_after_clamped_to_600s() {
    let h = Harness::new();
    h.stub
        .script([StubStep::retry_after(503, "3600"), StubStep::status(200)]);
    h.record(1);
    h.advance(60 * SEC); // F
    h.record(2);
    h.advance(599 * SEC); // F+599
    assert_eq!(h.stub.post_count(), 1);
    h.advance(SEC); // F+600
    assert_eq!(h.stub.post_count(), 2);
    assert_eq!(body_sets(&h.body(1)), [2], "aged batch discarded");
    assert_eq!(h.log_count(Level::Warn, ".*"), 1, "{}", h.dump());
}

/// An IMF-fixdate `n` seconds from now on the wall clock.
fn http_date_in(n: u64) -> String {
    let secs = (std::time::SystemTime::now() + Duration::from_secs(n))
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let days = secs / 86_400;
    let (h, m, s) = (secs % 86_400 / 3600, secs % 3600 / 60, secs % 60);
    // Civil from days (Howard Hinnant).
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + u64::from(mo <= 2);
    let wd = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"][(days % 7) as usize];
    let mon = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ][(mo - 1) as usize];
    format!("{wd}, {d:02} {mon} {y} {h:02}:{m:02}:{s:02} GMT")
}

#[test]
fn t4d_retry_after_http_date() {
    let h = Harness::new();
    h.record(1);
    // The SDK clock is paused but an HTTP-date is read against the wall
    // clock; 120s (plus a second of slack) from the moment of the POST.
    h.stub.script([
        StubStep::retry_after(503, &http_date_in(121)),
        StubStep::status(200),
    ]);
    h.advance(60 * SEC); // F
    h.advance(119 * SEC); // F+119
    assert_eq!(h.stub.post_count(), 1);
    h.advance(2 * SEC); // F+121
    assert_eq!(h.stub.post_count(), 2);
}

// --- T5 - Caps under outage (P5, P6) ---------------------------------------

#[test]
fn t5_queue_caps() {
    let h = Harness::new();
    h.stub.set_default(StubStep::status(503));
    let mut first_sha: HashMap<usize, Vec<u8>> = HashMap::new();
    for k in 1..=8 {
        h.record(k);
        let before = h.stub.post_count();
        h.advance(60 * SEC);
        for i in before..h.stub.post_count() {
            let sets = body_sets(&h.body(i));
            if sets.len() == 1 {
                first_sha.entry(sets[0]).or_insert_with(|| h.sha(i));
            }
        }
        let st = h.state();
        assert!(
            st.retained_count <= 5 && st.retained_bytes <= 2_097_152,
            "tick {k}: over the cap: {st:?}"
        );
    }
    assert_eq!(h.state().retained_count, 5);

    h.stub.set_default(StubStep::status(200));
    let before = h.stub.post_count();
    h.advance(60 * SEC); // tick 9, nothing new recorded
    assert_eq!(h.stub.post_count() - before, 5);
    for j in 0..5 {
        let want = 4 + j;
        assert_eq!(body_sets(&h.body(before + j)), [want]);
        if let Some(sha) = first_sha.get(&want) {
            assert_eq!(*sha, h.sha(before + j), "set {want} resend differs");
        }
    }
}

#[test]
fn t5_max_age() {
    let h = Harness::new();
    h.stub.set_default(StubStep::status(503));
    for k in 1..=3 {
        h.record(k);
        h.advance(60 * SEC);
    }
    h.advance(6 * 60 * SEC);
    assert_eq!(h.state().retained_count, 0, "older than 5 min");
    h.stub.set_default(StubStep::status(200));
    let before = h.stub.post_count();
    h.advance(60 * SEC);
    assert_eq!(h.stub.post_count(), before, "discarded batches were sent");
}

#[test]
fn t5_oversize_batch_dropped() {
    let h = Harness::with(|b| b.telemetry_max_retained_bytes(4096));
    h.stub.set_default(StubStep::status(503));
    for i in 0..FIXTURE_CONFIGS {
        let ctx = Contexts::new().with(
            "user",
            [("key", format!("big-{i}")), ("bio", "x".repeat(100))],
        );
        let _ = h.client.get_string(&format!("cfg-{i:02}"), Some(&ctx));
    }
    h.diag.wait_telemetry_recorded();
    h.advance(60 * SEC);
    assert_eq!(h.stub.post_count(), 1);
    assert!(h.stub.body(0).len() > 4096, "fixture batch is not oversize");
    let st = h.state();
    assert_eq!((st.retained_count, st.retained_bytes), (0, 0));
    assert_eq!(h.log_count(Level::Warn, ".*"), 1, "{}", h.dump());
}

#[test]
fn t5_cap_options_reject_zero() {
    for b in [
        Client::builder().telemetry_max_evaluation_summaries(0),
        Client::builder().telemetry_max_context_shape_fields(0),
        Client::builder().telemetry_max_example_contexts(0),
        Client::builder().telemetry_max_example_contexts_seen(0),
        Client::builder().telemetry_max_retained_batches(0),
        Client::builder().telemetry_max_retained_bytes(0),
        Client::builder().telemetry_max_retained_age(Duration::ZERO),
        Client::builder().telemetry_sync_interval(Duration::ZERO),
        Client::builder().telemetry_url(""),
    ] {
        let dir = workspace();
        let r = b
            .with_bootstrap_env(BootstrapEnv::Map(Arc::new(HashMap::new())))
            .sdk_key("k")
            .datadir(dir.path())
            .environment("Production")
            .build();
        assert!(matches!(r, Err(crate::BuildError::Config(_))), "{r:?}");
    }
}

fn summary_counts(body: &Json) -> HashMap<String, i64> {
    let mut counts = HashMap::new();
    for ev in body["events"].as_array().unwrap() {
        for s in ev["summaries"]["summaries"]
            .as_array()
            .into_iter()
            .flatten()
        {
            for c in s["counters"].as_array().unwrap() {
                *counts
                    .entry(s["key"].as_str().unwrap().to_owned())
                    .or_insert(0) += c["count"].as_i64().unwrap();
            }
        }
    }
    counts
}

fn event_len(body: &Json, event: &str, list: &str) -> usize {
    body["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|ev| ev[event][list].as_array())
        .map(Vec::len)
        .sum()
}

#[test]
fn t5_aggregator_cap_evaluation_summaries() {
    let h = Harness::with(|b| {
        b.telemetry_max_evaluation_summaries(3)
            .context_telemetry_mode(ContextTelemetryMode::None)
    });
    for i in 0..5 {
        let _ = h.client.get_string(&format!("cfg-{i:02}"), None);
    }
    let _ = h.client.get_string("cfg-00", None); // an existing key still counts
    h.diag.wait_telemetry_recorded();
    h.advance(60 * SEC);
    let counts = summary_counts(&h.body(0));
    assert_eq!(counts.len(), 3, "{counts:?}");
    assert_eq!(counts["cfg-00"], 2);
    assert!(!counts.contains_key("cfg-04"));
}

#[test]
fn t5_aggregator_cap_context_shape_fields() {
    let h = Harness::with(|b| {
        b.telemetry_max_context_shape_fields(3)
            .collect_evaluation_summaries(false)
    });
    let ctx = Contexts::new().with(
        "user",
        [
            ("key", "u1"),
            ("f1", "a"),
            ("f2", "b"),
            ("f3", "c"),
            ("f4", "d"),
        ],
    );
    let _ = h.client.get_string("cfg-00", Some(&ctx));
    h.diag.wait_telemetry_recorded();
    h.advance(60 * SEC);
    let body = h.body(0);
    let fields: usize = body["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|ev| ev["contextShapes"]["shapes"].as_array())
        .flatten()
        .map(|s| s["fieldTypes"].as_object().unwrap().len())
        .sum();
    assert_eq!(fields, 3, "{body}");
}

#[test]
fn t5_aggregator_cap_example_contexts() {
    for (seen_cap, want) in [(None, 3), (Some(2), 2)] {
        let h = Harness::with(|b| {
            let b = b.collect_evaluation_summaries(false);
            match seen_cap {
                None => b.telemetry_max_example_contexts(3),
                Some(n) => b.telemetry_max_example_contexts_seen(n),
            }
        });
        for i in 0..5 {
            let ctx = Contexts::new().with("user", [("key", format!("u{i}"))]);
            let _ = h.client.get_string("cfg-00", Some(&ctx));
        }
        h.diag.wait_telemetry_recorded();
        h.advance(60 * SEC);
        assert_eq!(event_len(&h.body(0), "exampleContexts", "examples"), want);
    }
}

// --- T6 - Logging episodes (P7) --------------------------------------------

#[test]
fn t6a_blip() {
    let h = Harness::new();
    h.stub
        .script([StubStep::status(503), StubStep::status(200)]);
    h.record(1);
    h.advance(60 * SEC);
    h.advance(60 * SEC);
    assert_eq!(h.log_count(Level::Warn, ".*"), 0, "{}", h.dump());
    assert_eq!(h.log_count(Level::Info, "(?i)recover"), 1, "{}", h.dump());
    assert!(h.log_count(Level::Debug, ".*") >= 1);
    assert_eq!(h.log_count(Level::Error, ".*"), 0);
}

#[test]
fn t6b_sustained_then_recovery() {
    let h = Harness::new();
    h.stub.set_default(StubStep::status(503));
    for k in 1..=5 {
        h.record(k);
        h.advance(60 * SEC);
    }
    assert_eq!(h.log_count(Level::Warn, ".*"), 0, "{}", h.dump());
    h.record(6);
    h.advance(60 * SEC); // tick 6: first drop
    assert_eq!(h.log_count(Level::Warn, ".*"), 1, "{}", h.dump());
    assert_eq!(
        h.log_count(
            Level::Warn,
            r"503.*1 batch\(es\) dropped.*retained queue 5/5"
        ),
        1,
        "{}",
        h.dump()
    );
    for k in 7..=12 {
        h.record(k);
        h.advance(60 * SEC);
        assert_eq!(h.log_count(Level::Warn, ".*"), 1, "tick {k}: {}", h.dump());
    }
    h.stub.set_default(StubStep::status(200));
    h.advance(60 * SEC);
    assert_eq!(h.log_count(Level::Info, "(?i)recover"), 1, "{}", h.dump());
    assert_eq!(h.log_count(Level::Error, ".*"), 0);
}

#[test]
fn t6c_warn_summary_cadence() {
    let h = Harness::new();
    h.stub.set_default(StubStep::status(503));
    for k in 1..=6 {
        h.record(k);
        h.advance(60 * SEC);
    }
    assert_eq!(h.log_count(Level::Warn, ".*"), 1, "{}", h.dump());
    for k in 7..=15 {
        h.record(k);
        h.advance(60 * SEC);
    }
    assert_eq!(h.log_count(Level::Warn, ".*"), 1, "{}", h.dump());
    h.record(16);
    h.advance(60 * SEC); // exactly 10 min after the first WARN
    assert_eq!(h.log_count(Level::Warn, ".*"), 2, "{}", h.dump());
    assert_eq!(
        h.log_count(Level::Warn, r"(?i)still dropping.*10 batch\(es\) dropped"),
        1,
        "{}",
        h.dump()
    );
    for k in 17..=25 {
        h.record(k);
        h.advance(60 * SEC);
    }
    assert_eq!(h.log_count(Level::Warn, ".*"), 2, "{}", h.dump());
    assert_eq!(h.log_count(Level::Error, ".*"), 0);
}

// --- T7 - One POST in flight (P2) ------------------------------------------

#[test]
fn t7_one_post_in_flight() {
    let h = Harness::new();
    h.stub.script([StubStep::hang()]);
    h.record(1); // A
    h.advance(60 * SEC);
    h.stub.wait_posts(1);

    h.record(2); // B
    h.tick();
    h.record(3); // C
    h.tick();
    assert_eq!(h.stub.post_count(), 1, "ticks while busy must skip");

    h.stub.release(0, StubStep::status(200));
    h.diag.wait_telemetry_idle();
    h.tick();
    assert_eq!(h.stub.post_count(), 2);
    assert_eq!(body_sets(&h.body(1)), [2, 3]);
}

// --- T8 - Shutdown (P8) ----------------------------------------------------

#[test]
fn t8_shutdown() {
    let h = Harness::new();
    h.stub
        .script([StubStep::status(503), StubStep::status(503)]);
    h.record(1);
    h.advance(60 * SEC);
    h.record(2);
    h.advance(60 * SEC);
    assert_eq!(h.state().retained_count, 2);
    let retained = [h.sha(0), h.sha(1)];
    let before = h.stub.post_count();

    h.record(3);
    h.stub.set_default(StubStep::hang());
    let client = h.client.clone();
    let closer = std::thread::spawn(move || client.close());
    h.stub.wait_posts(before + 1);
    assert!(
        !closer.is_finished(),
        "close() did not wait for the final POST"
    );
    // The runtime stops as soon as the deadline fires, which may be before
    // advance() reports back.
    h.diag.try_advance(5 * SEC);
    let deadline = std::time::Instant::now() + 2 * SEC;
    while !closer.is_finished() {
        assert!(
            std::time::Instant::now() < deadline,
            "close() did not return within the 5s (virtual) deadline"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    closer.join().unwrap();

    assert_eq!(h.stub.post_count(), before + 1, "close() sent one POST");
    let final_sha = h.sha(before);
    assert!(
        !retained.contains(&final_sha),
        "close() sent a retained batch"
    );
    assert_eq!(body_sets(&h.body(before)), [3]);
    assert!(
        h.log_count(Level::Debug, "final flush at shutdown failed") == 1,
        "{}",
        h.dump()
    );

    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(h.stub.post_count(), before + 1, "POSTs after close()");
    h.client.close(); // a second call is a no-op
}

// --- flush (plan 5.3) ------------------------------------------------------

#[test]
fn flush_sends_the_live_window_now() {
    let h = Harness::new();
    h.record(1);
    h.client.flush();
    assert_eq!(h.stub.post_count(), 1);
    assert_eq!(body_sets(&h.body(0)), [1]);
    // Nothing new: the next tick sends nothing.
    h.advance(60 * SEC);
    assert_eq!(h.stub.post_count(), 1);
    futures::executor::block_on(h.client.flush_async());
    assert_eq!(h.stub.post_count(), 1, "an empty window is not sent");
}

#[test]
fn telemetry_needs_a_key_and_something_to_collect() {
    let dir = workspace();
    let base = || {
        Client::builder()
            .with_bootstrap_env(BootstrapEnv::Map(Arc::new(HashMap::new())))
            .datadir(dir.path())
            .environment("Production")
    };
    assert!(base().build().unwrap().diagnostics().is_none(), "no key");
    let off = base()
        .sdk_key("k")
        .all_telemetry_disabled()
        .build()
        .unwrap();
    assert!(off.diagnostics().is_none());
    let none = base()
        .sdk_key("k")
        .collect_evaluation_summaries(false)
        .context_telemetry_mode(ContextTelemetryMode::None)
        .build()
        .unwrap();
    assert!(none.diagnostics().is_none());
    // Without telemetry, flush and close are no-ops.
    none.flush();
    none.close();
}

// --- Context dedupe (Go telemetry_context_dedupe_test.go) -----------------

/// A body reduced to what two clients must agree on: no instance hash or
/// wall-clock fields, every array sorted.
fn canonical(body: &Json) -> String {
    fn norm(v: &Json) -> Json {
        match v {
            Json::Object(m) => Json::Object(
                m.iter()
                    .filter(|(k, _)| {
                        !["instanceHash", "start", "end", "timestamp"].contains(&k.as_str())
                    })
                    .map(|(k, v)| (k.clone(), norm(v)))
                    .collect(),
            ),
            Json::Array(a) => {
                let mut items: Vec<Json> = a.iter().map(norm).collect();
                items.sort_by_key(|x| x.to_string());
                Json::Array(items)
            }
            other => other.clone(),
        }
    }
    norm(body).to_string()
}

fn global() -> Contexts {
    Contexts::new()
        .with("app", [("key", "api"), ("role", "primary")])
        .with("org", [("key", "acme"), ("tier", "pro")])
}

/// A random context set over a small pool of names, fields and values,
/// so repeats, retyped fields and identity changes all happen.
fn random_contexts(r: &mut fastrand::Rng) -> Contexts {
    use crate::ContextValue as V;
    let mut c = Contexts::new();
    for name in ["user", "team", "device", "request", "org"] {
        if r.u8(..3) != 0 {
            continue;
        }
        let mut props: Vec<(String, V)> = Vec::new();
        for field in ["key", "trackingId", "plan", "age", "score", "beta", "tags"] {
            if r.bool() {
                continue;
            }
            let v = match r.u8(..7) {
                0 => V::from(["u1", "u2", "u3", ""][r.usize(..4)]),
                1 => V::from(r.i64(0..3)),
                2 => V::from([1.5, 2.5][r.usize(..2)]),
                3 => V::from(r.bool()),
                4 => V::from(vec!["a", "b"]),
                5 => V::Null,
                _ => V::from(["free", "pro"][r.usize(..2)]),
            };
            props.push((field.to_owned(), v));
        }
        c = c.with(name, props);
    }
    c
}

#[test]
fn context_dedupe_matches_always_recording() {
    for mode in [
        ContextTelemetryMode::PeriodicExample,
        ContextTelemetryMode::Shapes,
    ] {
        let mk = |dedupe| {
            Harness::with_dedupe(dedupe, |b| {
                b.context_telemetry_mode(mode)
                    .global_context(global())
                    .telemetry_sync_interval(Duration::from_secs(3600))
            })
        };
        let (deduped, always) = (mk(true), mk(false));
        let rec = deduped.client.shared().telemetry.clone().unwrap();
        let base = deduped.client.shared().base_context.clone();
        let mut r = fastrand::Rng::with_seed(7);
        let plain: Vec<Contexts> = (0..12)
            .map(|i| {
                Contexts::new()
                    .with(
                        "user",
                        [
                            ("key", crate::ContextValue::from(["u1", "u2", "u3"][i % 3])),
                            ("plan", ["free", "pro"][i % 2].into()),
                            ("age", (20 + (i % 4) as i64).into()),
                        ],
                    )
                    .with(
                        "request",
                        [
                            ("status", crate::ContextValue::from([200, 204, 500][i % 3])),
                            ("method", "GET".into()),
                            ("tags", vec!["a"].into()),
                        ],
                    )
            })
            .collect();
        let (mut skipped, mut windows) = (0, 0);
        for n in 0..3000 {
            let key = format!("cfg-{:02}", r.usize(..FIXTURE_CONFIGS));
            let ctx = if r.f64() < 0.6 {
                plain[r.usize(..plain.len())].clone()
            } else {
                random_contexts(&mut r)
            };
            if rec.would_skip(&[&base, &ctx]) {
                skipped += 1;
            }
            for h in [&deduped, &always] {
                if n % 2 == 0 {
                    let _ = h.client.evaluate_details(&key, Some(&ctx));
                } else {
                    let _ = h.client.get_string(&key, Some(&ctx));
                }
                h.diag.wait_telemetry_recorded();
            }
            if n % 400 == 399 {
                deduped.tick();
                always.tick();
                windows += 1;
                let got = canonical(&deduped.body(windows - 1));
                let want = canonical(&always.body(windows - 1));
                assert_eq!(got, want, "{mode:?} window {windows} differs");
            }
        }
        assert!(
            skipped >= 500,
            "{mode:?}: only {skipped} of 3000 reads skipped; the comparison is close to vacuous"
        );
    }
}

#[test]
fn context_skip_lifecycle() {
    let h = Harness::with(|b| {
        b.global_context(global())
            .telemetry_sync_interval(Duration::from_secs(3600))
    });
    let rec = h.client.shared().telemetry.clone().unwrap();
    let base = h.client.shared().base_context.clone();
    let ctx = Contexts::new().with(
        "request",
        [
            ("status", crate::ContextValue::from(204)),
            ("method", "OPTIONS".into()),
            ("route", "configs".into()),
        ],
    );
    let read = || {
        assert!(matches!(
            h.client.get_string("cfg-00", Some(&ctx)),
            Ok(Some(_))
        ));
        h.diag.wait_telemetry_recorded();
    };
    assert!(
        !rec.would_skip(&[&base, &ctx]),
        "recorded before the first read"
    );
    read();
    assert!(
        rec.would_skip(&[&base, &ctx]),
        "not recorded after the first read"
    );
    for _ in 0..100 {
        read();
    }
    for window in 1..=3 {
        h.tick();
        let body = h.body(window - 1);
        let names: BTreeSet<&str> = body["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|e| e["contextShapes"]["shapes"].as_array())
            .flatten()
            .filter_map(|s| s["name"].as_str())
            .collect();
        for n in ["request", "app", "org"] {
            assert!(names.contains(n), "window {window} misses {n}: {body}");
        }
        assert!(
            !rec.would_skip(&[&base, &ctx]),
            "window {window}: still recorded right after the flush"
        );
        for _ in 0..20 {
            read();
        }
    }
}

#[test]
fn context_skip_survives_queued_summaries() {
    let h = Harness::with(|b| b.telemetry_sync_interval(Duration::from_secs(3600)));
    let rec = h.client.shared().telemetry.clone().unwrap();
    let base = h.client.shared().base_context.clone();
    let ctx = Contexts::new().with("user", [("key", "u1"), ("plan", "pro")]);
    let _ = h.client.get_string("cfg-00", Some(&ctx));
    h.diag.wait_telemetry_recorded();
    let mut skipped = 0;
    for n in 0..2000 {
        if rec.would_skip(&[&base, &ctx]) {
            skipped += 1;
        }
        let _ = h
            .client
            .evaluate_details(&format!("cfg-{:02}", n % FIXTURE_CONFIGS), Some(&ctx));
    }
    assert_eq!(skipped, 2000, "queued summaries held up the skip");
}

#[test]
fn flush_waits_at_most_5s() {
    let h = Harness::new();
    h.stub.script([StubStep::hang()]);
    h.record(1);
    let client = h.client.clone();
    let flusher = std::thread::spawn(move || client.flush());
    h.stub.wait_posts(1);
    assert!(!flusher.is_finished(), "flush() did not wait for its POST");
    h.diag.advance(5 * SEC);
    let deadline = std::time::Instant::now() + 2 * SEC;
    while !flusher.is_finished() {
        assert!(
            std::time::Instant::now() < deadline,
            "flush() outlived its 5s"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    flusher.join().unwrap();
    // The POST is still out; it times out at 15s and the batch is kept.
    assert!(h.state().post_in_flight);
    h.advance(10 * SEC);
    assert_eq!(h.state().retained_count, 1);
}

/// A client on the real clock whose callback (flushes and then) closes it
/// through a `WeakClient`.
fn callback_closing_client(
    stub: &TelemetryStub,
    dir: &TempDir,
    flush_first: bool,
) -> (Client, Arc<std::sync::atomic::AtomicUsize>) {
    let weak = Arc::new(Mutex::new(crate::WeakClient::default()));
    let w = Arc::clone(&weak);
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let c2 = Arc::clone(&calls);
    let client = Client::builder()
        .with_bootstrap_env(BootstrapEnv::Map(Arc::new(HashMap::new())))
        .sdk_key("k")
        .datadir(dir.path())
        .environment("Production")
        .telemetry_url(stub.url())
        .quonfig_user_context(false)
        .on_config_update(move || {
            c2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if let Some(c) = crate::sync::lock(&w).upgrade() {
                if flush_first {
                    c.flush();
                }
                c.close();
            }
        })
        .build()
        .unwrap();
    *crate::sync::lock(&weak) = client.downgrade();
    (client, calls)
}

fn redeliver(client: &Client, dir: &TempDir) {
    client.install_and_deliver(
        crate::workspace::load_workspace_envelope(dir.path(), Some("Production"))
            .unwrap()
            .envelope,
    );
}

#[test]
fn close_and_flush_inside_on_config_update_do_not_block() {
    let stub = TelemetryStub::start();
    // The callback's flush POST is held; a blocking flush would wait 5s.
    stub.script([StubStep::hang()]);
    let dir = workspace();
    let (client, calls) = callback_closing_client(&stub, &dir, true);
    let _ = client.get_string("cfg-00", None);
    // A second delivery runs the callback with a live WeakClient.
    let started = std::time::Instant::now();
    redeliver(&client, &dir);
    let took = started.elapsed();
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert!(
        took < Duration::from_secs(1),
        "flush()/close() inside the callback blocked for {took:?}"
    );
    client.close(); // joins what the callback only asked to stop
    drop(client);
}

#[test]
fn close_after_a_callback_close_waits_for_the_final_send() {
    let stub = TelemetryStub::start();
    let dir = workspace();
    let (client, _) = callback_closing_client(&stub, &dir, false);
    let _ = client.get_string("cfg-07", None);
    redeliver(&client, &dir);
    // The callback only asked for the final send; this close must let it
    // finish instead of cancelling it.
    client.close();
    let sent =
        (0..stub.post_count()).any(|i| String::from_utf8_lossy(&stub.body(i)).contains("cfg-07"));
    assert!(
        sent,
        "the final window was lost: {} POST(s)",
        stub.post_count()
    );
}

#[test]
fn a_2xx_whose_body_read_fails_counts_as_sent() {
    let h = Harness::new();
    h.stub.script([StubStep::truncated(200)]);
    h.record(1);
    h.tick();
    assert_eq!(h.stub.post_count(), 1);
    let st = h.state();
    assert_eq!(
        st.retained_count, 0,
        "an accepted batch was kept for resend"
    );
    h.record(2);
    h.tick(); // no 30s floor after a success
    assert_eq!(h.stub.post_count(), 2, "{}", h.dump());
}

#[test]
fn a_telemetry_client_that_cannot_be_built_disables_telemetry_not_the_client() {
    let dir = workspace();
    let client = Client::builder()
        .with_bootstrap_env(BootstrapEnv::Map(Arc::new(HashMap::new())))
        .sdk_key("k")
        .datadir(dir.path())
        .environment("Production")
        .telemetry_url("http://127.0.0.1:9")
        .quonfig_user_context(false)
        .with_telemetry_hooks(TelemetryTestHooks {
            fail_http_client: true,
            ..TelemetryTestHooks::default()
        })
        .build()
        .expect("a telemetry failure must not fail build()");
    assert!(client.diagnostics().is_none(), "telemetry should be off");
    assert_eq!(
        client.get_string("cfg-03", None).unwrap().as_deref(),
        Some("v-cfg-03")
    );
    client.flush();
    client.close();
}

/// Readers on several threads keep the record queue full; ticks, flush()
/// and close() must still run within their deadlines.
#[test]
fn hot_readers_do_not_starve_ticks_flush_or_close() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let stub = TelemetryStub::start();
    let dir = workspace();
    let client = Client::builder()
        .with_bootstrap_env(BootstrapEnv::Map(Arc::new(HashMap::new())))
        .sdk_key("k")
        .datadir(dir.path())
        .environment("Production")
        .telemetry_url(stub.url())
        .telemetry_sync_interval(Duration::from_millis(100))
        .quonfig_user_context(false)
        .build()
        .unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let readers: Vec<_> = (0..4)
        .map(|t| {
            let c = client.clone();
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                let mut n = 0usize;
                while !stop.load(Ordering::Relaxed) {
                    let ctx = Contexts::new().with("user", [("key", format!("u-{t}-{}", n % 50))]);
                    let _ = c.get_string(&format!("cfg-{:02}", n % FIXTURE_CONFIGS), Some(&ctx));
                    n += 1;
                }
            })
        })
        .collect();
    // Run `f` on a thread and report whether it finished within `bound`.
    let within = |bound: Duration, f: Box<dyn FnOnce() + Send>| {
        let t = std::thread::spawn(f);
        let deadline = std::time::Instant::now() + bound;
        while !t.is_finished() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        let done = t.is_finished();
        (t, done)
    };
    let mut outcome = Vec::new();
    // A tick POSTs within a few intervals.
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while stub.post_count() == 0 && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    outcome.push(("tick", stub.post_count() > 0));
    let c = client.clone();
    let (flusher, done) = within(Duration::from_secs(7), Box::new(move || c.flush()));
    outcome.push(("flush", done));
    let c = client.clone();
    let (closer, done) = within(Duration::from_secs(7), Box::new(move || c.close()));
    outcome.push(("close", done));
    // Stop the readers either way, so a starved worker cannot hang the test.
    stop.store(true, Ordering::Relaxed);
    for r in readers {
        r.join().unwrap();
    }
    flusher.join().unwrap();
    closer.join().unwrap();
    for (what, ok) in outcome {
        assert!(ok, "{what} was starved by the hot readers");
    }
}

#[test]
fn dropping_a_telemetry_client_does_not_block() {
    let stub = TelemetryStub::start();
    stub.set_default(StubStep::hang());
    let dir = workspace();
    let client = Client::builder()
        .with_bootstrap_env(BootstrapEnv::Map(Arc::new(HashMap::new())))
        .sdk_key("k")
        .datadir(dir.path())
        .environment("Production")
        .telemetry_url(stub.url())
        .build()
        .unwrap();
    let _ = client.get_string("cfg-00", None);
    // A flush from a callback-like caller would block; from here it does
    // not matter: the POST is held by the stub when the client drops.
    let c = client.clone();
    let flusher = std::thread::spawn(move || c.flush());
    stub.wait_posts(1);
    flusher.join().unwrap(); // answered at its 5s deadline
    let started = std::time::Instant::now();
    drop(client);
    assert!(started.elapsed() < Duration::from_secs(1), "drop blocked");
}

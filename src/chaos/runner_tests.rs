//! Unit tests for the single-upstream runner's pure parts and the toxiproxy
//! admin client (against a stub admin API). No toxiproxy or api-delivery.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};

use super::runner::{
    Events, init_failure_mode, kill_plan, scenario_number, selected, split_csv, wall_clock,
};
use super::scenario::{Event, Inject, Process, Setup, Toxic};
use super::toxiproxy::{InjectionState, ToxOp, Toxiproxy, plan_clear, plan_inject};
use crate::OnInitFailure;
use crate::test_stub::{HttpStub, StubReply};

fn setup(mode: &str, timeout: Option<u64>, catch: bool) -> Setup {
    Setup {
        on_init_failure: mode.to_owned(),
        init_timeout_ms: timeout,
        catch_init_failure: catch,
        ..Setup::default()
    }
}

// --- init-failure setup (Go chaosInitFailureMode) ---------------------------

#[test]
fn init_failure_mode_maps_the_vocabulary() {
    assert_eq!(init_failure_mode(&setup("", None, false)), Ok(None));
    for (word, mode) in [
        ("fail", OnInitFailure::Fail),
        ("wait", OnInitFailure::Wait),
        ("continue", OnInitFailure::Continue),
    ] {
        assert_eq!(
            init_failure_mode(&setup(word, Some(2000), false)),
            Ok(Some((mode, Duration::from_millis(2000)))),
            "{word}"
        );
    }
}

#[test]
fn init_failure_mode_rejects_what_it_cannot_run() {
    // An unknown spelling must fail the scenario, never run it with the
    // usual client setup.
    assert!(init_failure_mode(&setup("raise_later", Some(2000), false)).is_err());
    // A mode needs a positive timeout.
    assert!(init_failure_mode(&setup("wait", None, false)).is_err());
    assert!(init_failure_mode(&setup("wait", Some(0), false)).is_err());
    // Init-failure keys without a mode.
    assert!(init_failure_mode(&setup("", Some(2000), false)).is_err());
    assert!(init_failure_mode(&setup("", None, true)).is_err());
    // Go `InitTimeoutMs != 0`: an explicit 0 without a mode is unset.
    assert_eq!(init_failure_mode(&setup("", Some(0), false)), Ok(None));
}

// --- defaults that match Go -------------------------------------------------

#[test]
fn wall_clock_defaults_like_go() {
    let w = |secs| {
        wall_clock(&Setup {
            wall_clock_seconds: secs,
            ..Setup::default()
        })
    };
    assert_eq!(w(None), Duration::from_secs(30));
    // Go `if wallClock <= 0 { 30s }`: an explicit 0 is the default too.
    assert_eq!(w(Some(0)), Duration::from_secs(30));
    assert_eq!(w(Some(90)), Duration::from_secs(90));
}

#[test]
fn kill_plan_defaults_like_go() {
    let k = |count, interval_ms| {
        kill_plan(&Process {
            action: "kill_sse_proxy".to_owned(),
            count,
            interval_ms,
        })
    };
    assert_eq!(k(None, None), (1, Duration::from_secs(1)));
    assert_eq!(k(Some(0), Some(0)), (1, Duration::from_secs(1)));
    assert_eq!(k(Some(3), Some(250)), (3, Duration::from_millis(250)));
}

// --- scenario selection (CHAOS_ONLY, CHAOS_SKIP) ----------------------------

#[test]
fn scenario_selection() {
    assert_eq!(scenario_number("05-sse-down.yaml"), "05");
    assert_eq!(scenario_number("plain.yaml"), "plain.yaml");
    assert_eq!(split_csv(" 02, 05,,07 "), vec!["02", "05", "07"]);
    assert!(split_csv("").is_empty());

    let only = split_csv("02,05");
    let none: Vec<String> = Vec::new();
    assert!(selected("02", &only, &none));
    assert!(!selected("03", &only, &none));
    assert!(selected("03", &none, &none));
    // The workflow's full-mode sentinel matches no scenario.
    assert!(selected("11", &none, &split_csv("none")));
    assert!(!selected("11", &none, &split_csv("11")));
}

// --- inject translation (Go applyInject / clearInject) ----------------------

pub(super) fn inj(f: impl FnOnce(&mut Inject)) -> Inject {
    let mut i = Inject {
        name: "x".to_owned(),
        ..Inject::default()
    };
    f(&mut i);
    i
}

pub(super) fn add(proxy: &str, kind: &str, attrs: Value) -> ToxOp {
    ToxOp::AddToxic {
        proxy: proxy.to_owned(),
        name: "x".to_owned(),
        kind: kind.to_owned(),
        stream: "downstream".to_owned(),
        toxicity: None,
        attributes: attrs.as_object().cloned().unwrap_or_default(),
    }
}

fn toxic_state(proxy: &str) -> InjectionState {
    InjectionState {
        proxy: proxy.to_owned(),
        toxic: "x".to_owned(),
        enable: Vec::new(),
    }
}

fn down_state(proxies: &[&str]) -> InjectionState {
    InjectionState {
        enable: proxies.iter().map(|p| (*p).to_owned()).collect(),
        ..InjectionState::default()
    }
}

pub(super) fn set(proxy: &str, enabled: bool) -> ToxOp {
    ToxOp::SetEnabled {
        proxy: proxy.to_owned(),
        enabled,
    }
}

#[test]
fn inject_aliases_translate_like_go() {
    let cases = [
        (
            inj(|i| i.sse_silent_stall_after_ms = Some(0)),
            vec![add("sse", "timeout", json!({"timeout": 0}))],
            toxic_state("sse"),
        ),
        (
            inj(|i| i.sse_latency_ms = Some(5000)),
            vec![add("sse", "latency", json!({"latency": 5000}))],
            toxic_state("sse"),
        ),
        (
            inj(|i| i.sse_bandwidth_kbps = Some(1)),
            vec![add("sse", "bandwidth", json!({"rate": 1}))],
            toxic_state("sse"),
        ),
        (
            inj(|i| i.sse_down_ms = Some(1000)),
            vec![set("sse", false)],
            down_state(&["sse"]),
        ),
        (
            inj(|i| i.both_down_ms = Some(5000)),
            vec![set("sse", false), set("http", false)],
            down_state(&["sse", "http"]),
        ),
        (
            inj(|i| i.sse_half_open_after_bytes = Some(10)),
            vec![set("sse", false)],
            down_state(&["sse"]),
        ),
    ];
    for (i, ops, st) in cases {
        let got = plan_inject(&i).unwrap_or_else(|e| panic!("{i:?}: {e}"));
        assert_eq!(got, (ops, st.clone()), "{i:?}");
        // clear undoes it: remove the toxic, re-enable what was disabled.
        let undo = plan_clear(&st);
        if st.toxic.is_empty() {
            let want: Vec<ToxOp> = st.enable.iter().map(|p| set(p, true)).collect();
            assert_eq!(undo, want);
        } else {
            assert_eq!(
                undo,
                vec![ToxOp::RemoveToxic {
                    proxy: st.proxy.clone(),
                    name: "x".to_owned()
                }]
            );
        }
    }
}

#[test]
fn inject_unnamed_uses_anon() {
    let mut i = inj(|i| i.sse_latency_ms = Some(1));
    i.name.clear();
    let (_, st) = plan_inject(&i).expect("plan");
    assert_eq!(st.toxic, "anon");
}

#[test]
fn inject_low_level_toxic_keeps_its_fields() {
    let i = inj(|i| {
        i.proxy = "http".to_owned();
        i.toxic = Some(Toxic {
            kind: "slow_close".to_owned(),
            stream: "upstream".to_owned(),
            toxicity: Some(0.5),
            attributes: [("delay".to_owned(), json!(100))].into_iter().collect(),
        });
    });
    let (ops, st) = plan_inject(&i).expect("plan");
    assert_eq!(
        ops,
        vec![ToxOp::AddToxic {
            proxy: "http".to_owned(),
            name: "x".to_owned(),
            kind: "slow_close".to_owned(),
            stream: "upstream".to_owned(),
            toxicity: Some(0.5),
            attributes: json!({"delay": 100})
                .as_object()
                .cloned()
                .unwrap_or_default(),
        }]
    );
    assert_eq!(st, toxic_state("http"));
}

#[test]
fn inject_the_rig_cannot_apply_is_an_error() {
    // HTTP-status injects are SKIPPED by event validation; reaching the
    // planner with one is a rig bug, never a silent no-op.
    assert!(plan_inject(&inj(|i| i.sse_http_status = Some(503))).is_err());
    assert!(plan_inject(&inj(|i| i.http_status = Some(503))).is_err());
    assert!(plan_inject(&inj(|_| {})).is_err());
}

// --- toxiproxy admin client against a stub admin API ------------------------

pub(super) type Seen = Arc<Mutex<Vec<(String, Value)>>>;

/// A stub admin API that records every request line and JSON body and
/// answers with `reply(line)`.
pub(super) fn admin(
    reply: impl Fn(&str) -> StubReply + Send + Sync + 'static,
) -> (HttpStub, Seen, Toxiproxy) {
    let seen: Seen = Arc::default();
    let s = Arc::clone(&seen);
    let srv = HttpStub::start(move |r| {
        let body = serde_json::from_slice(&r.body).unwrap_or(Value::Null);
        crate::sync::lock(&s).push((r.line.clone(), body));
        reply(&r.line)
    });
    let tp = Toxiproxy::new(srv.url());
    (srv, seen, tp)
}

fn lines(seen: &Seen) -> Vec<String> {
    crate::sync::lock(seen)
        .iter()
        .map(|(l, _)| l.split(" HTTP/").next().unwrap_or_default().to_owned())
        .collect()
}

#[test]
fn toxiproxy_ping() {
    let (_srv, seen, tp) = admin(|_| StubReply::json("\"2.12.0\""));
    tp.ping().expect("ping");
    assert_eq!(lines(&seen), vec!["GET /version"]);

    let (_srv, _, tp) = admin(|_| StubReply::status(500));
    assert!(tp.ping().is_err());
}

#[test]
fn toxiproxy_upsert_recreates_the_proxy() {
    let (_srv, seen, tp) = admin(|l| {
        if l.starts_with("DELETE") {
            StubReply::status(404)
        } else {
            StubReply::json("{}")
        }
    });
    tp.upsert_proxy("sse", "0.0.0.0:18550", "host.docker.internal:6550")
        .expect("upsert");
    assert_eq!(lines(&seen), vec!["DELETE /proxies/sse", "POST /proxies"]);
    assert_eq!(
        crate::sync::lock(&seen)[1].1,
        json!({"name": "sse", "listen": "0.0.0.0:18550", "upstream": "host.docker.internal:6550", "enabled": true})
    );
}

#[test]
fn toxiproxy_create_failure_names_the_status_and_body() {
    let (_srv, _, tp) = admin(|l| {
        if l.starts_with("POST") {
            StubReply::status(409).body("proxy already exists")
        } else {
            StubReply::status(204)
        }
    });
    let err = tp
        .upsert_proxy("sse", "0.0.0.0:18550", "h:1")
        .expect_err("409 must fail");
    assert!(
        err.contains("409") && err.contains("proxy already exists"),
        "{err}"
    );
}

#[test]
fn toxiproxy_clear_toxics_deletes_each() {
    let (_srv, seen, tp) = admin(|l| {
        if l.starts_with("GET") {
            StubReply::json(r#"[{"name":"stall"},{"name":"lag"},{"name":""}]"#)
        } else {
            StubReply::status(204)
        }
    });
    tp.clear_toxics("sse").expect("clear");
    assert_eq!(
        lines(&seen),
        vec![
            "GET /proxies/sse/toxics",
            "DELETE /proxies/sse/toxics/stall",
            "DELETE /proxies/sse/toxics/lag",
        ]
    );

    // A missing proxy has no toxics.
    let (_srv, _, tp) = admin(|_| StubReply::status(404));
    tp.clear_toxics("sse").expect("404 is empty");
}

#[test]
fn toxiproxy_apply_sends_each_op() {
    let (_srv, seen, tp) = admin(|_| StubReply::json("{}"));
    for op in [
        add("sse", "latency", json!({"latency": 5000})),
        ToxOp::RemoveToxic {
            proxy: "sse".to_owned(),
            name: "x".to_owned(),
        },
        set("http", false),
    ] {
        tp.apply(&op).expect("apply");
    }
    let seen = crate::sync::lock(&seen).clone();
    let got: Vec<(&str, &Value)> = seen
        .iter()
        .map(|(l, b)| (l.split(" HTTP/").next().unwrap_or_default(), b))
        .collect();
    assert_eq!(
        got,
        vec![
            (
                "POST /proxies/sse/toxics",
                &json!({"name": "x", "type": "latency", "stream": "downstream", "attributes": {"latency": 5000}})
            ),
            ("DELETE /proxies/sse/toxics/x", &Value::Null),
            ("POST /proxies/http", &json!({"enabled": false})),
        ]
    );
}

#[test]
fn toxiproxy_remove_tolerates_a_missing_toxic() {
    let (_srv, _, tp) = admin(|_| StubReply::status(404));
    tp.remove_toxic("sse", "gone").expect("404 is fine");
    let (_srv, _, tp) = admin(|_| StubReply::status(500));
    assert!(tp.remove_toxic("sse", "x").is_err());
}

// --- the chaos event scheduler ----------------------------------------------

fn process_event(at_ms: u64, count: u32, interval_ms: u64) -> Event {
    Event {
        at_ms,
        process: Some(Process {
            action: "kill_sse_proxy".to_owned(),
            count: Some(count),
            interval_ms: Some(interval_ms),
        }),
        ..Event::default()
    }
}

/// The `(line, body)` pairs the stub saw, without the HTTP version.
pub(super) fn sent(seen: &Seen) -> Vec<(String, Value)> {
    crate::sync::lock(seen)
        .iter()
        .map(|(l, b)| {
            (
                l.split(" HTTP/").next().unwrap_or_default().to_owned(),
                b.clone(),
            )
        })
        .collect()
}

fn toggle(enabled: bool) -> (String, Value) {
    (
        "POST /proxies/sse".to_owned(),
        json!({ "enabled": enabled }),
    )
}

#[test]
fn events_scheduled_after_cancel_never_apply() {
    let (_srv, seen, tp) = admin(|_| StubReply::json("{}"));
    let events = Arc::new(Events::new(tp));
    let t = events.schedule(process_event(300, 1, 1000));
    events.cancel();
    let started = std::time::Instant::now();
    t.join().expect("event thread");
    // The waiting thread wakes on cancel, not at its at_ms.
    assert!(started.elapsed() < Duration::from_millis(250));
    std::thread::sleep(Duration::from_millis(400));
    assert!(sent(&seen).is_empty(), "{:?}", sent(&seen));
    assert!(events.errors().is_empty());
}

#[test]
fn events_cancelled_mid_blip_still_re_enable_the_proxy() {
    let (_srv, seen, tp) = admin(|_| StubReply::json("{}"));
    let events = Arc::new(Events::new(tp));
    // Three blips 500ms apart; cancel lands inside the first 200ms blip.
    let t = events.schedule(process_event(0, 3, 500));
    std::thread::sleep(Duration::from_millis(80));
    events.cancel();
    t.join().expect("event thread");
    assert_eq!(sent(&seen), vec![toggle(false), toggle(true)]);
    assert!(events.errors().is_empty());
}

#[test]
fn events_kill_sse_proxy_sends_count_pairs() {
    let (_srv, seen, tp) = admin(|_| StubReply::json("{}"));
    let events = Arc::new(Events::new(tp));
    let started = std::time::Instant::now();
    events
        .schedule(process_event(0, 3, 250))
        .join()
        .expect("event thread");
    // Blips start 250ms apart: the third starts at 500ms and ends at 700ms.
    assert!(started.elapsed() >= Duration::from_millis(700));
    let want: Vec<_> = (0..3).flat_map(|_| [toggle(false), toggle(true)]).collect();
    assert_eq!(sent(&seen), want);
    events.cancel();
}

#[test]
fn events_record_admin_failures() {
    let (_srv, _, tp) = admin(|_| StubReply::status(500));
    let events = Arc::new(Events::new(tp));
    events
        .schedule(process_event(0, 1, 100))
        .join()
        .expect("event thread");
    assert_eq!(events.errors().len(), 2, "{:?}", events.errors());
}

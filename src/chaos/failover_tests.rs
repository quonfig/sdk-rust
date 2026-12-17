//! Unit tests for the failover and ordering rig's pure parts and its
//! self-restoring inject events (against a stub admin API). No toxiproxy
//! or api-delivery.

use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::json;

use super::failover::{split_pre_init, sse_enabled, upstream_generations};
use super::runner::Events;
use super::runner::{scenario_number, selected};
use super::runner_tests::{add, admin, inj, sent, set};
use super::scenario::{Event, Inject, Setup, Upstream};
use super::toxiproxy::{FailoverPlan, HTTP_PROXY, SSE_PROXY, ToxOp, plan_failover_inject};
use crate::test_stub::StubReply;

fn remove(proxy: &str, name: &str) -> ToxOp {
    ToxOp::RemoveToxic {
        proxy: proxy.to_owned(),
        name: name.to_owned(),
    }
}

// --- failover inject aliases (Go applyFailoverInject) -----------------------

#[test]
fn failover_aliases_translate_like_go() {
    let cases = [
        (
            inj(|i| i.primary_refused_ms = Some(15000)),
            FailoverPlan {
                apply: vec![set(HTTP_PROXY, false)],
                restore: vec![set(HTTP_PROXY, true)],
                restore_after: Duration::from_millis(15000),
            },
        ),
        (
            // A timeout toxic accepts the connection and never answers.
            inj(|i| i.primary_hang_ms = Some(30000)),
            FailoverPlan {
                apply: vec![add(HTTP_PROXY, "timeout", json!({"timeout": 30000}))],
                restore: vec![remove(HTTP_PROXY, "x")],
                restore_after: Duration::from_millis(30000),
            },
        ),
        (
            inj(|i| i.primary_latency_ms = Some(3000)),
            FailoverPlan {
                apply: vec![add(HTTP_PROXY, "latency", json!({"latency": 3000}))],
                restore: vec![remove(HTTP_PROXY, "x")],
                restore_after: Duration::from_millis(3000),
            },
        ),
        (
            // f05: only the SSE leg goes down; both HTTP legs stay up.
            inj(|i| i.sse_down_ms = Some(20000)),
            FailoverPlan {
                apply: vec![set(SSE_PROXY, false)],
                restore: vec![set(SSE_PROXY, true)],
                restore_after: Duration::from_millis(20000),
            },
        ),
    ];
    for (i, want) in cases {
        assert_eq!(plan_failover_inject(&i).expect("plan"), want, "{i:?}");
    }
}

#[test]
fn failover_inject_without_a_name_uses_primary_fault() {
    let i = Inject {
        primary_latency_ms: Some(10),
        ..Inject::default()
    };
    let plan = plan_failover_inject(&i).expect("plan");
    assert_eq!(plan.restore, vec![remove(HTTP_PROXY, "primary_fault")]);
}

#[test]
fn failover_inject_the_rig_cannot_apply_is_an_error() {
    // Never a silent no-op: event validation rejects these first, so
    // reaching the planner with one is a rig bug.
    assert!(plan_failover_inject(&inj(|i| i.sse_latency_ms = Some(1))).is_err());
    assert!(plan_failover_inject(&inj(|i| i.both_down_ms = Some(1))).is_err());
    assert!(plan_failover_inject(&inj(|_| {})).is_err());
}

// --- self-restoring failover events -----------------------------------------

fn enabled(proxy: &str, on: bool) -> (String, serde_json::Value) {
    (format!("POST /proxies/{proxy}"), json!({ "enabled": on }))
}

#[test]
fn failover_inject_applies_now_and_restores_after_its_duration() {
    let (_srv, seen, tp) = admin(|_| StubReply::json("{}"));
    let events = Arc::new(Events::new(tp));
    let started = Instant::now();
    let restore = events.failover_inject(&inj(|i| i.primary_refused_ms = Some(300)));
    // Applied before failover_inject returns (pre-init injects must be in
    // place before the client's first fetch).
    assert_eq!(sent(&seen), vec![enabled(HTTP_PROXY, false)]);
    restore.join().expect("restore thread");
    assert!(started.elapsed() >= Duration::from_millis(300));
    assert_eq!(
        sent(&seen),
        vec![enabled(HTTP_PROXY, false), enabled(HTTP_PROXY, true)]
    );
    assert!(events.errors().is_empty());
}

#[test]
fn failover_inject_restores_at_once_when_the_scenario_ends() {
    let (_srv, seen, tp) = admin(|_| StubReply::json("{}"));
    let events = Arc::new(Events::new(tp));
    let restore = events.failover_inject(&inj(|i| i.sse_down_ms = Some(60_000)));
    let started = Instant::now();
    events.cancel();
    restore.join().expect("restore thread");
    // The fault never outlives its scenario.
    assert!(started.elapsed() < Duration::from_millis(500));
    assert_eq!(
        sent(&seen),
        vec![enabled(SSE_PROXY, false), enabled(SSE_PROXY, true)]
    );
}

#[test]
fn scheduled_failover_event_waits_for_its_at_ms() {
    let (_srv, seen, tp) = admin(|_| StubReply::json("{}"));
    let events = Arc::new(Events::new(tp));
    let ev = Event {
        at_ms: 200,
        inject: Some(inj(|i| i.primary_refused_ms = Some(100))),
        ..Event::default()
    };
    let started = Instant::now();
    let t = events.schedule_failover(ev);
    std::thread::sleep(Duration::from_millis(100));
    assert!(sent(&seen).is_empty(), "fired before at_ms");
    t.join().expect("event thread");
    assert!(started.elapsed() >= Duration::from_millis(300));
    assert_eq!(
        sent(&seen),
        vec![enabled(HTTP_PROXY, false), enabled(HTTP_PROXY, true)]
    );
    events.cancel();
}

#[test]
fn scheduled_failover_event_cancelled_never_applies() {
    let (_srv, seen, tp) = admin(|_| StubReply::json("{}"));
    let events = Arc::new(Events::new(tp));
    let ev = Event {
        at_ms: 5000,
        inject: Some(inj(|i| i.primary_refused_ms = Some(100))),
        ..Event::default()
    };
    let t = events.schedule_failover(ev);
    events.cancel();
    t.join().expect("event thread");
    assert!(sent(&seen).is_empty());
}

#[test]
fn failover_admin_failures_are_recorded() {
    let (_srv, _, tp) = admin(|_| StubReply::status(500));
    let events = Arc::new(Events::new(tp));
    events
        .failover_inject(&inj(|i| i.primary_refused_ms = Some(10)))
        .join()
        .expect("restore thread");
    assert_eq!(events.errors().len(), 2, "{:?}", events.errors());
}

// --- rig setup ---------------------------------------------------------------

#[test]
fn pre_init_injects_split_from_scheduled_events() {
    let at = |ms: u64| Event {
        at_ms: ms,
        inject: Some(inj(|i| i.primary_latency_ms = Some(ms + 1))),
        ..Event::default()
    };
    let (pre, scheduled) = split_pre_init(&[at(0), at(2000), at(0)]);
    assert_eq!(
        pre.iter().map(|i| i.primary_latency_ms).collect::<Vec<_>>(),
        vec![Some(1), Some(1)]
    );
    assert_eq!(
        scheduled.iter().map(|e| e.at_ms).collect::<Vec<_>>(),
        vec![2000]
    );
}

#[test]
fn upstream_generations_by_role() {
    let ups = [
        Upstream {
            role: "secondary".to_owned(),
            generation: 41,
        },
        Upstream {
            role: "primary".to_owned(),
            generation: 42,
        },
    ];
    assert_eq!(upstream_generations(&ups), Ok((42, 41)));
    // The failover rig has no upstreams block: both legs at generation 0.
    assert_eq!(upstream_generations(&[]), Ok((0, 0)));
    // An unknown role must not be ignored: the scenario would run with the
    // wrong generations.
    let bad = [Upstream {
        role: "tertiary".to_owned(),
        generation: 1,
    }];
    assert!(upstream_generations(&bad).is_err());
}

#[test]
fn sse_endpoint_disabled_or_unset_turns_sse_off() {
    let s = |e: &str| Setup {
        sse_endpoint: e.to_owned(),
        ..Setup::default()
    };
    assert!(!sse_enabled(&s("")));
    assert!(!sse_enabled(&s("disabled")));
    assert!(sse_enabled(&s("chaos")));
}

#[test]
fn rig_scenario_selection_by_number() {
    // CHAOS_ONLY/CHAOS_SKIP name the failover and ordering files by their
    // f/o number, as the single-upstream rig names 05.
    let sel = |f: &str, only: &[String], skip: &[String]| selected(scenario_number(f), only, skip);
    let only = vec!["f02".to_owned(), "o03".to_owned()];
    assert!(sel("f02-primary-hang.yaml", &only, &[]));
    assert!(!sel("f01-primary-refused.yaml", &only, &[]));
    let skip = vec!["o01".to_owned()];
    assert!(!sel("o01-secondary-newer.yaml", &[], &skip));
    assert!(sel("o02-secondary-older.yaml", &[], &skip));
}

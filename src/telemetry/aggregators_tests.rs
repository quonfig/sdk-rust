//! Ported from `sdk-go/internal/telemetry/aggregator_caps_test.go`,
//! `eval_summary_aggregator_test.go`, `example_context_aggregator_test.go`
//! and `telemetry.go`'s redaction, plus the D12 (a) `%v` encoding.

use super::*;
use crate::config::{ProvidedData, ValueType};

fn sv(value_type: ValueType, data: ValueData) -> StoredValue {
    StoredValue {
        value_type,
        data: Some(data),
        confidential: false,
    }
}

fn wire(e: Option<Event>) -> Json {
    serde_json::to_value(e.expect("an event")).unwrap()
}

fn record(a: &mut EvalSummaries, id: &str, value: &StoredValue) {
    a.record(EvalMatch {
        config_id: id,
        config_key: &format!("k-{id}"),
        config_type: "config",
        rule_index: 0,
        weighted_index: 0,
        value,
        reportable: None,
        reason: 1,
    });
}

#[test]
fn eval_summary_cap_keeps_counting_existing_keys() {
    let v = sv(ValueType::String, ValueData::String("v".into()));
    let mut a = EvalSummaries::new(2);
    for i in 0..4 {
        record(&mut a, &format!("c{i}"), &v);
    }
    record(&mut a, "c0", &v);
    let w = wire(a.take());
    let summaries = w["summaries"]["summaries"].as_array().unwrap();
    assert_eq!(summaries.len(), 2);
    assert_eq!(summaries[0]["key"], "k-c0");
    assert_eq!(summaries[0]["counters"][0]["count"], 2);
    assert!(a.take().is_none(), "take clears the window");
}

#[test]
fn selected_value_wraps_scalars_and_uses_go_v_for_the_rest() {
    let cases = [
        (
            sv(ValueType::Bool, ValueData::Bool(true)),
            json!({"bool": true}),
        ),
        (sv(ValueType::Int, ValueData::Int(5)), json!({"int": 5})),
        (
            sv(ValueType::Double, ValueData::Double(1.5)),
            json!({"double": 1.5}),
        ),
        (
            sv(ValueType::String, ValueData::String("s".into())),
            json!({"string": "s"}),
        ),
        (
            sv(
                ValueType::StringList,
                ValueData::StringList(vec!["a".into(), "b".into()]),
            ),
            json!({"stringList": ["a", "b"]}),
        ),
        // D12 (a): Go's %v of a decoded JSON object.
        (
            sv(
                ValueType::Json,
                ValueData::Json(json!({"b": [1, 2.5], "a": 1})),
            ),
            json!({"string": "map[a:1 b:[1 2.5]]"}),
        ),
        (
            sv(
                ValueType::Provided,
                ValueData::Provided(ProvidedData {
                    source: "ENV_VAR".into(),
                    lookup: "NAME".into(),
                }),
            ),
            json!({"string": "&{ENV_VAR NAME}"}),
        ),
        (
            StoredValue {
                value_type: ValueType::String,
                data: None,
                confidential: false,
            },
            json!({"string": "<nil>"}),
        ),
    ];
    for (v, want) in cases {
        assert_eq!(selected_wire(&v), want, "{v:?}");
    }
    assert_eq!(
        go_string_value(&sv(ValueType::Double, ValueData::Double(1e6))),
        "1e+06"
    );
}

#[test]
fn redaction_hashes_the_stored_string_form() {
    // ITD telemetry.yaml: md5("hello.world") starts 18aa7.
    let v = sv(ValueType::String, ValueData::String("hello.world".into()));
    assert_eq!(redact(&v), "*****18aa7");
    let provided = sv(
        ValueType::Provided,
        ValueData::Provided(ProvidedData {
            source: "ENV_VAR".into(),
            lookup: "NAME".into(),
        }),
    );
    let want = format!(
        "*****{}",
        &format!("{:x}", Md5::digest(b"&{ENV_VAR NAME}"))[..5]
    );
    assert_eq!(redact(&provided), want);
}

fn set(name: &str, props: &[(&str, ContextValue)]) -> ContextSet {
    vec![(
        name.to_owned(),
        Arc::new(
            props
                .iter()
                .map(|(k, v)| ((*k).to_owned(), v.clone()))
                .collect(),
        ),
    )]
}

#[test]
fn shape_cap_counts_field_pairs_and_existing_fields_update() {
    let mut a = Shapes::new(3);
    a.record(&set("user", &[("a", 1.into()), ("b", 2.into())]));
    a.record(&set("team", &[("c", "x".into()), ("d", "y".into())]));
    let (_, retyped) = a.record(&set("user", &[("a", "now-a-string".into())]));
    assert!(retyped);
    let w = wire(a.take());
    let shapes = w["contextShapes"]["shapes"].as_array().unwrap();
    let n: usize = shapes
        .iter()
        .map(|s| s["fieldTypes"].as_object().unwrap().len())
        .sum();
    assert_eq!(n, 3);
    let user = shapes.iter().find(|s| s["name"] == "user").unwrap();
    assert_eq!(user["fieldTypes"]["a"], 2);
}

#[test]
fn field_types_match_go() {
    let mut a = Shapes::new(100);
    a.record(&set(
        "u",
        &[
            ("i", 1.into()),
            ("s", "x".into()),
            ("n", ContextValue::Null),
            ("d", 1.5.into()),
            ("b", true.into()),
            ("l", vec!["a"].into()),
        ],
    ));
    let w = wire(a.take());
    assert_eq!(
        w["contextShapes"]["shapes"][0]["fieldTypes"],
        json!({"i": 1, "s": 2, "n": 2, "d": 4, "b": 5, "l": 10})
    );
}

fn examples(cap: usize, seen: usize) -> (Examples, Arc<std::sync::Mutex<Instant>>) {
    let clock = Arc::new(std::sync::Mutex::new(Instant::now()));
    let c = Arc::clone(&clock);
    (
        Examples::new(cap, seen, Arc::new(move || *crate::sync::lock(&c))),
        clock,
    )
}

#[test]
fn example_cap_and_seen_cap_drop_newest() {
    let (mut a, _) = examples(2, 100);
    for i in 0..5 {
        a.record(&set("user", &[("key", format!("u{i}").into())]));
    }
    let w = wire(a.take());
    assert_eq!(
        w["exampleContexts"]["examples"].as_array().unwrap().len(),
        2
    );

    let (mut a, _) = examples(100, 2);
    for i in 0..5 {
        let (_, settled) = a.record(&set("user", &[("key", format!("u{i}").into())]));
        assert_eq!(settled, i < 2);
    }
    let w = wire(a.take());
    assert_eq!(
        w["exampleContexts"]["examples"].as_array().unwrap().len(),
        2
    );
}

#[test]
fn examples_need_an_identity_and_repeat_hourly() {
    let (mut a, clock) = examples(100, 100);
    assert_eq!(
        a.record(&set("user", &[("name", "x".into())])),
        (None, true)
    );
    assert_eq!(a.record(&set("user", &[("key", "".into())])), (None, true));
    let u = set("user", &[("key", "u1".into()), ("name", "a".into())]);
    a.record(&u);
    // Same group key, other values: the first example stays.
    a.record(&set("user", &[("key", "u1".into()), ("name", "b".into())]));
    let w = wire(a.take());
    assert_eq!(
        w["exampleContexts"]["examples"][0]["contextSet"]["contexts"][0]["values"]["name"],
        "a"
    );
    a.record(&u);
    assert!(a.take().is_none(), "sent within the hour");
    *crate::sync::lock(&clock) += EXAMPLE_SEEN_TTL;
    a.record(&u);
    assert!(a.take().is_some(), "sent again after an hour");
}

#[test]
fn group_key_uses_key_then_tracking_id() {
    let mut s = set("user", &[("key", 7.into())]);
    s.extend(set("device", &[("trackingId", "t".into())]));
    s.extend(set("team", &[("name", "x".into())]));
    assert_eq!(group_key(&s), "device=t|team|user=7");
}

#[test]
fn failover_event_only_when_a_counter_is_set() {
    let f = Failover::default();
    assert!(f.take().is_none());
    f.hedge_fired();
    let w = wire(f.take());
    assert_eq!(w["failover"]["hedgeFired"], 1);
    assert_eq!(w["failover"]["resolvedFromLkg"], 0);
    assert!(f.take().is_none());
}

/// `take` is atomic with recording (Go `GetAndClear` under a mutex): a
/// window that carries a count always carries its start stamp.
#[test]
fn failover_take_never_ships_a_window_without_a_start() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let f = std::sync::Arc::new(Failover::default());
    let stop = std::sync::Arc::new(AtomicBool::new(false));
    let writers: Vec<_> = (0..4)
        .map(|i| {
            let (f, stop) = (std::sync::Arc::clone(&f), std::sync::Arc::clone(&stop));
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    match i % 3 {
                        0 => f.hedge_fired(),
                        1 => f.guard_rejected(),
                        _ => f.resolved_from(i % 2),
                    }
                }
            })
        })
        .collect();
    let mut windows = 0;
    let until = std::time::Instant::now() + std::time::Duration::from_millis(500);
    while std::time::Instant::now() < until {
        if let Some(Event::Failover(w)) = f.take() {
            windows += 1;
            assert_ne!(w.start, 0, "window {windows} shipped with start=0");
        }
    }
    stop.store(true, Ordering::Relaxed);
    for w in writers {
        w.join().unwrap();
    }
    if let Some(Event::Failover(w)) = f.take() {
        assert_ne!(w.start, 0, "the final window shipped with start=0");
    }
    assert!(windows > 0);
}

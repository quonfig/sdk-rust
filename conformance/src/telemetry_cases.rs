//! ITD `function: post` cases (`tests/eval/telemetry.yaml`,
//! `tests/eval/post.yaml`), ported from sdk-go
//! `internal/fixtures/telemetry_helpers_test.go`.

use std::collections::HashMap;

use quonfig::test_hooks::BootstrapEnv;
use quonfig::{Client, ContextValue, Contexts};
use serde_json::Value;

use crate::eval_cases::{
    CaseEnvGuard, case_env_lookup, context_tiers, context_value, json_eq, workspace_dir,
};

// --- function: post (ITD telemetry.yaml, post.yaml) -------------------------

/// The config a context case evaluates to hand its context to the SDK (Go
/// `telemetryContextProbeKey`).
const TELEMETRY_PROBE_KEY: &str = "brand.new.string";

/// sdk-go `startTelemetryClient` + `assertTelemetryPost`: a real datadir
/// client with an SDK key, telemetry pointed at a local stub and a 1h
/// interval, driven through public calls, then closed: `close()` runs the
/// SDK's own final send, so the stub holds exactly the bytes the SDK sends.
pub(crate) fn run_post_case(case: &Value) -> Result<(), String> {
    use quonfig::ContextTelemetryMode;
    use quonfig::test_hooks::TelemetryStub;

    let _env = CaseEnvGuard::set_with_keysets(&case["env_vars"], &case["keysets"])?;
    let stub = TelemetryStub::start();
    let mut b = Client::builder()
        .datadir(workspace_dir()?)
        .environment("Production")
        .bootstrap_env(BootstrapEnv::from_map(HashMap::new()))
        .env_lookup(case_env_lookup)
        .sdk_key("itd-telemetry-key")
        .telemetry_url(stub.url())
        .telemetry_sync_interval(std::time::Duration::from_secs(3600));
    if let Some(over) = case["client_overrides"].as_object() {
        for (k, v) in over {
            match k.as_str() {
                "collect_evaluation_summaries" => {
                    b = b.collect_evaluation_summaries(
                        v.as_bool()
                            .ok_or("collect_evaluation_summaries is not a bool")?,
                    );
                }
                "context_upload_mode" => {
                    let mode = match v.as_str().unwrap_or("").trim_start_matches(':') {
                        "none" => ContextTelemetryMode::None,
                        "shape_only" => ContextTelemetryMode::Shapes,
                        "periodic_example" => ContextTelemetryMode::PeriodicExample,
                        other => return Err(format!("unknown context_upload_mode {other:?}")),
                    };
                    b = b.context_telemetry_mode(mode);
                }
                other => return Err(format!("unsupported telemetry client_override {other:?}")),
            }
        }
    }
    let tiers = context_tiers(&case["contexts"])?;
    if let Some(g) = tiers.global.clone() {
        b = b.global_context(g);
    }
    let client = b.build().map_err(|e| e.to_string())?;

    let data = &case["data"];
    match case["aggregator"].as_str() {
        Some("evaluation_summary") => {
            let read = |key: &str, ctx: Option<&Contexts>| match ctx {
                Some(c) => drop(client.with_context(c.clone()).evaluate_details(key)),
                None => drop(client.evaluate_details(key, None)),
            };
            for key in data["keys"].as_array().into_iter().flatten() {
                read(
                    key.as_str().ok_or("data.keys holds a non-string")?,
                    tiers.block.as_ref(),
                );
            }
            for key in data["keys_without_context"]
                .as_array()
                .into_iter()
                .flatten()
            {
                read(
                    key.as_str()
                        .ok_or("data.keys_without_context holds a non-string")?,
                    None,
                );
            }
        }
        Some("context_shape" | "example_contexts") => {
            let sets: Vec<&Value> = match data {
                Value::Array(items) => items.iter().collect(),
                other => vec![other],
            };
            for set in sets {
                let map = set.as_object().ok_or("context data is not a map")?;
                let mut ctx = Contexts::new();
                for (name, props) in map {
                    let props = props
                        .as_object()
                        .ok_or_else(|| format!("context {name:?} is not a map"))?;
                    let props: Vec<(String, ContextValue)> = props
                        .iter()
                        .map(|(k, v)| Ok((k.clone(), context_value(v)?)))
                        .collect::<Result<_, String>>()?;
                    ctx = ctx.with(name.clone(), props);
                }
                let _ = client.get_string(TELEMETRY_PROBE_KEY, Some(&ctx));
            }
        }
        other => return Err(format!("unknown aggregator {other:?}")),
    }
    client.close();

    let mut events = Vec::new();
    for req in stub.requests() {
        if req.line != "POST /api/v1/telemetry/" {
            return Err(format!("telemetry request went to {:?}", req.line));
        }
        let payload: Value = serde_json::from_slice(&req.body)
            .map_err(|e| format!("telemetry body is not JSON: {e}"))?;
        events.extend(payload["events"].as_array().cloned().unwrap_or_default());
    }
    let of_kind =
        |wire: &str| -> Vec<Value> { events.iter().filter_map(|e| e.get(wire).cloned()).collect() };
    let expected = &case["expected_data"];
    match case["aggregator"].as_str() {
        Some("evaluation_summary") => assert_summaries(&of_kind("summaries"), expected),
        Some("context_shape") => assert_shapes(&of_kind("contextShapes"), expected),
        _ => assert_examples(&of_kind("exampleContexts"), expected),
    }
}

/// One counter as Go `summaryRow` prints it.
fn summary_row(key: &str, ty: &str, c: &Value, selected: String) -> String {
    let n = |v: &Value| v.as_f64().unwrap_or(0.0) as i64;
    format!(
        "key={key} type={} count={} reason={} row={} cond={} weighted={} selected={selected}",
        ty.to_uppercase(),
        n(&c["count"]),
        n(&c["reason"]),
        n(&c["configRowIndex"]),
        n(&c["conditionalValueIndex"]),
        n(&c["weightedValueIndex"]),
    )
}

/// The canonical JSON of a selectedValue wrapper. `{redacted: true}` in
/// the expectation matches `{string: "*****<5 lowercase hex>"}`.
fn canonical_selected(v: &Value) -> String {
    fn canon(v: &Value) -> Value {
        match v {
            Value::Number(n) => match n.as_f64() {
                Some(f) if f.fract() == 0.0 && f.abs() < 9e15 => Value::from(f as i64),
                _ => v.clone(),
            },
            Value::Array(a) => Value::Array(a.iter().map(canon).collect()),
            Value::Object(m) => {
                Value::Object(m.iter().map(|(k, v)| (k.clone(), canon(v))).collect())
            }
            other => other.clone(),
        }
    }
    canon(v).to_string()
}

fn is_redacted(v: &Value) -> bool {
    v.as_object().is_some_and(|m| m.len() == 1)
        && v["string"].as_str().is_some_and(|s| {
            s.len() == 10
                && s.starts_with("*****")
                && s[5..]
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
}

fn assert_summaries(events: &[Value], expected: &Value) -> Result<(), String> {
    let mut got = Vec::new();
    for e in events {
        for s in e["summaries"].as_array().into_iter().flatten() {
            let key = s["key"].as_str().unwrap_or_default();
            let ty = s["type"].as_str().unwrap_or_default();
            for c in s["counters"].as_array().into_iter().flatten() {
                let sv = &c["selectedValue"];
                got.push((
                    summary_row(key, ty, c, canonical_selected(sv)),
                    is_redacted(sv),
                    key.to_owned(),
                ));
            }
        }
    }
    if expected.is_null() {
        if got.is_empty() {
            return Ok(());
        }
        return Err(format!(
            "expected no evaluation summaries, got {:?}",
            got.iter().map(|g| &g.0).collect::<Vec<_>>()
        ));
    }
    let list = expected
        .as_array()
        .ok_or("evaluation_summary expected_data is not a list")?;
    let mut want = Vec::new();
    for m in list {
        let sv = m
            .get("selected_value")
            .ok_or("expected row has no selected_value")?;
        let sum = &m["summary"];
        let c = serde_json::json!({
            "count": m["count"], "reason": m["reason"],
            "configRowIndex": sum["config_row_index"],
            "conditionalValueIndex": sum["conditional_value_index"],
            "weightedValueIndex": sum["weighted_value_index"],
        });
        let key = m["key"].as_str().unwrap_or_default();
        let redacted = sv.get("redacted").and_then(Value::as_bool) == Some(true);
        want.push((
            summary_row(
                key,
                m["type"].as_str().unwrap_or_default(),
                &c,
                canonical_selected(sv),
            ),
            redacted,
        ));
    }
    // A `{redacted: true}` row matches any well-formed redaction: compare
    // it without the selected value.
    let strip = |row: &str| {
        row.rsplit_once(" selected=")
            .map_or(row.to_owned(), |(a, _)| a.to_owned())
    };
    let mut g: Vec<String> = got
        .iter()
        .map(|(row, red, _)| {
            let wanted_redacted = want.iter().any(|(w, wr)| *wr && strip(w) == strip(row));
            if wanted_redacted && *red {
                strip(row)
            } else {
                row.clone()
            }
        })
        .collect();
    let mut w: Vec<String> = want
        .iter()
        .map(|(row, red)| if *red { strip(row) } else { row.clone() })
        .collect();
    g.sort();
    w.sort();
    if g == w {
        Ok(())
    } else {
        Err(format!(
            "evaluation summary mismatch:\n  got:  {g:#?}\n  want: {w:#?}"
        ))
    }
}

fn assert_shapes(events: &[Value], expected: &Value) -> Result<(), String> {
    let mut got = serde_json::Map::new();
    for e in events {
        for s in e["shapes"].as_array().into_iter().flatten() {
            let name = s["name"].as_str().unwrap_or_default().to_owned();
            if got.insert(name.clone(), s["fieldTypes"].clone()).is_some() {
                return Err(format!("context shape {name:?} reported more than once"));
            }
        }
    }
    if expected.is_null() {
        return if got.is_empty() {
            Ok(())
        } else {
            Err(format!("expected no context shapes, got {got:?}"))
        };
    }
    let mut want = serde_json::Map::new();
    for m in expected
        .as_array()
        .ok_or("context_shape expected_data is not a list")?
    {
        want.insert(
            m["name"].as_str().unwrap_or_default().to_owned(),
            m["field_types"].clone(),
        );
    }
    let (got, want) = (Value::Object(got), Value::Object(want));
    if json_eq(&got, &want) {
        Ok(())
    } else {
        Err(format!(
            "context shape mismatch:\n  got:  {got}\n  want: {want}"
        ))
    }
}

fn assert_examples(events: &[Value], expected: &Value) -> Result<(), String> {
    let mut got = Vec::new();
    for e in events {
        for ex in e["examples"].as_array().into_iter().flatten() {
            let mut flat = serde_json::Map::new();
            for c in ex["contextSet"]["contexts"]
                .as_array()
                .into_iter()
                .flatten()
            {
                flat.insert(
                    c["type"].as_str().unwrap_or_default().to_owned(),
                    c["values"].clone(),
                );
            }
            got.push(Value::Object(flat));
        }
    }
    if expected.is_null() {
        return if got.is_empty() {
            Ok(())
        } else {
            Err(format!("expected no example contexts, got {got:?}"))
        };
    }
    if got.len() != 1 {
        return Err(format!("expected exactly one example context, got {got:?}"));
    }
    if json_eq(&got[0], expected) {
        Ok(())
    } else {
        Err(format!(
            "example context mismatch:\n  got:  {}\n  want: {expected}",
            got[0]
        ))
    }
}

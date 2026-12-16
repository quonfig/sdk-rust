//! ITD `tests/openfeature/openfeature.yaml`: the OpenFeature provider cases.
//!
//! There is no Rust OpenFeature provider in v1 (it is the follow-up crate
//! `quonfig-openfeature`). These cases pin what such a provider reads from
//! the SDK, so the runner applies the provider mapping of the reference
//! provider, openfeature-go (`provider.go`, `typed.go`, `errors.go`), over
//! the public [`Client::evaluate_details`]: reason and error code come from
//! the details, and the requested type is checked against the details'
//! value, never coerced across types.

use std::collections::HashMap;

use quonfig::{
    Client, ContextValue, Contexts, ErrorCode, EvaluationDetails, Reason, Value as QValue,
};
use serde_json::Value;

use crate::eval_cases::{EvalCase, cases_in_file, json_eq};
use crate::itd_path;

/// Every case of `tests/openfeature/openfeature.yaml`, with IDs
/// `openfeature/<sanitized name>`.
///
/// # Errors
///
/// When ITD is missing or the file does not parse.
pub fn load_openfeature_cases() -> Result<Vec<EvalCase>, String> {
    cases_in_file(&itd_path(&["tests", "openfeature", "openfeature.yaml"])?)
}

/// The largest integer a double holds exactly.
const MAX_SAFE_INT: f64 = 9_007_199_254_740_991.0;

/// What the provider resolved.
#[derive(Debug)]
struct Resolution {
    value: Value,
    reason: &'static str,
    error_code: Option<&'static str>,
}

/// Runs one case against `client`.
///
/// # Errors
///
/// A message saying how the case failed.
pub fn run_openfeature_case(client: &Client, case: &Value) -> Result<(), String> {
    let function = case["function"].as_str().ok_or("case has no function")?;
    let ty = case["type"].as_str().unwrap_or_default();
    let key = case["input"]["key"]
        .as_str()
        .ok_or("case has no input.key")?;
    let default = case["input"]["default"].clone();
    let mapping = case["provider_options"]["targetingKeyMapping"]
        .as_str()
        .unwrap_or("user.id");
    let ctx = map_context(&case["of_context"], mapping)?;

    let details = client.evaluate_details(key, ctx.as_ref());
    let got = resolve(&details, function, ty, default)?;

    let expected = &case["expected"];
    let mut problems = Vec::new();
    if !json_eq(&got.value, &expected["value"]) {
        problems.push(format!("value {} != {}", got.value, expected["value"]));
    }
    if let Some(reason) = expected["reason"].as_str() {
        if got.reason != reason {
            problems.push(format!("reason {} != {reason}", got.reason));
        }
    }
    if let Some(code) = expected["error_code"].as_str() {
        if got.error_code != Some(code) {
            problems.push(format!("error code {:?} != {code}", got.error_code));
        }
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(format!("{} (details: {details:?})", problems.join("; ")))
    }
}

/// openfeature-go `MapContext`: a flat bag; `targetingKey` goes to the
/// mapped property; every other key splits at its first dot into context
/// and property.
fn map_context(of_context: &Value, mapping: &str) -> Result<Option<Contexts>, String> {
    let Some(flat) = of_context.as_object() else {
        return Ok(None);
    };
    let mut named: HashMap<String, Vec<(String, ContextValue)>> = HashMap::new();
    for (k, v) in flat {
        let path = if k == "targetingKey" {
            mapping
        } else {
            k.as_str()
        };
        let (ctx, prop) = path.split_once('.').unwrap_or(("", path));
        let v = match v {
            Value::String(s) => ContextValue::from(s.as_str()),
            Value::Bool(b) => ContextValue::from(*b),
            Value::Number(n) => match n.as_i64() {
                Some(i) => ContextValue::from(i),
                None => ContextValue::from(n.as_f64().ok_or("bad number")?),
            },
            other => return Err(format!("unsupported of_context value {other}")),
        };
        named
            .entry(ctx.to_owned())
            .or_default()
            .push((prop.to_owned(), v));
    }
    Ok(Some(
        named
            .into_iter()
            .fold(Contexts::new(), |c, (name, props)| c.with(name, props)),
    ))
}

fn reason_str(r: Reason) -> &'static str {
    match r {
        Reason::Static => "STATIC",
        Reason::TargetingMatch => "TARGETING_MATCH",
        Reason::Split => "SPLIT",
        Reason::Default => "DEFAULT",
        Reason::Error => "ERROR",
        _ => "UNKNOWN",
    }
}

fn resolve(
    details: &EvaluationDetails,
    function: &str,
    ty: &str,
    default: Value,
) -> Result<Resolution, String> {
    // errors.go reasonFor / resolutionErrorFor.
    if let Some(code) = details.error_code() {
        let reason = if code == ErrorCode::FlagNotFound {
            "DEFAULT"
        } else {
            "ERROR"
        };
        return Ok(Resolution {
            value: default,
            reason,
            error_code: Some(code.as_str()),
        });
    }
    let Some(value) = details.value() else {
        return Ok(Resolution {
            value: default,
            reason: reason_str(details.reason()),
            error_code: None,
        });
    };
    // typed.go: the requested type, never a cross-type coercion.
    let typed: Result<Value, &'static str> = match (function, value) {
        ("resolveBooleanValue", QValue::Bool(b)) => Ok((*b).into()),
        ("resolveStringValue", QValue::String(s) | QValue::LogLevel(s)) => Ok(s.clone().into()),
        ("resolveNumberValue", QValue::Int(i)) if ty == "INT" => Ok((*i).into()),
        ("resolveNumberValue", QValue::Double(f))
            if ty == "INT" && f.fract() == 0.0 && f.abs() <= MAX_SAFE_INT =>
        {
            Ok((*f as i64).into())
        }
        ("resolveNumberValue", QValue::Double(f)) if ty != "INT" => Ok((*f).into()),
        ("resolveNumberValue", QValue::Int(i)) => Ok((*i as f64).into()),
        ("resolveObjectValue", QValue::StringList(l)) => Ok(l.clone().into()),
        ("resolveObjectValue", QValue::Json(v)) => Ok(v.clone()),
        _ => Err("TYPE_MISMATCH"),
    };
    Ok(match typed {
        Ok(v) => Resolution {
            value: v,
            reason: reason_str(details.reason()),
            error_code: None,
        },
        Err(code) => Resolution {
            value: default,
            reason: "ERROR",
            error_code: Some(code),
        },
    })
}

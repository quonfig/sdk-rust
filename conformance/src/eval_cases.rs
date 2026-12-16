//! The ITD eval cases (`tests/eval/*.yaml`) and how the runner drives them.
//!
//! Until the typed getters land (milestone 4) the runner reads values
//! through the internal evaluator seam, `quonfig::test_hooks::evaluate`,
//! and applies a stand-in for the typed-getter contract written in
//! `tests/eval/get.yaml`. The seam resolves segments, weighted values and
//! ENV_VAR values; a case's `env_vars` reach the shared client through its
//! `env_lookup`, never the process environment. Cases the evaluator cannot
//! answer yet are listed in `conformance/pending.txt`, which only shrinks
//! (plan section 8).

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::OnceLock;

use quonfig::test_hooks::{BootstrapEnv, Evaluation, RawValue, evaluate, parse_duration};
use quonfig::{Client, ContextValue, Contexts};
use serde_json::Value;

use crate::{itd_path, read_yaml};

/// One ITD eval case.
#[derive(Debug, Clone)]
pub struct EvalCase {
    /// `<file stem>/<sanitized name>`, unique within the file (the shape
    /// of ITD's `generators/src/shared/case-id.ts`: snake_case, `_2` for a
    /// repeated name).
    pub id: String,
    /// The case as written in the YAML.
    pub case: Value,
}

/// Every case of every `tests/eval/*.yaml`, in file order.
///
/// # Errors
///
/// When ITD is missing or a file does not parse.
pub fn load_eval_cases() -> Result<Vec<EvalCase>, String> {
    let dir = itd_path(&["tests", "eval"])?;
    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .map_err(|e| format!("read {}: {e}", dir.display()))?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "yaml"))
        .collect();
    files.sort();
    if files.is_empty() {
        return Err(format!("no eval YAML under {}", dir.display()));
    }
    let mut out = Vec::new();
    for path in files {
        out.extend(cases_in(&path)?);
    }
    Ok(out)
}

fn cases_in(path: &Path) -> Result<Vec<EvalCase>, String> {
    let doc = read_yaml(path)?;
    let stem = path
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut out = Vec::new();
    for group in doc["tests"].as_array().into_iter().flatten() {
        for case in group["cases"].as_array().into_iter().flatten() {
            let name = sanitize(case["name"].as_str().unwrap_or_default());
            let n = seen.entry(name.clone()).or_insert(0);
            *n += 1;
            let suffix = if *n > 1 { format!("{name}_{n}") } else { name };
            out.push(EvalCase {
                id: format!("{stem}/{suffix}"),
                case: case.clone(),
            });
        }
    }
    Ok(out)
}

/// ITD `case-id.ts` `sanitize`: lower case, runs of other characters to
/// `_`, no leading or trailing `_`; empty is `unnamed`.
pub fn sanitize(name: &str) -> String {
    let mut s = String::with_capacity(name.len());
    for c in name.to_lowercase().chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            s.push(c);
        } else if !s.ends_with('_') {
            s.push('_');
        }
    }
    let s = s.trim_matches('_');
    if s.is_empty() {
        "unnamed".to_owned()
    } else {
        s.to_owned()
    }
}

/// The case IDs in `pending.txt`: one per line, `#` comments and blank
/// lines ignored.
pub fn pending_ids(text: &str) -> BTreeSet<String> {
    text.lines()
        .map(|l| l.split('#').next().unwrap_or_default().trim())
        .filter(|l| !l.is_empty())
        .map(str::to_owned)
        .collect()
}

/// The variables every SDK harness sets for every case (sdk-go
/// `internal/fixtures/test_helpers_test.go` `testEnvVars`).
/// `MISSING_ENV_VAR` is never set.
const HARNESS_ENV: &[(&str, &str)] = &[("IS_A_NUMBER", "1234"), ("NOT_A_NUMBER", "not_a_number")];

thread_local! {
    /// The running case's `env_vars`. A case runs on one thread and the
    /// evaluator reads ENV_VAR values on the calling thread, so cases can
    /// run in parallel against one shared client without touching the
    /// process environment.
    static CASE_ENV: RefCell<HashMap<String, String>> = RefCell::new(HashMap::new());
}

/// The shared client's `env_lookup`: the case's `env_vars`, then the
/// harness variables.
fn case_env_lookup(name: &str) -> Option<String> {
    CASE_ENV
        .with(|env| env.borrow().get(name).cloned())
        .or_else(|| {
            HARNESS_ENV
                .iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| (*v).to_owned())
        })
}

/// Sets the case's `env_vars` for this thread until dropped.
struct CaseEnvGuard;

impl CaseEnvGuard {
    fn set(env_vars: &Value) -> Result<Self, String> {
        let mut vars = HashMap::new();
        if let Some(map) = env_vars.as_object() {
            for (k, v) in map {
                // go.ts envVarLines: null is the empty string, anything
                // else its string form.
                let v = match v {
                    Value::Null => String::new(),
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                vars.insert(k.clone(), v);
            }
        } else if !env_vars.is_null() {
            return Err("env_vars is not a map".into());
        }
        CASE_ENV.with(|env| *env.borrow_mut() = vars);
        Ok(Self)
    }
}

impl Drop for CaseEnvGuard {
    fn drop(&mut self) {
        CASE_ENV.with(|env| env.borrow_mut().clear());
    }
}

/// The shared datadir client every case reads: ITD's
/// `data/integration-tests` workspace in `Production`, with no bootstrap
/// variables (sdk-go's `mustPublicClient`), reading ENV_VAR values through
/// [`case_env_lookup`].
fn client() -> Result<&'static Client, String> {
    static CLIENT: OnceLock<Result<Client, String>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            let dir = itd_path(&["data", "integration-tests"])?;
            Client::builder()
                .datadir(dir)
                .environment("Production")
                .bootstrap_env(BootstrapEnv::from_map(HashMap::new()))
                .env_lookup(case_env_lookup)
                .build()
                .map_err(|e| e.to_string())
        })
        .as_ref()
        .map_err(Clone::clone)
}

/// Runs one case.
///
/// # Errors
///
/// A message saying how the case failed, or that the runner does not
/// support it yet.
pub fn run_case(case: &Value) -> Result<(), String> {
    let function = case["function"].as_str().unwrap_or_default();
    if !matches!(function, "get" | "enabled") {
        return Err(format!("function {function:?} is not supported yet"));
    }
    if let Some(over) = case["client_overrides"].as_object() {
        if let Some(k) = over.keys().find(|k| *k != "on_no_default") {
            return Err(format!("client_override {k:?} is not supported yet"));
        }
    }
    let _env = CaseEnvGuard::set(&case["env_vars"])?;
    let input = &case["input"];
    let key = input["key"]
        .as_str()
        .or_else(|| input["flag"].as_str())
        .ok_or("case has no input.key or input.flag")?;
    let tiers = context_tiers(&case["contexts"])?;
    let refs: Vec<&Contexts> = tiers.iter().collect();
    let expected = &case["expected"];

    // ITD shared/repeat.ts: evaluate `repeat` times and compare the set of
    // values seen.
    if let Some(repeat) = case.get("repeat") {
        let repeat = repeat
            .as_u64()
            .filter(|n| *n >= 1)
            .ok_or("repeat must be a positive integer")?;
        let want = expected["values_seen"]
            .as_array()
            .filter(|v| !v.is_empty())
            .ok_or("repeat needs a non-empty expected.values_seen")?;
        let mut seen: Vec<Value> = Vec::new();
        for _ in 0..repeat {
            let got = read(case, function, key, &refs)?;
            if !seen.iter().any(|v| json_eq(v, &got)) {
                seen.push(got);
            }
        }
        let same =
            seen.len() == want.len() && want.iter().all(|w| seen.iter().any(|v| json_eq(v, w)));
        return if same {
            Ok(())
        } else {
            Err(format!("values seen {seen:?}, want {want:?}"))
        };
    }

    let got = read(case, function, key, &refs)?;
    let want = if case["type"] == "DURATION" {
        expected.get("millis").or_else(|| expected.get("value"))
    } else {
        expected.get("value")
    }
    .ok_or("case has no expected.value (only value reads are supported yet)")?;
    if json_eq(&got, want) {
        Ok(())
    } else {
        let eval = evaluate(client()?, key, &refs);
        Err(format!("got {got}, want {want} (evaluation: {eval:?})"))
    }
}

/// One read: `enabled`, or a typed `get` with the caller's default (or
/// null) when there is no value. A duration reads as its milliseconds.
fn read(case: &Value, function: &str, key: &str, tiers: &[&Contexts]) -> Result<Value, String> {
    let eval = evaluate(client()?, key, tiers);
    if function == "enabled" {
        return Ok(Value::Bool(matches!(
            &eval,
            Evaluation::Match(m) if m.value == RawValue::Bool(true)
        )));
    }
    let ty = case["type"].as_str().unwrap_or_default();
    let ty = if ty.is_empty() {
        infer_type(&case["expected"]["value"])?
    } else {
        ty
    };
    Ok(match typed_read(&eval, ty)? {
        Some(v) => v,
        None => case["input"].get("default").cloned().unwrap_or(Value::Null),
    })
}

/// go.ts `goGetterFor` with no `type`: pick the getter from the value.
fn infer_type(v: &Value) -> Result<&'static str, String> {
    match v {
        Value::String(_) => Ok("STRING"),
        Value::Bool(_) => Ok("BOOLEAN"),
        Value::Number(n) if n.is_i64() || n.is_u64() => Ok("INT"),
        Value::Number(_) => Ok("DOUBLE"),
        other => Err(format!(
            "case has no type and value {other}; can't pick a getter"
        )),
    }
}

/// A stand-in for the typed getters of milestone 4, per the contract in
/// `tests/eval/get.yaml`: no string coercion, int to double always, double
/// to int only when whole and within +/-(2^53-1), a duration only from a
/// valid stored or ENV_VAR duration. `None` is "no value" (missing key, no
/// match, wrong type, unset or uncoercible ENV_VAR), where the caller's
/// default applies.
fn typed_read(eval: &Evaluation, ty: &str) -> Result<Option<Value>, String> {
    let Evaluation::Match(m) = eval else {
        return Ok(None);
    };
    const MAX_SAFE: f64 = 9_007_199_254_740_991.0;
    Ok(match (ty, &m.value) {
        ("STRING" | "LOG_LEVEL", RawValue::String(s))
            if matches!(m.value_type.as_str(), "string" | "log_level") =>
        {
            Some(s.clone().into())
        }
        ("INT", RawValue::Int(i)) => Some((*i).into()),
        ("INT", RawValue::Double(f)) if f.fract() == 0.0 && f.abs() <= MAX_SAFE => {
            Some((*f as i64).into())
        }
        ("DOUBLE", RawValue::Double(f)) => Some((*f).into()),
        ("DOUBLE", RawValue::Int(i)) => Some((*i as f64).into()),
        ("BOOLEAN" | "BOOL", RawValue::Bool(b)) => Some((*b).into()),
        ("STRING_LIST", RawValue::StringList(l)) => Some(l.clone().into()),
        ("JSON", RawValue::Json(v)) if m.value_type == "json" => Some(v.clone()),
        // A malformed duration is a getter error: the default applies.
        ("DURATION", RawValue::String(s)) if m.value_type == "duration" => {
            parse_duration(s).map(|d| Value::from(d.as_millis() as u64))
        }
        (_, RawValue::Unresolved) => {
            return Err(format!("a {} value did not resolve", m.value_type));
        }
        (_, RawValue::Unparsed(_)) => {
            return Err("a malformed stored value is a getter error (milestone 4)".into());
        }
        _ => None,
    })
}

/// The `global`, `block` and `local` tiers, oldest first. An absent or
/// empty tier is skipped (go.ts `nonEmptyTier`).
fn context_tiers(contexts: &Value) -> Result<Vec<Contexts>, String> {
    let mut tiers = Vec::new();
    for name in ["global", "block", "local"] {
        let Some(tier) = contexts.get(name).and_then(Value::as_object) else {
            continue;
        };
        if tier.is_empty() {
            continue;
        }
        let mut c = Contexts::new();
        for (ctx_name, props) in tier {
            let props = props
                .as_object()
                .ok_or_else(|| format!("context {ctx_name:?} is not a map"))?;
            let props: Vec<(String, ContextValue)> = props
                .iter()
                .map(|(k, v)| Ok((k.clone(), context_value(v)?)))
                .collect::<Result<_, String>>()?;
            c = c.with(ctx_name.clone(), props);
        }
        tiers.push(c);
    }
    Ok(tiers)
}

fn context_value(v: &Value) -> Result<ContextValue, String> {
    Ok(match v {
        Value::Null => ContextValue::Null,
        Value::Bool(b) => ContextValue::Bool(*b),
        Value::Number(n) => match n.as_i64() {
            Some(i) => ContextValue::Int(i),
            None => ContextValue::Double(n.as_f64().ok_or("number out of range")?),
        },
        Value::String(s) => ContextValue::String(s.clone()),
        Value::Array(items) => ContextValue::List(
            items
                .iter()
                .map(context_value)
                .collect::<Result<_, String>>()?,
        ),
        Value::Object(_) => return Err("object-valued context properties are not supported".into()),
    })
}

/// Structural JSON equality with numbers compared by value.
pub fn json_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => x.as_f64() == y.as_f64(),
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(a, b)| json_eq(a, b))
        }
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len()
                && x.iter()
                    .all(|(k, v)| y.get(k).is_some_and(|w| json_eq(v, w)))
        }
        _ => a == b,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_matches_case_id_ts() {
        assert_eq!(
            sanitize("returns the correct `flag` value (1)"),
            "returns_the_correct_flag_value_1"
        );
        assert_eq!(sanitize("  --  "), "unnamed");
        assert_eq!(sanitize("INT get on 2^53"), "int_get_on_2_53");
    }

    #[test]
    fn pending_ids_skip_comments_and_blanks() {
        let ids = pending_ids("# header\n\nget/a  # weighted\nenabled/b\n");
        assert_eq!(
            ids.into_iter().collect::<Vec<_>>(),
            vec!["enabled/b".to_owned(), "get/a".to_owned()]
        );
    }

    #[test]
    fn json_eq_compares_numbers_by_value() {
        assert!(json_eq(
            &serde_json::json!([1, {"a": 2.0}]),
            &serde_json::json!([1.0, {"a": 2}])
        ));
        assert!(!json_eq(&serde_json::json!(1), &serde_json::json!("1")));
    }
}

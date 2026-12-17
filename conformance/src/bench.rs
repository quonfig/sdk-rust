//! Pieces of the ITD benchmark runner (`benches/itd.rs`) that can be unit
//! tested: the `bench/scenarios.yaml` model, the per-call context builder,
//! the expected-value check, the statistics and the JSON line.
//!
//! The runner follows ITD `bench/README.md`; sdk-go's `bench_itd_test.go`
//! and `bench_scenarios_test.go` are the model.

use std::collections::BTreeMap;
use std::path::PathBuf;

use quonfig::{ContextValue, Contexts};
use serde::{Deserialize, Serialize};

use crate::itd_path;

/// The SDK key a telemetry-`default` client gets (bench/README.md).
pub const BENCH_SDK_KEY: &str = "123-production-bench-SDK";

/// A scenario context: context name to property to YAML value.
pub type BenchContext = BTreeMap<String, BTreeMap<String, serde_json::Value>>;

/// `bench/scenarios.yaml`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScenarioFile {
    /// Bumped when a scenario's meaning changes; reported per line.
    pub version: u32,
    /// The datadir workspace, relative to `bench/`.
    pub workspace: String,
    /// The environment the datadir client is built with.
    pub environment: String,
    /// Every scenario, in file order.
    pub scenarios: Vec<Scenario>,
}

/// One scenario.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scenario {
    /// Reported as `scenario`.
    pub id: String,
    /// The key read on every operation.
    pub key: String,
    /// `bool` or `string`.
    pub getter: Getter,
    /// The client's global context, or none.
    pub global_context: Option<BenchContext>,
    /// The case the docs table reports.
    pub headline_case: String,
    /// The cases, in file order.
    pub cases: Vec<Case>,
}

/// The typed getter a scenario calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Getter {
    /// `get_bool` / `get_bool_or`.
    Bool,
    /// `get_string` / `get_string_or`.
    String,
}

/// One case of a scenario.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Case {
    /// Reported as `case`.
    pub id: String,
    /// The per-call context, or none.
    pub context: Option<BenchContext>,
    /// What the getter must return.
    pub expected: Expected,
}

/// A case's expected block: exactly one of the three.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Expected {
    /// The value the getter must return.
    #[serde(default)]
    pub value: Option<serde_json::Value>,
    /// The value must be one of these.
    #[serde(default)]
    pub one_of: Option<Vec<serde_json::Value>>,
    /// `false`: the key does not exist.
    #[serde(default)]
    pub found: Option<bool>,
}

/// A typed read's outcome, for [`expected_ok`].
#[derive(Debug, Clone, PartialEq)]
pub enum ReadResult {
    /// The getter returned a value.
    Value(serde_json::Value),
    /// The key exists and no rule matched (`Ok(None)`).
    NoValue,
    /// The key does not exist.
    NotFound,
    /// Any other error.
    Error(String),
}

/// Reads `bench/scenarios.yaml` and returns it with the absolute workspace
/// path.
///
/// # Errors
///
/// When ITD is missing, or the file does not parse or has no scenarios.
pub fn load_scenarios() -> Result<(ScenarioFile, PathBuf), String> {
    let dir = itd_path(&["bench"])?;
    let path = dir.join("scenarios.yaml");
    let text =
        std::fs::read_to_string(&path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let file: ScenarioFile =
        serde_norway::from_str(&text).map_err(|e| format!("parse {}: {e}", path.display()))?;
    if file.scenarios.is_empty() {
        return Err("bench/scenarios.yaml has no scenarios".into());
    }
    for sc in &file.scenarios {
        for c in &sc.cases {
            let e = &c.expected;
            let n = usize::from(e.value.is_some())
                + usize::from(e.one_of.is_some())
                + usize::from(e.found.is_some());
            if n != 1 {
                return Err(format!(
                    "{}/{}: expected needs exactly one of value, one_of, found",
                    sc.id, c.id
                ));
            }
        }
    }
    let workspace = dir.join(&file.workspace);
    Ok((file, workspace))
}

/// One YAML scalar as a context value, keeping its type (`500` stays an
/// integer, strings stay strings).
///
/// # Panics
///
/// On a value a context cannot hold (a map, or a number that is neither an
/// i64 nor an f64); scenarios.yaml has none.
pub fn context_value(v: &serde_json::Value) -> ContextValue {
    match v {
        serde_json::Value::Null => ContextValue::Null,
        serde_json::Value::Bool(b) => ContextValue::Bool(*b),
        serde_json::Value::String(s) => ContextValue::String(s.clone()),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                ContextValue::Int(i)
            } else {
                ContextValue::Double(n.as_f64().expect("a finite number"))
            }
        }
        serde_json::Value::Array(items) => {
            ContextValue::List(items.iter().map(context_value).collect())
        }
        serde_json::Value::Object(_) => panic!("a context property cannot be a map"),
    }
}

/// The values of one scenario context, read out of the YAML once, so a
/// per-call build does what a literal in application code would.
#[derive(Debug, Clone)]
pub struct ContextBuilder {
    named: Vec<(String, Vec<(String, ContextValue)>)>,
}

impl ContextBuilder {
    /// A builder for `ctx`.
    pub fn new(ctx: &BenchContext) -> Self {
        let named = ctx
            .iter()
            .map(|(name, props)| {
                let props = props
                    .iter()
                    .map(|(k, v)| (k.clone(), context_value(v)))
                    .collect();
                (name.clone(), props)
            })
            .collect();
        Self { named }
    }

    /// A fresh [`Contexts`], built the way application code writes one:
    /// `Contexts::new().with(name, [(key, value), ...])`, which builds each
    /// context's property map from the literal pairs. Every key and string
    /// value is a fresh `String`, as a literal turned into owned data is.
    pub fn build(&self) -> Contexts {
        let mut cs = Contexts::new();
        for (name, props) in &self.named {
            cs = cs.with(
                name.as_str(),
                props.iter().map(|(k, v)| (k.as_str(), v.clone())),
            );
        }
        cs
    }
}

/// Whether a typed read's result matches a case's expected block.
pub fn expected_ok(expected: &Expected, got: &ReadResult) -> bool {
    if expected.found == Some(false) {
        return *got == ReadResult::NotFound;
    }
    let ReadResult::Value(v) = got else {
        return false;
    };
    if let Some(one_of) = &expected.one_of {
        return one_of.contains(v);
    }
    expected.value.as_ref() == Some(v)
}

/// The median of `xs` (the mean of the middle two for an even count).
///
/// # Panics
///
/// When `xs` is empty.
pub fn median(xs: &[f64]) -> f64 {
    assert!(!xs.is_empty(), "median of nothing");
    let mut s = xs.to_vec();
    s.sort_by(f64::total_cmp);
    let n = s.len();
    if n % 2 == 1 {
        s[n / 2]
    } else {
        (s[n / 2 - 1] + s[n / 2]) / 2.0
    }
}

/// `x` rounded to one decimal place (half up, as sdk-go's `round1`).
pub fn round1(x: f64) -> f64 {
    (x * 10.0 + 0.5).floor() / 10.0
}

/// One output line, with exactly the fields bench/README.md ("Output")
/// lists, in its order.
#[derive(Debug, Clone, Serialize)]
pub struct BenchLine {
    /// Scenario id.
    pub scenario: String,
    /// Case id.
    pub case: String,
    /// `off` or `default`.
    pub telemetry: String,
    /// `per_call`, `reused` or `none`.
    pub context_mode: String,
    /// Median nanoseconds per operation.
    pub ns_per_op: f64,
    /// Allocations per operation.
    pub allocs_per_op: Option<f64>,
    /// Bytes allocated per operation.
    pub bytes_per_op: Option<f64>,
    /// `exact`, `estimate` or `n/a`.
    pub alloc_method: String,
    /// `sdk-rust`.
    pub sdk: String,
    /// Version, or `<version>+<short sha>`.
    pub sdk_version: String,
    /// For example `rustc 1.92.0`.
    pub runtime: String,
    /// CPU model and architecture.
    pub cpu: String,
    /// UTC date and time of the run, ISO 8601.
    pub date: String,
    /// `version` from scenarios.yaml.
    pub scenarios_version: u32,
}

impl BenchLine {
    /// The line as one line of JSON.
    ///
    /// # Panics
    ///
    /// Never in practice: every field serializes.
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("a bench line serializes")
    }
}

/// Formats seconds since the Unix epoch as `YYYY-MM-DDTHH:MM:SSZ` (UTC).
pub fn rfc3339_utc(unix_secs: u64) -> String {
    let days = unix_secs / 86_400;
    let rem = unix_secs % 86_400;
    let (h, m, s) = (rem / 3600, rem % 3600 / 60, rem % 60);
    // Civil-from-days (Howard Hinnant's algorithm), for days >= 0.
    let z = i64::try_from(days).expect("days fit in i64") + 719_468;
    let era = z / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(mo <= 2);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{m:02}:{s:02}Z")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn loads_the_itd_scenarios() {
        let (f, workspace) = load_scenarios().expect("scenarios.yaml");
        assert_eq!(f.version, 1);
        assert_eq!(f.environment, "Production");
        assert!(workspace.join("quonfig.json").exists());
        let ids: Vec<&str> = f.scenarios.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, ["flag-static", "flag-targeted", "log-level", "miss"]);
        let ll = &f.scenarios[2];
        assert_eq!(ll.getter, Getter::String);
        assert_eq!(ll.headline_case, "d");
        assert!(ll.global_context.is_some());
        assert_eq!(ll.cases.len(), 4);
        assert!(ll.cases[2].expected.one_of.is_some());
        assert_eq!(f.scenarios[3].cases[0].expected.found, Some(false));
        assert!(f.scenarios[0].cases[0].context.is_none());
    }

    #[test]
    fn context_values_keep_their_yaml_types() {
        assert_eq!(context_value(&json!(500)), ContextValue::Int(500));
        assert_eq!(context_value(&json!("GET")), ContextValue::from("GET"));
        assert_eq!(context_value(&json!(true)), ContextValue::Bool(true));
        assert_eq!(context_value(&json!(1.5)), ContextValue::Double(1.5));
    }

    #[test]
    fn the_builder_builds_a_fresh_equal_set_each_call() {
        let ctx: BenchContext = serde_json::from_value(json!({
            "request": {"status": 500, "method": "GET"}
        }))
        .unwrap();
        let b = ContextBuilder::new(&ctx);
        let want = Contexts::new().with(
            "request",
            [
                ("status", ContextValue::from(500_i64)),
                ("method", ContextValue::from("GET")),
            ],
        );
        assert_eq!(b.build(), want);
        assert_eq!(b.build(), b.build());
    }

    #[test]
    fn expected_matching() {
        let value = Expected {
            value: Some(json!(true)),
            ..Expected::default()
        };
        assert!(expected_ok(&value, &ReadResult::Value(json!(true))));
        assert!(!expected_ok(&value, &ReadResult::Value(json!(false))));
        assert!(!expected_ok(&value, &ReadResult::NoValue));
        assert!(!expected_ok(&value, &ReadResult::NotFound));
        let one_of = Expected {
            one_of: Some(vec![json!("INFO"), json!("WARN")]),
            ..Expected::default()
        };
        assert!(expected_ok(&one_of, &ReadResult::Value(json!("WARN"))));
        assert!(!expected_ok(&one_of, &ReadResult::Value(json!("DEBUG"))));
        let missing = Expected {
            found: Some(false),
            ..Expected::default()
        };
        assert!(expected_ok(&missing, &ReadResult::NotFound));
        assert!(!expected_ok(&missing, &ReadResult::Value(json!(false))));
        assert!(!expected_ok(&missing, &ReadResult::Error("x".into())));
    }

    #[test]
    fn statistics() {
        assert_eq!(median(&[3.0, 1.0, 2.0]), 2.0);
        assert_eq!(median(&[4.0, 1.0, 3.0, 2.0]), 2.5);
        assert_eq!(round1(12.34), 12.3);
        assert_eq!(round1(12.35), 12.4);
        assert_eq!(round1(0.0), 0.0);
    }

    #[test]
    fn the_line_has_the_readme_fields_in_order() {
        let line = BenchLine {
            scenario: "log-level".into(),
            case: "d".into(),
            telemetry: "default".into(),
            context_mode: "per_call".into(),
            ns_per_op: 902.0,
            allocs_per_op: Some(13.0),
            bytes_per_op: None,
            alloc_method: "exact".into(),
            sdk: "sdk-rust".into(),
            sdk_version: "0.1.0+abc1234".into(),
            runtime: "rustc 1.92.0".into(),
            cpu: "Apple M1 Max arm64".into(),
            date: "2026-12-09T15:00:00Z".into(),
            scenarios_version: 1,
        };
        assert_eq!(
            line.to_json(),
            r#"{"scenario":"log-level","case":"d","telemetry":"default","context_mode":"per_call","ns_per_op":902.0,"allocs_per_op":13.0,"bytes_per_op":null,"alloc_method":"exact","sdk":"sdk-rust","sdk_version":"0.1.0+abc1234","runtime":"rustc 1.92.0","cpu":"Apple M1 Max arm64","date":"2026-12-09T15:00:00Z","scenarios_version":1}"#
        );
    }

    #[test]
    fn utc_dates() {
        assert_eq!(rfc3339_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339_utc(1_765_292_400), "2025-12-09T15:00:00Z");
        assert_eq!(rfc3339_utc(951_782_400), "2000-02-29T00:00:00Z");
    }
}

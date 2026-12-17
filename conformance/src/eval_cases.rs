//! The ITD eval cases (`tests/eval/*.yaml`) and how the runner drives them.
//!
//! Every case reads through the public client API, the way a customer
//! does: the typed `Result` getters (`get_or_raise`, and `get` with no
//! default), the `_or` getters (`get` with a default), `is_enabled`,
//! `evaluate_details`, and bound clients for the `block` context tier. A
//! case's `env_vars` reach the shared client through its `env_lookup`,
//! never the process environment. Cases the evaluator cannot
//! answer yet are listed in `conformance/pending.txt`, which only shrinks
//! (plan section 8).

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::OnceLock;

use quonfig::test_hooks::BootstrapEnv;
use quonfig::{BoundClient, Client, ContextValue, Contexts, EvalError};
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
        out.extend(cases_in_file(&path)?);
    }
    Ok(out)
}

/// The cases of one suite file, with IDs `<file stem>/<sanitized name>`.
///
/// # Errors
///
/// When the file does not parse.
pub fn cases_in_file(path: &Path) -> Result<Vec<EvalCase>, String> {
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
pub(crate) fn case_env_lookup(name: &str) -> Option<String> {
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
pub(crate) struct CaseEnvGuard;

impl CaseEnvGuard {
    fn set(env_vars: &Value) -> Result<Self, String> {
        Self::set_with_keysets(env_vars, &Value::Null)
    }

    /// As [`Self::set`], plus the case's `keysets:` (ITD
    /// `generators/src/shared/qf1.ts`): each keyset variable set to the
    /// test keys its labels derive, joined with commas.
    pub(crate) fn set_with_keysets(env_vars: &Value, keysets: &Value) -> Result<Self, String> {
        let guard = Self::set_vars(env_vars)?;
        if keysets.is_null() {
            return Ok(guard);
        }
        let map = keysets.as_object().ok_or("keysets is not a map")?;
        let mut derived = Vec::new();
        for (name, labels) in map {
            let labels = labels
                .as_array()
                .filter(|l| !l.is_empty())
                .ok_or_else(|| format!("keysets.{name} is not a non-empty list"))?;
            let mut entries = Vec::with_capacity(labels.len());
            for label in labels {
                let label = label
                    .as_str()
                    .ok_or_else(|| format!("keysets.{name} holds a non-string label"))?;
                entries.push(qf1_test_key_entry(label));
            }
            derived.push((name.clone(), entries.join(",")));
        }
        CASE_ENV.with(|env| {
            let mut env = env.borrow_mut();
            for (name, value) in derived {
                if env.contains_key(&name) {
                    return Err(format!("keysets: {name} is also set in env_vars"));
                }
                env.insert(name, value);
            }
            Ok(())
        })?;
        Ok(guard)
    }

    fn set_vars(env_vars: &Value) -> Result<Self, String> {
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

/// The private key entry for an ITD test-key label (ITD
/// `generators/src/shared/qf1.ts` `qf1TestKeyEntry`): `qf1-priv-` and the
/// unpadded base64url of SHA-256 of the label under a fixed prefix. These
/// are public test keys; none is written into this repo.
pub fn qf1_test_key_entry(label: &str) -> String {
    use base64::Engine as _;
    use sha2::Digest as _;
    let private = sha2::Sha256::digest(format!("qf1 test vector private key: {label}").as_bytes());
    format!(
        "qf1-priv-{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(private)
    )
}

/// The ITD workspace every eval case reads.
pub(crate) fn workspace_dir() -> Result<std::path::PathBuf, String> {
    itd_path(&["data", "integration-tests"])
}

/// A datadir client on the ITD workspace in `Production`, reading ENV_VAR
/// values through [`case_env_lookup`], with an empty bootstrap environment
/// (no `HOME`, so no dev context) and the given global context.
fn datadir_client(global: Option<Contexts>) -> Result<Client, String> {
    let mut b = Client::builder()
        .datadir(workspace_dir()?)
        .environment("Production")
        .bootstrap_env(BootstrapEnv::from_map(HashMap::new()))
        .env_lookup(case_env_lookup);
    if let Some(g) = global {
        b = b.global_context(g);
    }
    b.build().map_err(|e| e.to_string())
}

/// The shared datadir client of every case with no global context
/// (sdk-go's `mustPublicClient`).
///
/// # Errors
///
/// When the ITD workspace does not load.
pub fn shared_client() -> Result<&'static Client, String> {
    static CLIENT: OnceLock<Result<Client, String>> = OnceLock::new();
    CLIENT
        .get_or_init(|| datadir_client(None))
        .as_ref()
        .map_err(Clone::clone)
}

/// Runs `f` with the case's `env_vars` visible to the shared client's
/// `env_lookup` on this thread.
///
/// # Errors
///
/// When `env_vars` is not a map, or what `f` returns.
pub fn with_case_env<R>(case: &Value, f: impl FnOnce() -> Result<R, String>) -> Result<R, String> {
    let _env = CaseEnvGuard::set(&case["env_vars"])?;
    f()
}

/// Client overrides that put the client in delivery mode (ITD
/// `generators/src/shared/init-failure.ts`).
const DELIVERY_OVERRIDES: &[&str] = &[
    "on_init_failure",
    "init_timeout_ms",
    "api_urls",
    "api_status",
    "api_body",
    "sdk_key",
];

/// Runs one case.
///
/// # Errors
///
/// A message saying how the case failed, or that the runner does not
/// support it yet.
pub fn run_case(case: &Value) -> Result<(), String> {
    let function = case["function"].as_str().unwrap_or("get");
    if function == "post" {
        return crate::telemetry_cases::run_post_case(case);
    }
    let overrides = case["client_overrides"].as_object();
    if let Some(over) = overrides {
        if let Some(k) = over.keys().find(|k| {
            !DELIVERY_OVERRIDES.contains(&k.as_str())
                && !matches!(k.as_str(), "on_no_default" | "datadir" | "environment")
        }) {
            return Err(format!("client_override {k:?} is not supported"));
        }
    }
    let delivery = case.get("envelope").is_some()
        || overrides.is_some_and(|o| o.keys().any(|k| DELIVERY_OVERRIDES.contains(&k.as_str())));
    if overrides.is_some_and(|o| o.contains_key("datadir")) {
        return run_datadir_case(case, function);
    }
    // The delivery stubs must outlive the client's reads.
    let mut stubs = Vec::new();
    let delivery_client = if delivery {
        let built = crate::delivery_cases::build(case, &mut stubs);
        if function == "init" {
            return crate::delivery_cases::check_init(case, built);
        }
        Some(built.map_err(|(e, _)| format!("build: {e}"))?.0)
    } else {
        None
    };
    if !matches!(function, "get" | "enabled" | "get_or_raise" | "get_details") {
        return Err(format!("function {function:?} is not supported yet"));
    }

    let _env = CaseEnvGuard::set_with_keysets(&case["env_vars"], &case["keysets"])?;
    let input = &case["input"];
    let key = input["key"]
        .as_str()
        .or_else(|| input["flag"].as_str())
        .ok_or("case has no input.key or input.flag")?;
    let tiers = context_tiers(&case["contexts"])?;
    let owned;
    let client = match (&delivery_client, tiers.global.clone()) {
        (Some(c), None) => c,
        (Some(_), Some(_)) => return Err("a global context on a delivery case".into()),
        (None, Some(g)) => {
            owned = datadir_client(Some(g))?;
            &owned
        }
        (None, None) => shared_client()?,
    };
    let reader = Reader::new(client, &tiers);
    let expected = &case["expected"];

    // ITD shared/details.ts: reason, error code and value of the details
    // getter (Rust has one, for every type).
    if function == "get_details" {
        let d = reader.details(key);
        let got_value = d.value().map_or(Value::Null, |v| {
            serde_json::to_value(format!("{v:?}")).unwrap_or(Value::Null)
        });
        let mut problems = Vec::new();
        if let Some(want) = expected["reason"].as_str() {
            if d.reason().as_str() != want {
                problems.push(format!("reason {}, want {want}", d.reason()));
            }
        }
        if let Some(want) = expected["error_code"].as_str() {
            let got = d.error_code().map(|c| c.as_str()).unwrap_or_default();
            if got != want {
                problems.push(format!("error_code {got:?}, want {want}"));
            }
        }
        if expected.get("value").is_some_and(Value::is_null) && !got_value.is_null() {
            problems.push(format!("value {got_value}, want null"));
        }
        return if problems.is_empty() {
            Ok(())
        } else {
            Err(problems.join("; "))
        };
    }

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
        let ty = if want[0].is_number() { "INT" } else { "STRING" };
        let mut seen: Vec<Value> = Vec::new();
        for i in 0..repeat {
            let got = reader
                .typed(ty, key)
                .map_err(|e| format!("evaluation {i}: {e}"))?
                .ok_or_else(|| format!("evaluation {i} found no value"))?;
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

    if function == "enabled" {
        let got = reader.is_enabled(key);
        let want = expected["value"] == Value::Bool(true);
        return if got == want {
            Ok(())
        } else {
            Err(format!("is_enabled = {got}, want {want}"))
        };
    }

    let ty = match case["type"].as_str().unwrap_or_default() {
        "" => infer_type(&expected["value"])?,
        t => t,
    };

    if expected["status"] == "raise" {
        let err_key = expected["error"].as_str().unwrap_or_default();
        return match reader.typed(ty, key) {
            Ok(v) => Err(format!("got {v:?}, want error {err_key}")),
            Err(e) => check_error(&e, err_key, expected),
        };
    }

    let want = if ty == "DURATION" {
        expected.get("millis").or_else(|| expected.get("value"))
    } else {
        expected.get("value")
    }
    .ok_or("case has no expected.value or expected.millis")?;

    let got = match input.get("default") {
        // The primary form: the caller's default applies.
        Some(default) => reader.typed_or(ty, key, default)?,
        // The precise form: no value is null.
        None => match reader.typed(ty, key) {
            Ok(Some(v)) => v,
            Ok(None) | Err(_) => Value::Null,
        },
    };
    if json_eq(&got, want) {
        Ok(())
    } else {
        Err(format!(
            "got {got}, want {want} (details: {:?})",
            reader.details(key)
        ))
    }
}

/// Checks a raised error against the YAML `error` key and the message
/// expectations (ITD `shared/error-mapping.ts`, `message-and-redaction.ts`).
fn check_error(e: &EvalError, err_key: &str, expected: &Value) -> Result<(), String> {
    let kind_ok = match err_key {
        "missing_default" => e.is_not_found(),
        "missing_env_var" => matches!(e, EvalError::MissingEnvVar { .. }),
        "unable_to_coerce_env_var" => matches!(e, EvalError::UnableToCoerce { .. }),
        "type_mismatch" => matches!(e, EvalError::TypeMismatch { .. }),
        "unable_to_decrypt" => matches!(e, EvalError::UnableToDecrypt { .. }),
        other => return Err(format!("no Rust mapping for expected.error {other:?}")),
    };
    if !kind_ok {
        return Err(format!("raised {e:?}, want {err_key}"));
    }
    let msg = e.to_string();
    if let Some(sub) = expected["message_contains"].as_str() {
        if !msg.contains(sub) {
            return Err(format!("message {msg:?} does not contain {sub:?}"));
        }
    }
    for sub in expected["message_excludes"]
        .as_array()
        .into_iter()
        .flatten()
    {
        let sub = sub.as_str().unwrap_or_default();
        if msg.contains(sub) {
            return Err(format!("message {msg:?} contains {sub:?}"));
        }
    }
    Ok(())
}

/// `datadir_environment.yaml` and `datadir_value_type.yaml`: a fresh
/// datadir client built from the case's overrides, with its `env_vars` as
/// the bootstrap environment.
fn run_datadir_case(case: &Value, function: &str) -> Result<(), String> {
    let over = &case["client_overrides"];
    let mut vars = HashMap::new();
    if let Some(map) = case["env_vars"].as_object() {
        for (k, v) in map {
            vars.insert(k.clone(), v.as_str().unwrap_or_default().to_owned());
        }
    }
    let mut b = Client::builder()
        .datadir(workspace_dir()?)
        .bootstrap_env(BootstrapEnv::from_map(vars));
    if let Some(env) = over["environment"].as_str() {
        b = b.environment(env);
    }
    let expected = &case["expected"];
    if function == "init" {
        let err = match b.build() {
            Ok(_) => return Err("build succeeded, want an error".into()),
            Err(e) => e.to_string(),
        };
        let want = match expected["error"].as_str() {
            Some("missing_environment") => "environment".to_owned(),
            Some("invalid_environment") => over["environment"].as_str().unwrap_or("").to_owned(),
            other => return Err(format!("unsupported init error {other:?}")),
        };
        return if err.contains(&want) {
            Ok(())
        } else {
            Err(format!("build error {err:?} does not mention {want:?}"))
        };
    }
    let client = b.build().map_err(|e| e.to_string())?;
    let key = case["input"]["key"]
        .as_str()
        .ok_or("case has no input.key")?;
    let ty = case["type"].as_str().unwrap_or("STRING");
    let no_tiers = Tiers::default();
    let reader = Reader::new(&client, &no_tiers);
    let got = reader
        .typed(ty, key)
        .map_err(|e| e.to_string())?
        .ok_or("no value")?;
    let want = &expected["value"];
    if !json_eq(&got, want) {
        return Err(format!("got {got}, want {want}"));
    }
    // raw_value_type: number. The stored value is a number, not a string.
    if expected["raw_value_type"] == "number" {
        match client.evaluate_details(key, None).value() {
            Some(quonfig::Value::Int(_) | quonfig::Value::Double(_)) => {}
            other => return Err(format!("raw value {other:?}, want a number")),
        }
    }
    Ok(())
}

/// Reads through the public API with the case's tiers fed the way a
/// customer feeds them (ITD `go.ts` `getterCallExpr`): the global tier at
/// construction, the block tier through `with_context`, the local tier as
/// the per-call context (or a second `with_context` on a bound client).
struct Reader<'a> {
    client: &'a Client,
    bound: Option<BoundClient>,
    local: Option<&'a Contexts>,
}

impl<'a> Reader<'a> {
    fn new(client: &'a Client, tiers: &'a Tiers) -> Self {
        match &tiers.block {
            Some(block) => {
                let mut bound = client.with_context(block.clone());
                if let Some(local) = &tiers.local {
                    bound = bound.with_context(local.clone());
                }
                Self {
                    client,
                    bound: Some(bound),
                    local: None,
                }
            }
            None => Self {
                client,
                bound: None,
                local: tiers.local.as_ref(),
            },
        }
    }

    fn is_enabled(&self, key: &str) -> bool {
        match &self.bound {
            Some(b) => b.is_enabled(key),
            None => self.client.is_enabled(key, self.local),
        }
    }

    fn details(&self, key: &str) -> quonfig::EvaluationDetails {
        match &self.bound {
            Some(b) => b.evaluate_details(key),
            None => self.client.evaluate_details(key, self.local),
        }
    }

    /// The `Result` getter for the YAML `type`, as JSON (a duration as its
    /// milliseconds).
    fn typed(&self, ty: &str, key: &str) -> Result<Option<Value>, EvalError> {
        macro_rules! get {
            ($m:ident) => {
                match &self.bound {
                    Some(b) => b.$m(key),
                    None => self.client.$m(key, self.local),
                }
            };
        }
        Ok(match ty {
            "STRING" | "LOG_LEVEL" => get!(get_string)?.map(Value::from),
            "INT" => get!(get_int)?.map(Value::from),
            "DOUBLE" => get!(get_float)?.map(Value::from),
            "BOOLEAN" | "BOOL" => get!(get_bool)?.map(Value::from),
            "STRING_LIST" => get!(get_string_list)?.map(Value::from),
            "JSON" => get!(get_json)?,
            "DURATION" => get!(get_duration)?.map(|d| Value::from(d.as_millis() as u64)),
            other => panic!("unsupported YAML type {other}"),
        })
    }

    /// The `_or` getter for the YAML `type` with the case's default.
    fn typed_or(&self, ty: &str, key: &str, default: &Value) -> Result<Value, String> {
        macro_rules! get_or {
            ($m:ident, $d:expr) => {
                match &self.bound {
                    Some(b) => b.$m(key, $d),
                    None => self.client.$m(key, self.local, $d),
                }
            };
        }
        let bad = || format!("default {default} does not fit type {ty}");
        Ok(match ty {
            "STRING" | "LOG_LEVEL" => {
                get_or!(get_string_or, default.as_str().ok_or_else(bad)?).into()
            }
            "INT" => get_or!(get_int_or, default.as_i64().ok_or_else(bad)?).into(),
            "DOUBLE" => get_or!(get_float_or, default.as_f64().ok_or_else(bad)?).into(),
            "BOOLEAN" | "BOOL" => get_or!(get_bool_or, default.as_bool().ok_or_else(bad)?).into(),
            "STRING_LIST" => {
                let d: Vec<String> = serde_json::from_value(default.clone()).map_err(|_| bad())?;
                get_or!(get_string_list_or, d).into()
            }
            "JSON" => get_or!(get_json_or, default.clone()),
            "DURATION" => {
                let ms = default.as_u64().ok_or_else(bad)?;
                let d = get_or!(get_duration_or, std::time::Duration::from_millis(ms));
                Value::from(d.as_millis() as u64)
            }
            other => return Err(format!("unsupported YAML type {other}")),
        })
    }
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

/// A case's context tiers. An absent or empty tier is `None` (go.ts
/// `nonEmptyTier`).
#[derive(Debug, Default)]
pub struct Tiers {
    /// The client's global context.
    pub global: Option<Contexts>,
    /// The bound (`with_context`) tier.
    pub block: Option<Contexts>,
    /// The per-call tier.
    pub local: Option<Contexts>,
}

/// Parses the case's `global`, `block` and `local` tiers.
pub(crate) fn context_tiers(contexts: &Value) -> Result<Tiers, String> {
    let tier = |name: &str| -> Result<Option<Contexts>, String> {
        let Some(tier) = contexts.get(name).and_then(Value::as_object) else {
            return Ok(None);
        };
        if tier.is_empty() {
            return Ok(None);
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
        Ok(Some(c))
    };
    Ok(Tiers {
        global: tier("global")?,
        block: tier("block")?,
        local: tier("local")?,
    })
}

pub(crate) fn context_value(v: &Value) -> Result<ContextValue, String> {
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

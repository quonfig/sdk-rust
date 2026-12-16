//! Typed getters, `is_enabled`, `evaluate_details` and `should_log*` (plan
//! sections 5.3, 5.4 and 5.9), ported from `sdk-go/typed_read.go`,
//! `sdk-go/quonfig.go` (`resolveDetail`, `FeatureIsOn`, `EvaluateDetails`)
//! and `sdk-go/logger.go`.
//!
//! Every read goes through [`Client::with_eval`], the one evaluation path:
//! it loads the snapshot without a lock, evaluates the key against the
//! context tiers (base, bound, per-call) without merging them, and
//! resolves an ENV_VAR value. Each public getter is a panic boundary: a
//! panic during evaluation is caught, logged at ERROR and returned as
//! [`EvalError::General`], so the caller gets its default (Go's
//! `recover()` in `resolveDetail`). Caught panics still run the process
//! panic hook.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::Ordering;
use std::time::Duration;

use crate::client::{Client, Shared};
use crate::config::{ConfigType, StoredValue, ValueData, ValueType as Wire};
use crate::context::Contexts;
use crate::details::{EvalError, EvaluationDetails, LogLevel, Reason, Value, ValueType};
use crate::duration::parse_iso8601_duration;
use crate::eval::{Compiled, EvalMatch, EvalReason};
use crate::resolve::{ResolveError, ResolveErrorKind, resolve_secret, resolve_value};

/// The largest integer a double holds exactly (2^53-1).
const MAX_SAFE_INT: f64 = 9_007_199_254_740_991.0;

/// The context name `should_log_path` puts the logger path under (Go
/// `QuonfigSDKLoggingContextName`).
pub(crate) const SDK_LOGGING_CONTEXT: &str = "quonfig-sdk-logging";

/// What one evaluation found.
pub(crate) enum Outcome<'a> {
    /// The client has no config yet.
    NotReady,
    /// The key is not installed.
    NotFound,
    /// The key exists and no rule matched.
    NoMatch { cfg: &'a Compiled, env_id: &'a str },
    /// A rule matched; the value, or why it did not resolve.
    Matched {
        cfg: &'a Compiled,
        m: EvalMatch<'a>,
        env_id: &'a str,
        value: Result<Cow<'a, StoredValue>, ResolveError>,
    },
}

impl ResolveError {
    fn into_eval_error(self, key: &str) -> EvalError {
        match self.kind {
            ResolveErrorKind::MissingEnvVar => EvalError::MissingEnvVar {
                key: key.to_owned(),
                var: self.var,
            },
            ResolveErrorKind::UnableToCoerce => EvalError::UnableToCoerce {
                key: key.to_owned(),
                detail: self.message,
            },
            ResolveErrorKind::UnableToDecrypt(class) => EvalError::UnableToDecrypt {
                key: key.to_owned(),
                class,
                detail: self.message,
            },
        }
    }
}

/// Runs `f` as a getter's panic boundary.
fn guarded<T>(key: &str, f: impl FnOnce() -> Result<T, EvalError>) -> Result<T, EvalError> {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(r) => r,
        Err(_) => {
            log::error!(
                target: "quonfig",
                "quonfig: recovered panic during evaluation; returning default key={key:?}"
            );
            Err(EvalError::General {
                key: key.to_owned(),
            })
        }
    }
}

impl Client {
    /// Evaluates `key` against the base context, then `bound`, then
    /// `call` (newest wins), and hands the outcome to `f`.
    pub(crate) fn with_eval<R>(
        &self,
        key: &str,
        bound: Option<&Contexts>,
        call: Option<&Contexts>,
        f: impl FnOnce(Outcome<'_>) -> R,
    ) -> R {
        #[cfg(test)]
        if tests::PANIC_IN_EVAL.with(std::cell::Cell::get) {
            panic!("injected evaluator panic");
        }
        let shared = self.shared();
        if !shared.ready.load(Ordering::Acquire) {
            return f(Outcome::NotReady);
        }
        let guard = shared.snapshot.load();
        let Some(snapshot) = guard.as_ref() else {
            return f(Outcome::NotFound);
        };
        let Some(cfg) = snapshot.configs.get(key) else {
            return f(Outcome::NotFound);
        };
        let mut tiers: [&Contexts; 3] = [&shared.base_context; 3];
        let mut n = 1;
        for t in [bound, call].into_iter().flatten() {
            tiers[n] = t;
            n += 1;
        }
        // Go records the context after the lookup, before evaluating.
        if let Some(rec) = &shared.telemetry {
            rec.record_context(&tiers[..n]);
        }
        let Some(m) = cfg.evaluate_in(&tiers[..n], &snapshot.configs) else {
            return f(Outcome::NoMatch {
                cfg,
                env_id: &snapshot.env_id,
            });
        };
        if let Some(prop) = m.missing_hash_property {
            shared.warn_hash_property_missing(key, prop);
        }
        let value = if cfg.config_type == ConfigType::Secret {
            resolve_secret(m.value, &cfg.key, &shared.secrets)
        } else {
            resolve_value(m.value, &cfg.key, &cfg.value_type, &*shared.env_lookup)
        };
        // Recorded before the resolver error is looked at, so a failed
        // decrypt is counted, as in Go (plan D12 (a)).
        if let Some(rec) = &shared.telemetry {
            rec.record_eval(cfg, &m, value.as_deref().ok());
        }
        f(Outcome::Matched {
            cfg,
            m,
            env_id: &snapshot.env_id,
            value,
        })
    }

    /// Go `readTyped`: the typed-getter contract shared by every getter.
    pub(crate) fn read_typed<T>(
        &self,
        key: &str,
        bound: Option<&Contexts>,
        call: Option<&Contexts>,
        convert: impl FnOnce(&str, &StoredValue) -> Result<T, EvalError>,
    ) -> Result<Option<T>, EvalError> {
        let r = guarded(key, || {
            self.with_eval(key, bound, call, |o| match o {
                Outcome::NotReady => Err(EvalError::NotReady),
                Outcome::NotFound => Err(EvalError::NotFound),
                Outcome::NoMatch { .. } => Ok(None),
                Outcome::Matched { value, .. } => match value {
                    Ok(v) => convert(key, &v).map(Some),
                    Err(e) => Err(e.into_eval_error(key)),
                },
            })
        });
        if let Err(e) = &r {
            warn_failure(self.shared(), key, e);
        }
        r
    }

    /// Go `resolveDetail` with details: the full record.
    pub(crate) fn details_for(
        &self,
        key: &str,
        bound: Option<&Contexts>,
        call: Option<&Contexts>,
    ) -> EvaluationDetails {
        let r = guarded(key, || {
            Ok(self.with_eval(key, bound, call, |o| match o {
                Outcome::NotReady => Err(EvalError::NotReady),
                Outcome::NotFound => Err(EvalError::NotFound),
                Outcome::NoMatch { cfg, env_id } => Ok(EvaluationDetails {
                    value: None,
                    reason: Reason::Default,
                    error_code: None,
                    error_message: None,
                    variant: "default".to_owned(),
                    flag_metadata: base_metadata(cfg, env_id),
                }),
                Outcome::Matched {
                    cfg,
                    m,
                    env_id,
                    value,
                } => {
                    let metadata = match_metadata(cfg, &m, env_id);
                    let value = value
                        .map_err(|e| e.into_eval_error(key))
                        .and_then(|v| public_value(key, &v));
                    Ok(match value {
                        Ok(value) => EvaluationDetails {
                            value,
                            reason: reason(m.reason),
                            error_code: None,
                            error_message: None,
                            variant: variant(&m),
                            flag_metadata: metadata,
                        },
                        Err(e) => EvaluationDetails {
                            flag_metadata: metadata,
                            ..EvaluationDetails::error(&e)
                        },
                    })
                }
            }))
        });
        match r.and_then(|inner| inner) {
            Ok(d) => d,
            Err(e) => {
                if e == EvalError::NotReady {
                    warn_failure(self.shared(), key, &e);
                }
                EvaluationDetails::error(&e)
            }
        }
    }

    /// Go `FeatureIsOn`.
    pub(crate) fn enabled_for(
        &self,
        key: &str,
        bound: Option<&Contexts>,
        call: Option<&Contexts>,
    ) -> bool {
        match self.read_typed(key, bound, call, bool_of) {
            Ok(Some(b)) => b,
            Ok(None) | Err(EvalError::NotFound) => {
                self.shared().warn_read_failure(
                    key,
                    "missing key or no matching rule; is_enabled returns false",
                );
                false
            }
            // Already logged by the getter.
            Err(_) => false,
        }
    }

    /// Go `ShouldLog`: true when no level is configured or it does not
    /// read. Never allocates on a successful read.
    pub(crate) fn should_log_for(
        &self,
        config_key: &str,
        level: LogLevel,
        bound: Option<&Contexts>,
        call: Option<&Contexts>,
    ) -> bool {
        match self.read_typed(config_key, bound, call, |k, v| {
            str_of(k, v).map(LogLevel::parse)
        }) {
            // An unknown level name logs everything (Go order -1).
            Ok(Some(configured)) => configured.is_none_or(|c| level >= c),
            Ok(None) | Err(_) => true,
        }
    }

    /// Go `ShouldLogPath`. Panics without a logger key, before any
    /// evaluation (plan D10 (b)).
    pub(crate) fn should_log_path_for(
        &self,
        logger_path: &str,
        level: LogLevel,
        bound: Option<&Contexts>,
        call: Option<&Contexts>,
    ) -> bool {
        let Some(logger_key) = self.shared().logger_key.as_deref() else {
            panic!(
                "quonfig: should_log_path needs a logger key: set ClientBuilder::logger_key(..) \
                 (logger_path={logger_path:?}), or call should_log(config_key, ..) directly"
            );
        };
        let ctx = call
            .cloned()
            .unwrap_or_default()
            .with(SDK_LOGGING_CONTEXT, [("key", logger_path)]);
        self.should_log_for(logger_key, level, bound, Some(&ctx))
    }
}

/// Logs a failed read once per key, except a plain missing key (Go
/// `readTyped`). A read before the client has config says so.
fn warn_failure(shared: &Shared, key: &str, e: &EvalError) {
    match e {
        EvalError::NotFound => {}
        EvalError::NotReady => {
            shared.warn_read_failure(key, "serving default: client not ready");
        }
        other => shared.warn_read_failure(key, &other.to_string()),
    }
}

fn reason(r: EvalReason) -> Reason {
    match r {
        EvalReason::Static => Reason::Static,
        EvalReason::TargetingMatch => Reason::TargetingMatch,
        EvalReason::Split => Reason::Split,
    }
}

/// Go `variantFor`.
fn variant(m: &EvalMatch<'_>) -> String {
    match (m.reason, m.weighted_index) {
        (EvalReason::Static, _) => "static".to_owned(),
        (EvalReason::Split, Some(i)) => format!("split:{i}"),
        _ => format!("targeting:{}", m.rule_index),
    }
}

/// Go `flagMetadataForConfig`.
fn base_metadata(cfg: &Compiled, env_id: &str) -> BTreeMap<String, serde_json::Value> {
    let mut md = BTreeMap::new();
    if !cfg.id.is_empty() {
        md.insert("configId".to_owned(), cfg.id.to_string().into());
    }
    let ty = cfg.config_type.as_str();
    if !ty.is_empty() {
        md.insert("configType".to_owned(), ty.to_ascii_uppercase().into());
    }
    if !env_id.is_empty() {
        md.insert("environment".to_owned(), env_id.into());
    }
    md
}

/// Go `flagMetadataFor`.
fn match_metadata(
    cfg: &Compiled,
    m: &EvalMatch<'_>,
    env_id: &str,
) -> BTreeMap<String, serde_json::Value> {
    let mut md = base_metadata(cfg, env_id);
    if matches!(m.reason, EvalReason::TargetingMatch | EvalReason::Split) {
        md.insert("ruleIndex".to_owned(), (m.rule_index as u64).into());
    }
    if let (EvalReason::Split, Some(i)) = (m.reason, m.weighted_index) {
        md.insert("weightedValueIndex".to_owned(), (i as u64).into());
    }
    if m.missing_hash_property.is_some() {
        md.insert("hashPropertyMissing".to_owned(), true.into());
    }
    md
}

/// The resolved value as [`Value`]. A stored number or duration that does
/// not parse cannot be a `Value`, so it is a [`EvalError::UnableToCoerce`]
/// (PARSE_ERROR), the error the typed getters report for it.
///
/// A `json` value of JSON null is `Value::Json(Null)`, as in `json_of`. A
/// matched value the evaluator left unresolved (a non-ENV_VAR `provided`
/// value, an empty weighted distribution, a schema) has no `Value` form:
/// it is `Ok(None)`, so details keep the evaluation reason with no error
/// code, as Go's resolveDetail does.
fn public_value(key: &str, v: &StoredValue) -> Result<Option<Value>, EvalError> {
    let Some(data) = &v.data else {
        return Ok(match v.value_type {
            Wire::Json => Some(Value::Json(serde_json::Value::Null)),
            _ => None,
        });
    };
    if matches!(
        data,
        ValueData::Provided(_) | ValueData::WeightedValues(_) | ValueData::Schema(_)
    ) {
        return Ok(None);
    }
    Ok(Some(match (&v.value_type, data) {
        (Wire::Int, _) => Value::Int(int_of(key, v)?),
        (Wire::Double, _) => Value::Double(float_of(key, v)?),
        (Wire::Duration, _) => Value::Duration(duration_of(key, v)?),
        (Wire::LogLevel, ValueData::String(s)) => Value::LogLevel(s.clone()),
        (_, ValueData::Bool(b)) => Value::Bool(*b),
        (_, ValueData::String(s)) => Value::String(s.clone()),
        (_, ValueData::StringList(l)) => Value::StringList(l.clone()),
        (_, ValueData::Json(j) | ValueData::Other(j)) => Value::Json(j.clone()),
        (_, ValueData::Int(i)) => Value::Int(*i),
        (_, ValueData::Double(f)) => Value::Double(*f),
        _ => {
            return Err(EvalError::TypeMismatch {
                key: key.to_owned(),
                expected: ValueType::Json,
                found: ValueType::from(&v.value_type),
            });
        }
    }))
}

fn type_mismatch(key: &str, v: &StoredValue, want: ValueType) -> EvalError {
    EvalError::TypeMismatch {
        key: key.to_owned(),
        expected: want,
        found: ValueType::from(&v.value_type),
    }
}

/// A stored number that did not parse (Go `malformed`). Never echoes it.
fn malformed(key: &str, want: &str) -> EvalError {
    EvalError::UnableToCoerce {
        key: key.to_owned(),
        detail: format!("config {key:?} has a malformed {want} value"),
    }
}

/// Go `stringOf`, borrowed: `string` and `log_level` values.
pub(crate) fn str_of<'v>(key: &str, v: &'v StoredValue) -> Result<&'v str, EvalError> {
    match (&v.value_type, &v.data) {
        (Wire::String | Wire::LogLevel, Some(ValueData::String(s))) => Ok(s),
        _ => Err(type_mismatch(key, v, ValueType::String)),
    }
}

pub(crate) fn string_of(key: &str, v: &StoredValue) -> Result<String, EvalError> {
    str_of(key, v).map(str::to_owned)
}

pub(crate) fn bool_of(key: &str, v: &StoredValue) -> Result<bool, EvalError> {
    match (&v.value_type, &v.data) {
        (Wire::Bool, Some(ValueData::Bool(b))) => Ok(*b),
        _ => Err(type_mismatch(key, v, ValueType::Bool)),
    }
}

/// Go `intOf`: an int, or a whole double within +/-(2^53-1). Never
/// truncates.
pub(crate) fn int_of(key: &str, v: &StoredValue) -> Result<i64, EvalError> {
    match &v.value_type {
        Wire::Int => match &v.data {
            Some(ValueData::Int(i)) => Ok(*i),
            _ => Err(malformed(key, "int")),
        },
        Wire::Double => {
            let f = float_of(key, v)?;
            if f.fract() != 0.0 || f.abs() > MAX_SAFE_INT || !f.is_finite() {
                return Err(type_mismatch(key, v, ValueType::Int));
            }
            Ok(f as i64)
        }
        _ => Err(type_mismatch(key, v, ValueType::Int)),
    }
}

/// Go `floatOf`: a double, or an int as a double.
pub(crate) fn float_of(key: &str, v: &StoredValue) -> Result<f64, EvalError> {
    match &v.value_type {
        Wire::Double => match &v.data {
            Some(ValueData::Double(f)) => Ok(*f),
            _ => Err(malformed(key, "double")),
        },
        Wire::Int => int_of(key, v).map(|i| i as f64),
        _ => Err(type_mismatch(key, v, ValueType::Double)),
    }
}

pub(crate) fn string_list_of(key: &str, v: &StoredValue) -> Result<Vec<String>, EvalError> {
    match (&v.value_type, &v.data) {
        (Wire::StringList, Some(ValueData::StringList(l))) => Ok(l.clone()),
        _ => Err(type_mismatch(key, v, ValueType::StringList)),
    }
}

/// Go `jsonOf`: a `json` value; a null one reads as JSON null.
pub(crate) fn json_of(key: &str, v: &StoredValue) -> Result<serde_json::Value, EvalError> {
    match (&v.value_type, &v.data) {
        (Wire::Json, Some(ValueData::Json(j))) => Ok(j.clone()),
        (Wire::Json, None) => Ok(serde_json::Value::Null),
        _ => Err(type_mismatch(key, v, ValueType::Json)),
    }
}

/// Go `durationOf`.
pub(crate) fn duration_of(key: &str, v: &StoredValue) -> Result<Duration, EvalError> {
    let (Wire::Duration, Some(ValueData::String(s))) = (&v.value_type, &v.data) else {
        return Err(type_mismatch(key, v, ValueType::Duration));
    };
    parse_iso8601_duration(s).map_err(|e| EvalError::UnableToCoerce {
        key: key.to_owned(),
        detail: format!("config {key:?}: {e}"),
    })
}

/// The getters, generated once for [`Client`] (with a context argument)
/// and once for [`crate::BoundClient`] (without).
macro_rules! client_getters {
    ($($name:ident, $or:ident, $t:ty, $dt:ty, $conv:path, $doc:literal;)*) => {
        impl Client {
            $(
                #[doc = concat!("Reads ", $doc, ".")]
                ///
                /// `Ok(None)` when the key exists and no rule matched.
                ///
                /// # Errors
                ///
                /// [`EvalError::NotFound`] for a missing key (not logged);
                /// a wrong type, a malformed value or an unset ENV_VAR
                /// variable log one WARN per key per client.
                pub fn $name(&self, key: &str, ctx: Option<&Contexts>) -> Result<Option<$t>, EvalError> {
                    self.read_typed(key, None, ctx, $conv)
                }

                #[doc = concat!("Reads ", $doc, ", or returns `default` when there is no value.")]
                ///
                /// Never fails: every error of the `Result` form returns
                /// `default`, and logs as that form does.
                pub fn $or(&self, key: &str, ctx: Option<&Contexts>, default: $dt) -> $t {
                    match self.read_typed(key, None, ctx, $conv) {
                        Ok(Some(v)) => v,
                        _ => default.into(),
                    }
                }
            )*
        }

        impl crate::BoundClient {
            $(
                #[doc = concat!("Reads ", $doc, " with the bound context. See [`Client::", stringify!($name), "`].")]
                ///
                /// # Errors
                ///
                #[doc = concat!("As [`Client::", stringify!($name), "`].")]
                pub fn $name(&self, key: &str) -> Result<Option<$t>, EvalError> {
                    self.client.read_typed(key, Some(&self.ctx), None, $conv)
                }

                #[doc = concat!("Reads ", $doc, " with the bound context, or returns `default`. See [`Client::", stringify!($or), "`].")]
                pub fn $or(&self, key: &str, default: $dt) -> $t {
                    match self.client.read_typed(key, Some(&self.ctx), None, $conv) {
                        Ok(Some(v)) => v,
                        _ => default.into(),
                    }
                }
            )*
        }
    };
}

client_getters! {
    get_string, get_string_or, String, &str, string_of, "a `string` (or `log_level`) config";
    get_int, get_int_or, i64, i64, int_of, "an `int` config, or a `double` config holding a whole number within +/-(2^53-1) (never truncated)";
    get_float, get_float_or, f64, f64, float_of, "a `double` config, or an `int` config as a float";
    get_bool, get_bool_or, bool, bool, bool_of, "a `bool` config";
    get_string_list, get_string_list_or, Vec<String>, Vec<String>, string_list_of, "a `string_list` config";
    get_duration, get_duration_or, Duration, Duration, duration_of, "a `duration` config (an ISO 8601 duration such as `PT90S`)";
    get_json, get_json_or, serde_json::Value, serde_json::Value, json_of, "a `json` config";
}

impl Client {
    /// Whether a feature flag is on: true only for a `bool` config that
    /// evaluates to `true`. Never fails; a missing key or no matching rule
    /// logs one WARN per key.
    pub fn is_enabled(&self, key: &str, ctx: Option<&Contexts>) -> bool {
        self.enabled_for(key, None, ctx)
    }

    /// Evaluates `key` and returns the full record: value, reason, error
    /// code, variant and metadata. For OpenFeature providers and callers
    /// that need to know why a value was chosen.
    pub fn evaluate_details(&self, key: &str, ctx: Option<&Contexts>) -> EvaluationDetails {
        self.details_for(key, None, ctx)
    }

    /// Whether to log at `level` under the log-level config `config_key`
    /// (the full key, such as `log-level.my-app`). True when the key is
    /// missing or does not read, so logging fails open.
    pub fn should_log(&self, config_key: &str, level: LogLevel, ctx: Option<&Contexts>) -> bool {
        self.should_log_for(config_key, level, None, ctx)
    }

    /// Whether to log at `level` for the logger `logger_path`: reads the
    /// [`logger_key`](crate::ClientBuilder::logger_key) config with
    /// `quonfig-sdk-logging.key = logger_path` merged over `ctx`, so rules
    /// can target individual loggers. The path is passed through verbatim.
    ///
    /// # Panics
    ///
    /// When the client was built without a logger key: a programmer error
    /// that shows on the first call.
    pub fn should_log_path(
        &self,
        logger_path: &str,
        level: LogLevel,
        ctx: Option<&Contexts>,
    ) -> bool {
        self.should_log_path_for(logger_path, level, None, ctx)
    }
}

impl crate::BoundClient {
    /// [`Client::is_enabled`] with the bound context.
    pub fn is_enabled(&self, key: &str) -> bool {
        self.client.enabled_for(key, Some(&self.ctx), None)
    }

    /// [`Client::evaluate_details`] with the bound context.
    pub fn evaluate_details(&self, key: &str) -> EvaluationDetails {
        self.client.details_for(key, Some(&self.ctx), None)
    }

    /// [`Client::should_log`] with the bound context.
    pub fn should_log(&self, config_key: &str, level: LogLevel) -> bool {
        self.client
            .should_log_for(config_key, level, Some(&self.ctx), None)
    }

    /// [`Client::should_log_path`] with the bound context.
    ///
    /// # Panics
    ///
    /// When the client was built without a logger key.
    pub fn should_log_path(&self, logger_path: &str, level: LogLevel) -> bool {
        self.client
            .should_log_path_for(logger_path, level, Some(&self.ctx), None)
    }
}

#[cfg(test)]
mod tests;

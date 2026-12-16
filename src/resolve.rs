//! Resolution of ENV_VAR-provided values, ported from
//! `sdk-go/runtime_resolver.go` (plan section 6.7, "ENV_VAR coercion").
//!
//! A `provided` value with source `ENV_VAR` reads its variable through the
//! client's `env_lookup` (never the bootstrap seam) and coerces the text to
//! the config's value type. Errors name the variable, the type and the
//! config, never the variable's value: environment variables carry secrets,
//! and these errors reach getter callers and logs.

use std::borrow::Cow;
use std::fmt;
use std::sync::Arc;

use crate::config::{StoredValue, ValueData, ValueType};
use crate::duration::parse_iso8601_duration;
use crate::goparse::{self, ParseFloatError};
use crate::qf1::{Qf1ErrorClass, Reader};

/// How the client reads ENV_VAR values and qf1 keysets (plan section 5.1,
/// `env_lookup`).
pub(crate) type EnvLookup = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// The default lookup: the process environment (Go `os.LookupEnv`). A
/// value that is not valid Unicode reads as unset.
pub(crate) fn process_env_lookup() -> EnvLookup {
    Arc::new(|name| std::env::var(name).ok())
}

/// Which resolution failure (the Go sentinel it wraps).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ResolveErrorKind {
    /// Go `ErrMissingEnvVar`.
    MissingEnvVar,
    /// Go `ErrUnableToCoerce`.
    UnableToCoerce,
    /// Go `ErrUnableToDecrypt`: a qf1 secret did not decrypt.
    UnableToDecrypt(Qf1ErrorClass),
}

impl ResolveErrorKind {
    /// The Go sentinel's text.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::MissingEnvVar => "missing_env_var",
            Self::UnableToCoerce => "unable_to_coerce_env_var",
            Self::UnableToDecrypt(_) => "unable_to_decrypt",
        }
    }
}

/// A failed resolution. The message never holds the variable's value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ResolveError {
    pub(crate) kind: ResolveErrorKind,
    /// The environment variable the value names.
    pub(crate) var: String,
    pub(crate) message: String,
}

impl fmt::Display for ResolveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.kind.as_str(), self.message)
    }
}

/// Go `runtimeResolver.ResolveValue` for everything but secrets (milestone
/// 5): a `provided` ENV_VAR value is read and coerced to
/// `config_value_type`; any other value is returned as it is.
pub(crate) fn resolve_value<'a>(
    value: &'a StoredValue,
    config_key: &str,
    config_value_type: &ValueType,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Cow<'a, StoredValue>, ResolveError> {
    let Some(ValueData::Provided(provided)) = &value.data else {
        return Ok(Cow::Borrowed(value));
    };
    if value.value_type != ValueType::Provided || provided.source != "ENV_VAR" {
        return Ok(Cow::Borrowed(value));
    }
    let Some(text) = env(&provided.lookup) else {
        return Err(ResolveError {
            kind: ResolveErrorKind::MissingEnvVar,
            var: provided.lookup.clone(),
            message: format!(
                "environment variable {:?} not set for config {config_key:?}",
                provided.lookup
            ),
        });
    };
    let (value_type, data) =
        coerce_value(&text, config_value_type).map_err(|reason| ResolveError {
            kind: ResolveErrorKind::UnableToCoerce,
            var: provided.lookup.clone(),
            message: format!(
                "environment variable {:?} cannot be converted to {} for config {config_key:?}: {reason}",
                provided.lookup,
                config_value_type.as_str()
            ),
        })?;
    Ok(Cow::Owned(StoredValue {
        value_type,
        data: Some(data),
        confidential: false,
    }))
}

/// Go `runtimeResolver.resolveSecret`: a value of a `secret` config is
/// decrypted lazily on every read, with no plaintext cache (qf1 spec 8).
/// The result is a confidential string. A failure fails only this read
/// (spec 9.3); its text names the config, the qf1 class, keyset and
/// fingerprints, never key material, the payload or the plaintext (9.2).
/// A value that is not a string is refused even when it holds a qf1
/// string (spec 10.2: every secret value is type string); that failure
/// reports class [`Qf1ErrorClass::Malformed`].
pub(crate) fn resolve_secret(
    value: &StoredValue,
    config_key: &str,
    secrets: &Reader,
) -> Result<Cow<'static, StoredValue>, ResolveError> {
    let decrypt_error = |class, detail: String| ResolveError {
        kind: ResolveErrorKind::UnableToDecrypt(class),
        var: String::new(),
        message: format!("config {config_key:?}: {detail}"),
    };
    let (ValueType::String, Some(ValueData::String(stored))) = (&value.value_type, &value.data)
    else {
        return Err(decrypt_error(
            Qf1ErrorClass::Malformed,
            "secret value is not a qf1 string".to_owned(),
        ));
    };
    let plain = secrets
        .decrypt(stored)
        .map_err(|e| decrypt_error(e.class, e.to_string()))?;
    Ok(Cow::Owned(StoredValue {
        value_type: ValueType::String,
        data: Some(ValueData::String(plain)),
        confidential: true,
    }))
}

/// Go `coerceValue` plus `valueTypeToType`: `text` as a value of
/// `value_type`. The error is a reason only and never contains `text`.
pub(crate) fn coerce_value(
    text: &str,
    value_type: &ValueType,
) -> Result<(ValueType, ValueData), &'static str> {
    Ok(match value_type {
        ValueType::Int => (ValueType::Int, ValueData::Int(parse_int(text)?)),
        ValueType::Double => {
            let f = goparse::parse_float(text).map_err(|e| match e {
                ParseFloatError::Syntax => "parsing double: invalid syntax",
                ParseFloatError::Range => "parsing double: value out of range",
            })?;
            (ValueType::Double, ValueData::Double(f))
        }
        ValueType::Bool => (ValueType::Bool, ValueData::Bool(parse_bool(text)?)),
        ValueType::StringList => {
            // Comma-separated, each item trimmed; an empty variable is an
            // empty list.
            let items = if text.is_empty() {
                Vec::new()
            } else {
                text.split(',')
                    .map(|p| go_trim_space(p).to_owned())
                    .collect()
            };
            (ValueType::StringList, ValueData::StringList(items))
        }
        ValueType::Json => {
            // A serde_json error can quote a character of the input.
            let v = serde_json::from_str(text).map_err(|_| "parsing json: not valid JSON")?;
            (ValueType::Json, ValueData::Json(v))
        }
        ValueType::Duration => {
            // Validated here so a malformed variable fails at resolution
            // like any other uncoercible value; the ISO string is kept.
            parse_iso8601_duration(text)
                .map_err(|_| "parsing duration: not a valid ISO 8601 duration")?;
            (ValueType::Duration, ValueData::String(text.to_owned()))
        }
        _ => (ValueType::String, ValueData::String(text.to_owned())),
    })
}

/// Go `strconv.ParseInt(s, 10, 64)`: an optional sign and ASCII digits.
/// Rust's `i64::from_str` accepts exactly that and, like Go, reports
/// overflow on the first digit that overflows.
fn parse_int(s: &str) -> Result<i64, &'static str> {
    use std::num::IntErrorKind;
    s.parse::<i64>().map_err(|e| match e.kind() {
        IntErrorKind::PosOverflow | IntErrorKind::NegOverflow => "parsing int: value out of range",
        _ => "parsing int: invalid syntax",
    })
}

/// Go `strconv.ParseBool`.
fn parse_bool(s: &str) -> Result<bool, &'static str> {
    match s {
        "1" | "t" | "T" | "TRUE" | "true" | "True" => Ok(true),
        "0" | "f" | "F" | "FALSE" | "false" | "False" => Ok(false),
        _ => Err("parsing bool: invalid syntax"),
    }
}

/// Go `strings.TrimSpace`: trims Unicode white space, as Rust's `trim`
/// does (both use the Unicode `White_Space` property).
fn go_trim_space(s: &str) -> &str {
    s.trim()
}

#[cfg(test)]
mod tests;

//! Public value, error and evaluation-details types (plan sections 5.3,
//! 5.4 and 5.9), ported from `sdk-go/typed_read.go`, `sdk-go/eval_result.go`
//! and `sdk-go/logger.go`.

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;
use std::time::Duration;

use crate::config;
use crate::qf1::Qf1ErrorClass;

/// The type of a config value, as named in config files.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ValueType {
    /// `bool`
    Bool,
    /// `int`
    Int,
    /// `double`
    Double,
    /// `string`
    String,
    /// `string_list`
    StringList,
    /// `json`
    Json,
    /// `log_level`
    LogLevel,
    /// `duration` (an ISO 8601 duration string)
    Duration,
    /// `weighted_values`, a value that did not resolve to a variant.
    WeightedValues,
    /// `provided`, a value from a source this SDK does not read.
    Provided,
    /// `schema`
    Schema,
    /// Any other type name.
    Other(String),
}

impl ValueType {
    /// The name used in config files (`int`, `string_list`, ...).
    pub fn as_str(&self) -> &str {
        match self {
            Self::Bool => "bool",
            Self::Int => "int",
            Self::Double => "double",
            Self::String => "string",
            Self::StringList => "string_list",
            Self::Json => "json",
            Self::LogLevel => "log_level",
            Self::Duration => "duration",
            Self::WeightedValues => "weighted_values",
            Self::Provided => "provided",
            Self::Schema => "schema",
            Self::Other(s) => s,
        }
    }
}

impl fmt::Display for ValueType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl From<&config::ValueType> for ValueType {
    fn from(t: &config::ValueType) -> Self {
        use config::ValueType as C;
        match t {
            C::Bool => Self::Bool,
            C::Int => Self::Int,
            C::Double => Self::Double,
            C::String => Self::String,
            C::Json => Self::Json,
            C::StringList => Self::StringList,
            C::LogLevel => Self::LogLevel,
            C::WeightedValues => Self::WeightedValues,
            C::Schema => Self::Schema,
            C::Provided => Self::Provided,
            C::Duration => Self::Duration,
            C::Other(s) => Self::Other(s.to_string()),
        }
    }
}

/// Why a typed getter returned no value (Go's `(T, ok, err)` error).
///
/// The messages never contain a config value or an environment variable's
/// value. [`EvalError::NotFound`] and [`EvalError::NotReady`] both count as
/// "not found" ([`EvalError::is_not_found`]), as in Go.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum EvalError {
    /// The key is not in the installed config set (ITD `missing_default`).
    #[error("config not found")]
    NotFound,
    /// The client has not installed any config yet.
    #[error("config not found: client not ready")]
    NotReady,
    /// The config's value has another type than the getter reads.
    #[error("type_mismatch: config {key:?} has type {found}, expected {expected}")]
    #[non_exhaustive]
    TypeMismatch {
        /// The config key.
        key: String,
        /// The type the getter reads.
        expected: ValueType,
        /// The value's type.
        found: ValueType,
    },
    /// The value has the requested type but does not parse: a malformed
    /// stored int, double or duration, or an ENV_VAR value that cannot be
    /// converted to the config's type.
    #[error("unable_to_coerce_env_var: {detail}")]
    #[non_exhaustive]
    UnableToCoerce {
        /// The config key.
        key: String,
        /// What did not parse. Names the config and, for an ENV_VAR value,
        /// the variable, never the value.
        detail: String,
    },
    /// The value comes from an environment variable that is not set.
    #[error("missing_env_var: environment variable {var:?} not set for config {key:?}")]
    #[non_exhaustive]
    MissingEnvVar {
        /// The config key.
        key: String,
        /// The environment variable.
        var: String,
    },
    /// A qf1 secret could not be decrypted: no keyset, a key not held, a
    /// tampered value, and so on (`class` says which). Only this read
    /// fails. The message names the config, the class, the keyset and
    /// fingerprints, never key material, the stored value or the
    /// plaintext.
    #[error("unable_to_decrypt: {detail}")]
    #[non_exhaustive]
    UnableToDecrypt {
        /// The config key.
        key: String,
        /// Why, as the qf1 spec classifies it.
        class: Qf1ErrorClass,
        /// What failed: `config "<key>": qf1 <class>: <reason>`.
        detail: String,
    },
    /// Evaluation failed unexpectedly (a recovered panic).
    #[error("quonfig: evaluation of {key:?} failed")]
    #[non_exhaustive]
    General {
        /// The config key.
        key: String,
    },
}

impl EvalError {
    /// Whether this is a missing key, including a client that has no
    /// config yet (Go `errors.Is(err, ErrNotFound)`).
    pub fn is_not_found(&self) -> bool {
        matches!(self, Self::NotFound | Self::NotReady)
    }

    /// The OpenFeature error code for this error.
    pub fn error_code(&self) -> ErrorCode {
        match self {
            Self::NotFound => ErrorCode::FlagNotFound,
            Self::NotReady => ErrorCode::ProviderNotReady,
            Self::TypeMismatch { .. } => ErrorCode::TypeMismatch,
            Self::UnableToCoerce { .. } => ErrorCode::ParseError,
            Self::MissingEnvVar { .. } | Self::UnableToDecrypt { .. } | Self::General { .. } => {
                ErrorCode::General
            }
        }
    }
}

/// A resolved config value, as [`EvaluationDetails::value`] reports it.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum Value {
    /// A `bool` value.
    Bool(bool),
    /// An `int` value.
    Int(i64),
    /// A `double` value.
    Double(f64),
    /// A `string` value.
    String(String),
    /// A `string_list` value.
    StringList(Vec<String>),
    /// A `json` value, or a value of a type this SDK does not know.
    Json(serde_json::Value),
    /// A `log_level` value (`TRACE`, `DEBUG`, ...).
    LogLevel(String),
    /// A `duration` value.
    Duration(Duration),
}

/// Why a value was returned (OpenFeature reasons).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Reason {
    /// The config has no targeting rules.
    Static,
    /// A rule's criteria matched the context.
    TargetingMatch,
    /// A weighted value picked a variant.
    Split,
    /// No rule matched: the caller's default applies.
    Default,
    /// Evaluation failed; see [`EvaluationDetails::error_code`].
    Error,
    /// The reason is not known.
    Unknown,
}

impl Reason {
    /// The OpenFeature reason string (`STATIC`, `TARGETING_MATCH`, ...).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Static => "STATIC",
            Self::TargetingMatch => "TARGETING_MATCH",
            Self::Split => "SPLIT",
            Self::Default => "DEFAULT",
            Self::Error => "ERROR",
            Self::Unknown => "UNKNOWN",
        }
    }
}

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Why an evaluation failed (OpenFeature error codes).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ErrorCode {
    /// The key is not in the installed config set.
    FlagNotFound,
    /// The value has another type than requested.
    TypeMismatch,
    /// The value does not parse.
    ParseError,
    /// The client has not installed any config yet.
    ProviderNotReady,
    /// Anything else: a missing environment variable, an unexpected
    /// failure.
    General,
}

impl ErrorCode {
    /// The OpenFeature error code string (`FLAG_NOT_FOUND`, ...).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::FlagNotFound => "FLAG_NOT_FOUND",
            Self::TypeMismatch => "TYPE_MISMATCH",
            Self::ParseError => "PARSE_ERROR",
            Self::ProviderNotReady => "PROVIDER_NOT_READY",
            Self::General => "GENERAL",
        }
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The full record of one evaluation, shaped for OpenFeature providers
/// (Go `EvaluationDetails`). See [`crate::Client::evaluate_details`].
#[derive(Clone, Debug, PartialEq)]
pub struct EvaluationDetails {
    pub(crate) value: Option<Value>,
    pub(crate) reason: Reason,
    pub(crate) error_code: Option<ErrorCode>,
    pub(crate) error_message: Option<String>,
    pub(crate) variant: String,
    pub(crate) flag_metadata: BTreeMap<String, serde_json::Value>,
}

impl EvaluationDetails {
    /// The resolved value; `None` on an error or when no rule matched.
    pub fn value(&self) -> Option<&Value> {
        self.value.as_ref()
    }

    /// The value, taking it out of the record.
    pub fn into_value(self) -> Option<Value> {
        self.value
    }

    /// Why this value was returned.
    pub fn reason(&self) -> Reason {
        self.reason
    }

    /// The error category; `None` on success.
    pub fn error_code(&self) -> Option<ErrorCode> {
        self.error_code
    }

    /// A description of the error; `None` on success. Never contains a
    /// config value.
    pub fn error_message(&self) -> Option<&str> {
        self.error_message.as_deref()
    }

    /// `static`, `targeting:<rule>`, `split:<variant>` or `default`. Never
    /// empty.
    pub fn variant(&self) -> &str {
        &self.variant
    }

    /// Provider metadata with camelCase keys: `configId`, `configType`,
    /// `environment`, `ruleIndex`, `weightedValueIndex` and
    /// `hashPropertyMissing`, each left out when it does not apply.
    pub fn flag_metadata(&self) -> &BTreeMap<String, serde_json::Value> {
        &self.flag_metadata
    }

    /// A failed evaluation with no metadata.
    pub(crate) fn error(err: &EvalError) -> Self {
        Self {
            value: None,
            reason: Reason::Error,
            error_code: Some(err.error_code()),
            error_message: Some(err.to_string()),
            variant: "default".to_owned(),
            flag_metadata: BTreeMap::new(),
        }
    }
}

/// A log level, lowest to highest (Go `LogLevel`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum LogLevel {
    /// `TRACE`
    Trace,
    /// `DEBUG`
    Debug,
    /// `INFO`
    Info,
    /// `WARN`
    Warn,
    /// `ERROR`
    Error,
    /// `FATAL`
    Fatal,
}

impl LogLevel {
    /// The upper-case name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Trace => "TRACE",
            Self::Debug => "DEBUG",
            Self::Info => "INFO",
            Self::Warn => "WARN",
            Self::Error => "ERROR",
            Self::Fatal => "FATAL",
        }
    }

    /// Case-insensitive parse with no allocation.
    pub(crate) fn parse(s: &str) -> Option<Self> {
        [
            Self::Trace,
            Self::Debug,
            Self::Info,
            Self::Warn,
            Self::Error,
            Self::Fatal,
        ]
        .into_iter()
        .find(|l| l.as_str().eq_ignore_ascii_case(s))
    }
}

impl fmt::Display for LogLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The text is not a log level name.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("not a log level (TRACE, DEBUG, INFO, WARN, ERROR or FATAL)")]
#[non_exhaustive]
pub struct ParseLogLevelError {}

impl FromStr for LogLevel {
    type Err = ParseLogLevelError;

    /// Case-insensitive: `debug`, `Debug` and `DEBUG` are all
    /// [`LogLevel::Debug`].
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or(ParseLogLevelError {})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_errors_are_send_sync_static_errors() {
        fn assert_error<E: std::error::Error + Send + Sync + 'static>() {}
        assert_error::<EvalError>();
        assert_error::<ParseLogLevelError>();
    }

    #[test]
    fn error_codes_map_by_variant() {
        assert_eq!(EvalError::NotFound.error_code(), ErrorCode::FlagNotFound);
        assert_eq!(
            EvalError::NotReady.error_code(),
            ErrorCode::ProviderNotReady
        );
        assert!(EvalError::NotReady.is_not_found());
        let coerce = EvalError::UnableToCoerce {
            key: "k".into(),
            detail: "d".into(),
        };
        assert_eq!(coerce.error_code(), ErrorCode::ParseError);
        assert!(!coerce.is_not_found());
    }

    #[test]
    fn messages_copy_go_sentinels() {
        let e = EvalError::TypeMismatch {
            key: "k".into(),
            expected: ValueType::Int,
            found: ValueType::String,
        };
        assert_eq!(
            e.to_string(),
            r#"type_mismatch: config "k" has type string, expected int"#
        );
        assert_eq!(EvalError::NotFound.to_string(), "config not found");
    }

    #[test]
    fn log_levels_order_and_parse_case_insensitively() {
        assert!(LogLevel::Trace < LogLevel::Debug && LogLevel::Error < LogLevel::Fatal);
        assert_eq!("debug".parse::<LogLevel>(), Ok(LogLevel::Debug));
        assert_eq!("WaRn".parse::<LogLevel>(), Ok(LogLevel::Warn));
        assert!("verbose".parse::<LogLevel>().is_err());
    }
}

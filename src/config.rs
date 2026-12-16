//! Config and envelope types, and the envelope decode (plan section 6.6),
//! ported from `sdk-go/config.go`.
//!
//! Each config entry decodes on its own. A bad entry is skipped with a WARN
//! that names its key and valueType only; if every entry fails, the whole
//! envelope is rejected, so an undecodable payload can never install as an
//! empty workspace. Decode errors never carry the value or serde's error
//! text, which can quote the value.

use std::fmt;

use serde::de::{self, Deserialize, Deserializer};
use serde_json::value::RawValue;

use crate::goparse;
use crate::jsonde::{Obj, null_default, obj, obj_opt, obj_vec, string_vec};

/// The type of a config value (Go `ValueType`). Unknown types are kept.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ValueType {
    Bool,
    Int,
    Double,
    String,
    Json,
    StringList,
    LogLevel,
    WeightedValues,
    Schema,
    Provided,
    Duration,
    /// Any other string, including the empty one.
    Other(Box<str>),
}

impl ValueType {
    pub(crate) fn parse(s: &str) -> Self {
        match s {
            "bool" => Self::Bool,
            "int" => Self::Int,
            "double" => Self::Double,
            "string" => Self::String,
            "json" => Self::Json,
            "string_list" => Self::StringList,
            "log_level" => Self::LogLevel,
            "weighted_values" => Self::WeightedValues,
            "schema" => Self::Schema,
            "provided" => Self::Provided,
            "duration" => Self::Duration,
            other => Self::Other(other.into()),
        }
    }

    /// The wire name.
    pub(crate) fn as_str(&self) -> &str {
        match self {
            Self::Bool => "bool",
            Self::Int => "int",
            Self::Double => "double",
            Self::String => "string",
            Self::Json => "json",
            Self::StringList => "string_list",
            Self::LogLevel => "log_level",
            Self::WeightedValues => "weighted_values",
            Self::Schema => "schema",
            Self::Provided => "provided",
            Self::Duration => "duration",
            Self::Other(s) => s,
        }
    }
}

impl Default for ValueType {
    fn default() -> Self {
        Self::Other("".into())
    }
}

impl<'de> Deserialize<'de> for ValueType {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s: String = null_default(d)?;
        Ok(Self::parse(&s))
    }
}

/// The type of a config entry (Go `ConfigType`). Unknown types are kept.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ConfigType {
    FeatureFlag,
    Config,
    Segment,
    LogLevel,
    Schema,
    /// A qf1 secret: a document under `secrets/` or a type `secret` entry.
    Secret,
    /// Any other string, including the empty one.
    Other(Box<str>),
}

impl ConfigType {
    pub(crate) fn parse(s: &str) -> Self {
        match s {
            "feature_flag" => Self::FeatureFlag,
            "config" => Self::Config,
            "segment" => Self::Segment,
            "log_level" => Self::LogLevel,
            "schema" => Self::Schema,
            "secret" => Self::Secret,
            other => Self::Other(other.into()),
        }
    }
}

impl ConfigType {
    /// The wire name.
    pub(crate) fn as_str(&self) -> &str {
        match self {
            Self::FeatureFlag => "feature_flag",
            Self::Config => "config",
            Self::Segment => "segment",
            Self::LogLevel => "log_level",
            Self::Schema => "schema",
            Self::Secret => "secret",
            Self::Other(s) => s,
        }
    }
}

impl Default for ConfigType {
    fn default() -> Self {
        Self::Other("".into())
    }
}

impl<'de> Deserialize<'de> for ConfigType {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s: String = null_default(d)?;
        Ok(Self::parse(&s))
    }
}

/// Source of an ENV_VAR-provided value (Go `ProvidedData`).
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Deserialize)]
pub(crate) struct ProvidedData {
    #[serde(default, deserialize_with = "null_default")]
    pub(crate) source: String,
    #[serde(default, deserialize_with = "null_default")]
    pub(crate) lookup: String,
}

/// One entry of a weighted distribution (Go `WeightedValue`).
#[derive(Clone, Debug, Default, PartialEq, serde::Deserialize)]
pub(crate) struct WeightedValue {
    #[serde(default, deserialize_with = "null_default")]
    pub(crate) weight: i64,
    #[serde(default)]
    pub(crate) value: StoredValue,
}

/// A weighted distribution (Go `WeightedValuesData`).
#[derive(Clone, Debug, Default, PartialEq, serde::Deserialize)]
pub(crate) struct WeightedValuesData {
    #[serde(rename = "weightedValues", default, deserialize_with = "obj_vec")]
    pub(crate) weighted_values: Vec<WeightedValue>,
    #[serde(
        rename = "hashByPropertyName",
        default,
        deserialize_with = "null_default"
    )]
    pub(crate) hash_by_property_name: String,
}

/// Schema data (Go `SchemaData`).
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Deserialize)]
pub(crate) struct SchemaData {
    #[serde(rename = "schemaType", default, deserialize_with = "null_default")]
    pub(crate) schema_type: String,
    #[serde(default, deserialize_with = "null_default")]
    pub(crate) schema: String,
}

/// A decoded value payload, per the table in plan section 6.6.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum ValueData {
    Bool(bool),
    Int(i64),
    Double(f64),
    /// `string`, `log_level` and `duration` values.
    String(String),
    StringList(Vec<String>),
    /// A `json` value: never a JSON string.
    Json(serde_json::Value),
    Provided(ProvidedData),
    WeightedValues(WeightedValuesData),
    Schema(SchemaData),
    /// A stored `int` or `double` that does not parse, kept as its raw text
    /// so the typed getters report `UnableToCoerce` and the caller's default
    /// applies. May be confidential: never log it.
    Unparsed(String),
    /// A value of a type this SDK does not know, kept as JSON.
    Other(serde_json::Value),
}

/// The universal value wrapper (Go `Value`).
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct StoredValue {
    pub(crate) value_type: ValueType,
    /// `None` for a JSON `null` or missing value.
    pub(crate) data: Option<ValueData>,
    pub(crate) confidential: bool,
}

impl<'de> Deserialize<'de> for StoredValue {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Default, serde::Deserialize)]
        struct Wire {
            #[serde(rename = "type", default)]
            value_type: ValueType,
            #[serde(default)]
            value: Option<Box<RawValue>>,
            #[serde(default, deserialize_with = "null_default")]
            confidential: bool,
        }
        let Obj(wire) = Obj::<Wire>::deserialize(d)?;
        let data = match &wire.value {
            None => None,
            Some(raw) => {
                Some(decode_value(&wire.value_type, raw.get()).map_err(de::Error::custom)?)
            }
        };
        Ok(Self {
            value_type: wire.value_type,
            data,
            confidential: wire.confidential,
        })
    }
}

/// The JSON kind of a raw value, from its first byte.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    String,
    Number,
    Bool,
    Object,
    Array,
    Null,
}

fn kind(raw: &str) -> Kind {
    match raw.trim_start().as_bytes().first() {
        Some(b'"') => Kind::String,
        Some(b't' | b'f') => Kind::Bool,
        Some(b'{') => Kind::Object,
        Some(b'[') => Kind::Array,
        Some(b'n') | None => Kind::Null,
        Some(_) => Kind::Number,
    }
}

/// Decodes a non-null `value` member for `vt` (Go `Value.UnmarshalJSON`).
fn decode_value(vt: &ValueType, raw: &str) -> Result<ValueData, DecodeError> {
    let k = kind(raw);
    let wrong_type = || DecodeError::new(format!("value is not valid for type {}", vt.as_str()));
    let json = |e: serde_json::Error| DecodeError::from_json(&e);
    match vt {
        ValueType::Bool => match k {
            Kind::Bool => serde_json::from_str(raw).map(ValueData::Bool).map_err(json),
            _ => Err(wrong_type()),
        },
        // config.go:162-185. A string goes through ParseInt; a number is a
        // json.Number whose Int64() is ParseInt of its literal text. Either
        // way an unparseable value is kept raw.
        ValueType::Int => {
            let text = match k {
                Kind::String => serde_json::from_str::<String>(raw).map_err(json)?,
                Kind::Number => raw.trim().to_owned(),
                _ => return Err(wrong_type()),
            };
            Ok(match text.parse::<i64>() {
                Ok(i) => ValueData::Int(i),
                Err(_) => ValueData::Unparsed(text),
            })
        }
        // config.go:186-201. A number must be in range (Go's unmarshal into
        // float64 fails on overflow, and the string fallback then fails
        // too); a string goes through ParseFloat and is kept raw on failure.
        ValueType::Double => match k {
            Kind::Number => goparse::parse_float(raw.trim())
                .map(ValueData::Double)
                .map_err(|_| wrong_type()),
            Kind::String => {
                let text = serde_json::from_str::<String>(raw).map_err(json)?;
                Ok(match goparse::parse_float(&text) {
                    Ok(f) => ValueData::Double(f),
                    Err(_) => ValueData::Unparsed(text),
                })
            }
            _ => Err(wrong_type()),
        },
        ValueType::String | ValueType::LogLevel | ValueType::Duration => match k {
            Kind::String => serde_json::from_str(raw)
                .map(ValueData::String)
                .map_err(json),
            _ => Err(wrong_type()),
        },
        ValueType::Json => {
            if k == Kind::String {
                return Err(DecodeError::new(
                    "json value must not be a string (legacy stringified form); decode to native JSON",
                ));
            }
            serde_json::from_str(raw).map(ValueData::Json).map_err(json)
        }
        ValueType::Provided => from_obj(raw).map(ValueData::Provided),
        ValueType::StringList => {
            if k != Kind::Array {
                return Err(wrong_type());
            }
            let mut d = serde_json::Deserializer::from_str(raw);
            string_vec(&mut d)
                .map(ValueData::StringList)
                .map_err(|e| DecodeError::from_json(&e))
        }
        ValueType::WeightedValues => from_obj(raw).map(ValueData::WeightedValues),
        ValueType::Schema => from_obj(raw).map(ValueData::Schema),
        ValueType::Other(_) => serde_json::from_str(raw)
            .map(ValueData::Other)
            .map_err(json),
    }
}

/// Decodes a struct from a JSON object (never an array), Go style.
fn from_obj<T>(raw: &str) -> Result<T, DecodeError>
where
    T: for<'de> Deserialize<'de> + Default,
{
    serde_json::from_str::<Obj<T>>(raw)
        .map(|o| o.0)
        .map_err(|e| DecodeError::from_json(&e))
}

/// A criterion (Go `Criterion`).
#[derive(Clone, Debug, Default, PartialEq, serde::Deserialize)]
pub(crate) struct Criterion {
    #[serde(rename = "propertyName", default, deserialize_with = "null_default")]
    pub(crate) property_name: String,
    #[serde(default, deserialize_with = "null_default")]
    pub(crate) operator: String,
    #[serde(rename = "valueToMatch", default)]
    pub(crate) value_to_match: Option<StoredValue>,
}

/// A rule: criteria ANDed together, and the value it gives (Go `Rule`).
#[derive(Clone, Debug, Default, PartialEq, serde::Deserialize)]
pub(crate) struct Rule {
    #[serde(default, deserialize_with = "obj_vec")]
    pub(crate) criteria: Vec<Criterion>,
    #[serde(default)]
    pub(crate) value: StoredValue,
}

/// Rules tried top to bottom, first match wins (Go `RuleSet`).
#[derive(Clone, Debug, Default, PartialEq, serde::Deserialize)]
pub(crate) struct RuleSet {
    #[serde(default, deserialize_with = "obj_vec")]
    pub(crate) rules: Vec<Rule>,
}

/// One environment's rules (Go `Environment`).
#[derive(Clone, Debug, Default, PartialEq, serde::Deserialize)]
pub(crate) struct Environment {
    #[serde(default, deserialize_with = "null_default")]
    pub(crate) id: String,
    #[serde(default, deserialize_with = "obj_vec")]
    pub(crate) rules: Vec<Rule>,
}

/// One config, filtered to one environment (Go `ConfigResponse`).
#[derive(Clone, Debug, Default, PartialEq, serde::Deserialize)]
pub(crate) struct ConfigResponse {
    #[serde(default, deserialize_with = "null_default")]
    pub(crate) id: String,
    #[serde(default, deserialize_with = "null_default")]
    pub(crate) key: String,
    #[serde(rename = "type", default)]
    pub(crate) config_type: ConfigType,
    #[serde(rename = "valueType", default)]
    pub(crate) value_type: ValueType,
    #[serde(rename = "sendToClientSdk", default, deserialize_with = "null_default")]
    pub(crate) send_to_client_sdk: bool,
    #[serde(default, deserialize_with = "obj")]
    pub(crate) default: RuleSet,
    #[serde(default, deserialize_with = "obj_opt")]
    pub(crate) environment: Option<Environment>,
}

/// Envelope metadata (Go `Meta`).
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Deserialize)]
pub(crate) struct Meta {
    #[serde(default, deserialize_with = "null_default")]
    pub(crate) version: String,
    #[serde(default, deserialize_with = "null_default")]
    pub(crate) environment: String,
    #[serde(rename = "workspaceId", default, deserialize_with = "null_default")]
    pub(crate) workspace_id: String,
    /// Monotonic per-branch commit counter; 0 when the server omits it.
    #[serde(default, deserialize_with = "null_default")]
    pub(crate) generation: i64,
}

/// A config download (Go `ConfigEnvelope`).
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct ConfigEnvelope {
    pub(crate) configs: Vec<ConfigResponse>,
    pub(crate) meta: Meta,
}

impl ConfigEnvelope {
    /// Whether this is a config envelope at all, rather than some other JSON
    /// object (a proxy error body, a maintenance page, `{}`) that happened to
    /// decode. A real envelope always has a non-empty `meta.version`;
    /// anything else must never install, because it would wipe every key on
    /// an established client (Go `validate`, qfg-9dxb.3).
    pub(crate) fn validate(&self) -> Result<(), DecodeError> {
        if self.meta.version.is_empty() {
            return Err(DecodeError::new(
                "not a config envelope: missing meta.version",
            ));
        }
        Ok(())
    }
}

/// Why a payload or a config did not decode. Never holds the value or
/// serde's error text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DecodeError {
    message: String,
}

impl DecodeError {
    pub(crate) fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    /// A serde_json error reduced to its category and position.
    pub(crate) fn from_json(e: &serde_json::Error) -> Self {
        let category = match e.classify() {
            serde_json::error::Category::Io => "I/O",
            serde_json::error::Category::Syntax => "JSON syntax",
            serde_json::error::Category::Data => "JSON data",
            serde_json::error::Category::Eof => "unexpected end of JSON",
        };
        Self::new(format!(
            "{category} error at line {} column {}",
            e.line(),
            e.column()
        ))
    }
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for DecodeError {}

/// Decodes a delivery payload (an HTTP body or an SSE event) the way Go's
/// `decodeEnvelope` does. Call [`ConfigEnvelope::validate`] before
/// installing.
pub(crate) fn decode_envelope(bytes: &[u8]) -> Result<ConfigEnvelope, DecodeError> {
    #[derive(Default, serde::Deserialize)]
    struct RawEnvelope {
        #[serde(default)]
        configs: Option<Vec<Box<RawValue>>>,
        #[serde(default, deserialize_with = "obj")]
        meta: Meta,
    }
    let Obj(raw) = serde_json::from_slice::<Obj<RawEnvelope>>(bytes)
        .map_err(|e| DecodeError::from_json(&e))?;
    let mut env = ConfigEnvelope {
        configs: Vec::new(),
        meta: raw.meta,
    };
    let Some(entries) = raw.configs else {
        return Ok(env);
    };
    env.configs.reserve(entries.len());
    let mut first_err = None;
    for entry in entries {
        match serde_json::from_str::<Obj<ConfigResponse>>(entry.get()) {
            Ok(Obj(cfg)) => env.configs.push(cfg),
            Err(e) => {
                if first_err.is_none() {
                    first_err = Some(DecodeError::from_json(&e));
                }
                let (key, value_type) = entry_identity(entry.get());
                // Never log the error: its text can quote the raw value,
                // which may be confidential.
                log::warn!(
                    target: "quonfig",
                    "quonfig: skipping config that failed to decode; other configs are unaffected key={key:?} valueType={value_type:?} version={:?}",
                    env.meta.version
                );
            }
        }
    }
    if env.configs.is_empty() {
        if let Some(e) = first_err {
            return Err(e);
        }
    }
    Ok(env)
}

/// The key and valueType of an entry that failed to decode, read loosely
/// for the WARN (Go decodes them into a two-field struct and ignores
/// errors). A field that is missing or not a string reads as "".
fn entry_identity(raw: &str) -> (String, String) {
    let v: serde_json::Value = serde_json::from_str(raw).unwrap_or_default();
    let field = |name: &str| {
        v.get(name)
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    (field("key"), field("valueType"))
}

/// Go's `effectiveSendToClientSdk`: feature flags always go to client SDKs.
pub(crate) fn effective_send_to_client_sdk(t: &ConfigType, raw: bool) -> bool {
    *t == ConfigType::FeatureFlag || raw
}

#[cfg(test)]
pub(crate) fn decode_stored_value(s: &str) -> Result<StoredValue, serde_json::Error> {
    serde_json::from_str(s)
}

#[cfg(test)]
mod tests;

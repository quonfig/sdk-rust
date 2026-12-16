//! Ports of `sdk-go/env_var_coercion_test.go` at the resolver level (the
//! getter-level forms come with the typed getters in milestone 4), plus Go
//! `strconv` edges captured from Go 1.26.

use super::*;
use crate::config::ProvidedData;

fn provided(lookup: &str) -> StoredValue {
    StoredValue {
        value_type: ValueType::Provided,
        data: Some(ValueData::Provided(ProvidedData {
            source: "ENV_VAR".into(),
            lookup: lookup.into(),
        })),
        confidential: false,
    }
}

/// Resolves `env.cfg` (ENV_VAR `QF_ENV`) as `vt` with the variable set to
/// `env_value`.
fn resolve_env(vt: ValueType, env_value: &str) -> Result<StoredValue, ResolveError> {
    let v = provided("QF_ENV");
    let env = |name: &str| (name == "QF_ENV").then(|| env_value.to_owned());
    resolve_value(&v, "env.cfg", &vt, &env).map(Cow::into_owned)
}

#[test]
fn string_list_splits_on_comma() {
    for (env, want) in [
        ("a,b,c", vec!["a", "b", "c"]),
        ("a, b ,  c", vec!["a", "b", "c"]),
        ("single", vec!["single"]),
        ("", vec![]),
        ("a,,b", vec!["a", "", "b"]),
        ("\u{a0}a\u{3000},\tb\n", vec!["a", "b"]),
    ] {
        let got = resolve_env(ValueType::StringList, env).unwrap();
        let want: Vec<String> = want.into_iter().map(str::to_owned).collect();
        assert_eq!(got.data, Some(ValueData::StringList(want)), "{env:?}");
        assert_eq!(got.value_type, ValueType::StringList);
    }
}

#[test]
fn json_parses() {
    for (env, want) in [
        (
            r#"{"a":1,"b":[true,"x"]}"#,
            serde_json::json!({"a": 1, "b": [true, "x"]}),
        ),
        ("[1,2]", serde_json::json!([1, 2])),
        ("42", serde_json::json!(42)),
        ("null", serde_json::Value::Null),
    ] {
        let got = resolve_env(ValueType::Json, env).unwrap();
        assert_eq!(got.data, Some(ValueData::Json(want)), "{env}");
    }
}

#[test]
fn uncoercible_is_unable_to_coerce() {
    for (vt, env) in [
        (ValueType::Json, r#"{"a":"#),
        (ValueType::Json, "not json"),
        (ValueType::Int, "30s"),
        (ValueType::Int, "twelve"),
        (ValueType::Int, "1_000"),
        (ValueType::Int, " 1"),
        (ValueType::Int, "0x10"),
        (ValueType::Int, "99999999999999999999"),
        (ValueType::Int, "9223372036854775808"),
        (ValueType::Double, "abc"),
        (ValueType::Double, ""),
        (ValueType::Double, "1e400"),
        (ValueType::Double, "-1e400"),
        (ValueType::Bool, "maybe"),
        (ValueType::Bool, "yes"),
        (ValueType::Bool, "tRUE"),
        (ValueType::Duration, "30s"),
        (ValueType::Duration, "PT0.5H"),
    ] {
        let err = resolve_env(vt.clone(), env).unwrap_err();
        assert_eq!(err.kind, ResolveErrorKind::UnableToCoerce, "{vt:?} {env:?}");
    }
}

/// Go `strconv.ParseInt` range vs syntax reasons, and `ParseFloat`'s
/// `ErrRange` on overflow (but not on underflow).
#[test]
fn numeric_reasons_match_go() {
    let reason = |vt: ValueType, env: &str| resolve_env(vt, env).unwrap_err().message;
    assert!(
        reason(ValueType::Int, "99999999999999999999").ends_with("parsing int: value out of range")
    );
    assert!(reason(ValueType::Int, "x").ends_with("parsing int: invalid syntax"));
    assert!(reason(ValueType::Double, "1e400").ends_with("parsing double: value out of range"));
    assert!(reason(ValueType::Double, "abc").ends_with("parsing double: invalid syntax"));
    assert!(reason(ValueType::Bool, "maybe").ends_with("parsing bool: invalid syntax"));
}

#[test]
fn values_go_accepts() {
    let cases: &[(ValueType, &str, ValueData)] = &[
        (ValueType::Int, "1234", ValueData::Int(1234)),
        (ValueType::Int, "+5", ValueData::Int(5)),
        (
            ValueType::Int,
            "-9223372036854775808",
            ValueData::Int(i64::MIN),
        ),
        (ValueType::Double, "1e-400", ValueData::Double(0.0)),
        (ValueType::Double, "0x1p-2", ValueData::Double(0.25)),
        (ValueType::Double, "1_000", ValueData::Double(1000.0)),
        (ValueType::Double, "+Inf", ValueData::Double(f64::INFINITY)),
        (ValueType::Double, "3", ValueData::Double(3.0)),
        (ValueType::Bool, "1", ValueData::Bool(true)),
        (ValueType::Bool, "True", ValueData::Bool(true)),
        (ValueType::Bool, "F", ValueData::Bool(false)),
        (ValueType::Bool, "FALSE", ValueData::Bool(false)),
        (
            ValueType::String,
            "hello",
            ValueData::String("hello".into()),
        ),
        (ValueType::String, "", ValueData::String(String::new())),
        (
            ValueType::Duration,
            "PT1.5S",
            ValueData::String("PT1.5S".into()),
        ),
    ];
    for (vt, env, want) in cases {
        let got = resolve_env(vt.clone(), env).unwrap();
        assert_eq!(got.data.as_ref(), Some(want), "{vt:?} {env:?}");
        assert_eq!(&got.value_type, vt);
        assert!(!got.confidential);
    }
}

/// Go `valueTypeToType`: any other config type reads the variable as a
/// string.
#[test]
fn other_types_read_as_string() {
    for vt in [
        ValueType::LogLevel,
        ValueType::default(),
        ValueType::parse("something_new"),
    ] {
        let got = resolve_env(vt.clone(), "x").unwrap();
        assert_eq!(got.value_type, ValueType::String, "{vt:?}");
        assert_eq!(got.data, Some(ValueData::String("x".into())));
    }
}

#[test]
fn missing_variable_is_missing_env_var() {
    let v = provided("NOT_SET");
    let err = resolve_value(&v, "env.cfg", &ValueType::String, &|_| None).unwrap_err();
    assert_eq!(err.kind, ResolveErrorKind::MissingEnvVar);
    assert_eq!(
        err.to_string(),
        r#"missing_env_var: environment variable "NOT_SET" not set for config "env.cfg""#
    );
}

/// `TestEnvVar_CoercionErrorDoesNotEchoValue`.
#[test]
fn coercion_error_does_not_echo_value() {
    const SECRET: &str = "s3cr3t-xyz";
    for (vt, env) in [
        (ValueType::Int, SECRET.to_owned()),
        (ValueType::Int, format!("99999999999999999999{SECRET}")),
        (ValueType::Double, SECRET.to_owned()),
        (ValueType::Bool, SECRET.to_owned()),
        (ValueType::Json, format!(r#"{{"k":"{SECRET}""#)),
        (ValueType::Duration, format!("P{SECRET}")),
    ] {
        let err = resolve_env(vt.clone(), &env).unwrap_err();
        assert_eq!(err.kind, ResolveErrorKind::UnableToCoerce);
        let msg = err.to_string();
        assert!(
            !msg.contains(SECRET),
            "{vt:?}: error echoes the value: {msg}"
        );
        for want in ["QF_ENV", "env.cfg", vt.as_str(), "unable_to_coerce_env_var"] {
            assert!(msg.contains(want), "{vt:?}: {msg:?} lacks {want:?}");
        }
    }
}

#[test]
fn non_provided_values_pass_through() {
    let v = StoredValue {
        value_type: ValueType::Int,
        data: Some(ValueData::Int(7)),
        confidential: true,
    };
    let got = resolve_value(&v, "k", &ValueType::Int, &|_| panic!("no lookup")).unwrap();
    assert!(matches!(got, Cow::Borrowed(_)));
    // A provided value from another source is kept as it is.
    let mut other = provided("X");
    if let Some(ValueData::Provided(p)) = &mut other.data {
        p.source = "SOMETHING_ELSE".into();
    }
    let got = resolve_value(&other, "k", &ValueType::Int, &|_| panic!("no lookup")).unwrap();
    assert_eq!(*got, other);
}

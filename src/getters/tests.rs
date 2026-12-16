//! Getter, details and `should_log` tests, ported from sdk-go
//! `typed_read_test.go`, `evaluation_details_test.go`,
//! `resolve_panic_test.go` and `logger_test.go`. The cross-SDK matrix runs
//! in the conformance crate; these cover what the corpus cannot express:
//! values JSON cannot store, the once-per-key logs, the panic boundary and
//! the not-ready state.

use std::cell::Cell;
use std::collections::HashMap;
use std::sync::Arc;

use super::*;
use crate::client::ClientBuilder;
use crate::details::ErrorCode;
use crate::env::BootstrapEnv;
use crate::testlog;
use crate::workspace::tests::{TempDir, write_workspace};

thread_local! {
    /// Makes the next evaluation on this thread panic (Go's panicking
    /// evaluator stub).
    pub(crate) static PANIC_IN_EVAL: Cell<bool> = const { Cell::new(false) };
}

fn builder() -> ClientBuilder {
    Client::builder().with_bootstrap_env(BootstrapEnv::Map(Arc::new(HashMap::new())))
}

/// A config doc whose default rule serves `value` (a JSON `{type,value}`).
fn doc(key: &str, value_type: &str, value: &str) -> String {
    format!(
        r#"{{"id":"id-{key}","key":"{key}","type":"config","valueType":"{value_type}","default":{{"rules":[{{"criteria":[{{"operator":"ALWAYS_TRUE"}}],"value":{value}}}]}}}}"#
    )
}

/// A datadir client over `docs` (`(key, doc)`), environment Production.
fn client_with(docs: &[(&str, String)]) -> (TempDir, Client) {
    client_with_builder(docs, builder())
}

fn client_with_builder(docs: &[(&str, String)], b: ClientBuilder) -> (TempDir, Client) {
    let paths: Vec<(String, &str)> = docs
        .iter()
        .map(|(k, d)| (format!("configs/{k}.json"), d.as_str()))
        .collect();
    let files: Vec<(&str, &str)> = paths.iter().map(|(p, d)| (p.as_str(), *d)).collect();
    let dir = write_workspace(&files);
    let client = b
        .datadir(dir.path())
        .environment("Production")
        .build()
        .unwrap();
    (dir, client)
}

fn count(lines: &[testlog::Line], needle: &str) -> usize {
    lines.iter().filter(|l| l.message.contains(needle)).count()
}

#[test]
fn get_int_takes_only_safe_whole_doubles() {
    let max = "9007199254740991";
    let cases: &[(&str, Option<i64>)] = &[
        ("3.0", Some(3)),
        ("-42.0", Some(-42)),
        (max, Some(9_007_199_254_740_991)),
        ("-9007199254740991", Some(-9_007_199_254_740_991)),
        ("3.9", None),
        ("9007199254740992", None),
        ("-9007199254740992", None),
        ("1e308", None),
    ];
    for (raw, want) in cases {
        let (_d, c) = client_with(&[(
            "d",
            doc(
                "d",
                "double",
                &format!(r#"{{"type":"double","value":{raw}}}"#),
            ),
        )]);
        match (c.get_int("d", None), want) {
            (Ok(Some(got)), Some(w)) => assert_eq!(got, *w, "{raw}"),
            (Err(EvalError::TypeMismatch { expected, .. }), None) => {
                assert_eq!(expected, ValueType::Int, "{raw}");
            }
            (got, _) => panic!("get_int({raw}) = {got:?}, want {want:?}"),
        }
    }
}

#[test]
fn mismatch_returns_absent_and_type_mismatch() {
    let (_d, c) = client_with(&[(
        "s",
        doc("s", "string", r#"{"type":"string","value":"false"}"#),
    )]);
    let e = c.get_bool("s", None).unwrap_err();
    assert!(matches!(e, EvalError::TypeMismatch { .. }), "{e:?}");
    assert_eq!(e.error_code(), ErrorCode::TypeMismatch);
    assert!(!c.get_bool_or("s", None, false));
    assert!(matches!(
        c.get_int("s", None),
        Err(EvalError::TypeMismatch { .. })
    ));
    assert_eq!(c.get_int_or("s", None, 7), 7);
    // Strings are never coerced; a log_level reads as a string.
    let (_d, c) = client_with(&[(
        "lvl",
        doc(
            "lvl",
            "log_level",
            r#"{"type":"log_level","value":"DEBUG"}"#,
        ),
    )]);
    assert_eq!(c.get_string("lvl", None), Ok(Some("DEBUG".to_owned())));
}

#[test]
fn failed_read_logs_once_per_key_and_never_the_value() {
    let (_d, c) = client_with(&[
        (
            "a",
            doc("a", "string", r#"{"type":"string","value":"fast"}"#),
        ),
        (
            "b",
            doc("b", "string", r#"{"type":"string","value":"slow"}"#),
        ),
    ]);
    let ((), lines) = testlog::capture(|| {
        for _ in 0..3 {
            let _ = c.get_bool("a", None);
            let _ = c.get_int("a", None);
            let _ = c.is_enabled("a", None);
        }
        let _ = c.get_bool("b", None);
    });
    assert_eq!(count(&lines, r#"read of "a""#), 1, "{lines:?}");
    assert_eq!(count(&lines, r#"read of "b""#), 1, "{lines:?}");
    for l in &lines {
        assert!(
            !l.message.contains("fast") && !l.message.contains("slow"),
            "{l:?}"
        );
        assert_eq!(l.level, log::Level::Warn);
    }
}

#[test]
fn missing_key_is_not_found_and_not_logged() {
    let (_d, c) = client_with(&[]);
    let (r, lines) = testlog::capture(|| c.get_string("missing", None));
    assert_eq!(r, Err(EvalError::NotFound));
    assert!(r.unwrap_err().is_not_found());
    assert_eq!(count(&lines, "missing"), 0, "{lines:?}");
    assert_eq!(c.get_string_or("missing", None, "dflt"), "dflt");
}

#[test]
fn is_enabled_on_a_missing_key_is_false_and_logs_once() {
    let (_d, c) = client_with(&[]);
    let (on, lines) =
        testlog::capture(|| (0..3).fold(false, |acc, _| acc | c.is_enabled("missing.flag", None)));
    assert!(!on);
    assert_eq!(count(&lines, "missing.flag"), 1, "{lines:?}");
    assert!(
        lines[0].message.contains("is_enabled returns false"),
        "{lines:?}"
    );
}

#[test]
fn no_matching_rule_is_ok_none() {
    let d = r#"{"id":"1","key":"t","type":"config","valueType":"string","default":{"rules":[{"criteria":[{"propertyName":"user.plan","operator":"PROP_IS_ONE_OF","valueToMatch":{"type":"string_list","value":["pro"]}}],"value":{"type":"string","value":"pro-value"}}]}}"#;
    let (_d, c) = client_with(&[("t", d.to_owned())]);
    assert_eq!(c.get_string("t", None), Ok(None));
    assert_eq!(c.get_string_or("t", None, "dflt"), "dflt");
    let pro = Contexts::new().with("user", [("plan", "pro")]);
    assert_eq!(
        c.get_string("t", Some(&pro)),
        Ok(Some("pro-value".to_owned()))
    );
    let details = c.evaluate_details("t", None);
    assert_eq!(details.reason(), Reason::Default);
    assert_eq!(details.variant(), "default");
    assert_eq!(details.error_code(), None);
    assert_eq!(details.flag_metadata()["configId"], "1");
}

#[test]
fn malformed_stored_numbers_are_unable_to_coerce() {
    let (_d, c) = client_with(&[("i", doc("i", "int", r#"{"type":"int","value":"twelve"}"#))]);
    let e = c.get_int("i", None).unwrap_err();
    assert_eq!(
        e.to_string(),
        r#"unable_to_coerce_env_var: config "i" has a malformed int value"#
    );
    assert!(!e.to_string().contains("twelve"));
    let d = c.evaluate_details("i", None);
    assert_eq!(d.reason(), Reason::Error);
    assert_eq!(d.error_code(), Some(ErrorCode::ParseError));
}

#[test]
fn typed_getters_return_owned_values() {
    let (_d, c) = client_with(&[
        ("s", doc("s", "string", r#"{"type":"string","value":"v"}"#)),
        ("i", doc("i", "int", r#"{"type":"int","value":30}"#)),
        ("f", doc("f", "double", r#"{"type":"double","value":1.5}"#)),
        ("b", doc("b", "bool", r#"{"type":"bool","value":true}"#)),
        (
            "l",
            doc(
                "l",
                "string_list",
                r#"{"type":"string_list","value":["a","b"]}"#,
            ),
        ),
        ("j", doc("j", "json", r#"{"type":"json","value":{"a":1}}"#)),
        (
            "t",
            doc("t", "duration", r#"{"type":"duration","value":"PT90S"}"#),
        ),
    ]);
    assert_eq!(c.get_string_or("s", None, "x"), "v");
    assert_eq!(c.get_int_or("i", None, 0), 30);
    assert_eq!(c.get_float_or("i", None, 0.0), 30.0);
    assert_eq!(c.get_float_or("f", None, 0.0), 1.5);
    assert!(c.get_bool_or("b", None, false));
    assert!(c.is_enabled("b", None));
    assert_eq!(c.get_string_list_or("l", None, vec![]), vec!["a", "b"]);
    assert_eq!(
        c.get_json_or("j", None, serde_json::Value::Null),
        serde_json::json!({"a": 1})
    );
    assert_eq!(
        c.get_duration_or("t", None, Duration::ZERO),
        Duration::from_secs(90)
    );
    // Not a flag: is_enabled is false for a non-bool.
    assert!(!c.is_enabled("s", None));
}

// --- evaluate_details (evaluation_details_test.go) ---------------------------

#[test]
fn details_static_variant_and_metadata() {
    let (_d, c) = client_with(&[("s", doc("s", "string", r#"{"type":"string","value":"v"}"#))]);
    let d = c.evaluate_details("s", None);
    assert_eq!(d.value(), Some(&Value::String("v".into())));
    assert_eq!(d.reason(), Reason::Static);
    assert_eq!(d.variant(), "static");
    assert_eq!(d.error_code(), None);
    assert_eq!(d.error_message(), None);
    let md = d.flag_metadata();
    assert_eq!(md["configId"], "id-s");
    assert_eq!(md["configType"], "CONFIG");
    assert_eq!(md["environment"], "Production");
    assert!(!md.contains_key("ruleIndex"));
}

#[test]
fn details_targeting_match_variant_and_metadata() {
    let d = r#"{"id":"7","key":"t","type":"feature_flag","valueType":"bool","default":{"rules":[{"criteria":[{"propertyName":"user.plan","operator":"PROP_IS_ONE_OF","valueToMatch":{"type":"string_list","value":["pro"]}}],"value":{"type":"bool","value":true}},{"criteria":[{"operator":"ALWAYS_TRUE"}],"value":{"type":"bool","value":false}}]}}"#;
    let (_d, c) = client_with(&[("t", d.to_owned())]);
    let free = Contexts::new().with("user", [("plan", "free")]);
    let d = c.evaluate_details("t", Some(&free));
    assert_eq!(d.value(), Some(&Value::Bool(false)));
    assert_eq!(d.reason(), Reason::TargetingMatch);
    assert_eq!(d.variant(), "targeting:1");
    assert_eq!(d.flag_metadata()["ruleIndex"], 1);
    assert_eq!(d.flag_metadata()["configType"], "FEATURE_FLAG");
}

#[test]
fn details_split_reports_split_even_for_bucket_0() {
    let d = r#"{"id":"9","key":"w","type":"config","valueType":"string","default":{"rules":[{"criteria":[{"operator":"ALWAYS_TRUE"}],"value":{"type":"weighted_values","value":{"hashByPropertyName":"user.id","weightedValues":[{"weight":100,"value":{"type":"string","value":"only"}}]}}}]}}"#;
    let (_d, c) = client_with(&[("w", d.to_owned())]);
    let ctx = Contexts::new().with("user", [("id", "u1")]);
    let d = c.evaluate_details("w", Some(&ctx));
    assert_eq!(d.value(), Some(&Value::String("only".into())));
    assert_eq!(d.reason(), Reason::Split);
    assert_eq!(d.variant(), "split:0");
    assert_eq!(d.flag_metadata()["weightedValueIndex"], 0);
    assert_eq!(d.flag_metadata()["ruleIndex"], 0);
    assert!(!d.flag_metadata().contains_key("hashPropertyMissing"));

    // A missing hash property is flagged and logged once per key.
    let (details, lines) = testlog::capture(|| {
        let _ = c.evaluate_details("w", None);
        c.evaluate_details("w", None)
    });
    assert_eq!(details.flag_metadata()["hashPropertyMissing"], true);
    assert_eq!(
        count(&lines, "which is missing from context"),
        1,
        "{lines:?}"
    );
}

#[test]
fn details_flag_not_found_has_typed_error_code_and_no_metadata() {
    let (_d, c) = client_with(&[]);
    let d = c.evaluate_details("nope", None);
    assert_eq!(d.value(), None);
    assert_eq!(d.reason(), Reason::Error);
    assert_eq!(d.error_code(), Some(ErrorCode::FlagNotFound));
    assert_eq!(d.error_message(), Some("config not found"));
    assert_eq!(d.variant(), "default");
    assert!(d.flag_metadata().is_empty());
}

#[test]
fn details_parse_error_from_env_var_coercion_never_echoes_the_value() {
    let d = r#"{"id":"3","key":"p","type":"config","valueType":"int","default":{"rules":[{"criteria":[{"operator":"ALWAYS_TRUE"}],"value":{"type":"provided","value":{"source":"ENV_VAR","lookup":"QUONFIG_TEST_NOT_A_NUMBER"}}}]}}"#;
    let (_d, c) = client_with_builder(
        &[("p", d.to_owned())],
        builder()
            .env_lookup(|name| (name == "QUONFIG_TEST_NOT_A_NUMBER").then(|| "hunter2".to_owned())),
    );
    let d = c.evaluate_details("p", None);
    assert_eq!(d.reason(), Reason::Error);
    assert_eq!(d.error_code(), Some(ErrorCode::ParseError));
    let msg = d.error_message().unwrap();
    assert!(msg.contains("QUONFIG_TEST_NOT_A_NUMBER"), "{msg}");
    assert!(!msg.contains("hunter2"), "{msg}");
    assert_eq!(d.flag_metadata()["configId"], "3");
}

/// A `json` config holding JSON null: details report `Value::Json(null)`,
/// as `get_json` does, not "no value".
#[test]
fn details_json_null_is_a_json_value() {
    let (_d, c) = client_with(&[("j", doc("j", "json", r#"{"type":"json","value":null}"#))]);
    assert_eq!(c.get_json("j", None), Ok(Some(serde_json::Value::Null)));
    let d = c.evaluate_details("j", None);
    assert_eq!(d.value(), Some(&Value::Json(serde_json::Value::Null)));
    assert_eq!(d.reason(), Reason::Static);
    assert_eq!(d.error_code(), None);
}

/// A matched value the evaluator leaves unresolved (a `provided` value with
/// a source other than ENV_VAR) reports the evaluation reason and no error
/// code, as Go's resolveDetail does; it has no `Value` form, so no value.
#[test]
fn details_unresolved_provided_value_has_no_error_code() {
    let d = r#"{"id":"4","key":"u","type":"config","valueType":"string","default":{"rules":[{"criteria":[{"operator":"ALWAYS_TRUE"}],"value":{"type":"provided","value":{"source":"OTHER","lookup":"X"}}}]}}"#;
    let (_d, c) = client_with(&[("u", d.to_owned())]);
    let d = c.evaluate_details("u", None);
    assert_eq!(d.error_code(), None, "{:?}", d.error_message());
    assert_eq!(d.reason(), Reason::Static);
    assert_eq!(d.value(), None);
}

#[test]
fn error_codes_have_stable_strings() {
    assert_eq!(ErrorCode::FlagNotFound.as_str(), "FLAG_NOT_FOUND");
    assert_eq!(ErrorCode::TypeMismatch.as_str(), "TYPE_MISMATCH");
    assert_eq!(ErrorCode::ParseError.as_str(), "PARSE_ERROR");
    assert_eq!(ErrorCode::ProviderNotReady.as_str(), "PROVIDER_NOT_READY");
    assert_eq!(ErrorCode::General.as_str(), "GENERAL");
    assert_eq!(Reason::TargetingMatch.as_str(), "TARGETING_MATCH");
}

// --- panic boundary (resolve_panic_test.go) ----------------------------------

#[test]
fn getters_recover_an_evaluator_panic_and_return_the_default() {
    let (_d, c) = client_with(&[("s", doc("s", "string", r#"{"type":"string","value":"v"}"#))]);
    let inject = |f: &dyn Fn()| {
        PANIC_IN_EVAL.with(|p| p.set(true));
        f();
        PANIC_IN_EVAL.with(|p| p.set(false));
    };
    let ((), lines) = testlog::capture(|| {
        inject(&|| assert_eq!(c.get_string_or("s", None, "dflt"), "dflt"));
        inject(&|| {
            assert_eq!(
                c.get_string("s", None),
                Err(EvalError::General { key: "s".into() })
            );
        });
        inject(&|| assert!(!c.is_enabled("s", None)));
        inject(&|| assert!(c.should_log("s", LogLevel::Info, None)));
        inject(&|| {
            let d = c.evaluate_details("s", None);
            assert_eq!(d.reason(), Reason::Error);
            assert_eq!(d.error_code(), Some(ErrorCode::General));
        });
    });
    assert!(
        lines
            .iter()
            .any(|l| l.level == log::Level::Error && l.message.contains("recovered panic")),
        "{lines:?}"
    );
    // The client still works after.
    assert_eq!(c.get_string_or("s", None, "dflt"), "v");
}

// --- not ready -----------------------------------------------------------------

#[test]
fn reads_before_any_install_are_not_ready() {
    let c = Client::from_shared(Shared::new(crate::resolve::process_env_lookup()));
    assert!(!c.is_ready());
    let (r, lines) = testlog::capture(|| {
        let r = c.get_string("k", None);
        let _ = c.get_string("k", None);
        r
    });
    assert_eq!(r, Err(EvalError::NotReady));
    assert!(r.unwrap_err().is_not_found());
    assert_eq!(count(&lines, "client not ready"), 1, "{lines:?}");
    assert!(!c.is_enabled("k", None));
    let d = c.evaluate_details("k", None);
    assert_eq!(d.error_code(), Some(ErrorCode::ProviderNotReady));
    assert_eq!(d.reason(), Reason::Error);
    assert_eq!(c.get_int_or("k", None, 5), 5);
}

// --- should_log (logger_test.go) -----------------------------------------------

const LOG_LEVEL_DOC: &str = r#"{"id":"ll","key":"log-level.app","type":"log_level","valueType":"log_level","default":{"rules":[
    {"criteria":[{"propertyName":"quonfig-sdk-logging.key","operator":"PROP_IS_ONE_OF","valueToMatch":{"type":"string_list","value":["com.example.Noisy"]}}],"value":{"type":"log_level","value":"ERROR"}},
    {"criteria":[{"propertyName":"quonfig-sdk-logging.key","operator":"PROP_IS_ONE_OF","valueToMatch":{"type":"string_list","value":["my_app::db"]}}],"value":{"type":"log_level","value":"TRACE"}},
    {"criteria":[{"propertyName":"user.tier","operator":"PROP_IS_ONE_OF","valueToMatch":{"type":"string_list","value":["debug"]}}],"value":{"type":"log_level","value":"DEBUG"}},
    {"criteria":[{"operator":"ALWAYS_TRUE"}],"value":{"type":"log_level","value":"INFO"}}]}}"#;

fn logger_client(logger_key: bool) -> (TempDir, Client) {
    let b = if logger_key {
        builder().logger_key("log-level.app")
    } else {
        builder()
    };
    client_with_builder(&[("log-level.app", LOG_LEVEL_DOC.to_owned())], b)
}

#[test]
fn should_log_path_evaluates_per_logger_rules() {
    let (_d, c) = logger_client(true);
    assert!(!c.should_log_path("com.example.Noisy", LogLevel::Warn, None));
    assert!(c.should_log_path("com.example.Noisy", LogLevel::Error, None));
    assert!(c.should_log_path("other", LogLevel::Info, None));
    assert!(!c.should_log_path("other", LogLevel::Debug, None));
}

#[test]
fn should_log_path_passes_native_identifiers_unnormalized() {
    let (_d, c) = logger_client(true);
    assert!(c.should_log_path("my_app::db", LogLevel::Trace, None));
    // Not normalized to another spelling.
    assert!(!c.should_log_path("my_app.db", LogLevel::Trace, None));
}

#[test]
#[should_panic(expected = "should_log_path needs a logger key")]
fn should_log_path_panics_without_a_logger_key() {
    let (_d, c) = logger_client(false);
    let _ = c.should_log_path("x", LogLevel::Info, None);
}

#[test]
fn should_log_primitive_still_works() {
    let (_d, c) = logger_client(false);
    assert!(c.should_log("log-level.app", LogLevel::Info, None));
    assert!(!c.should_log("log-level.app", LogLevel::Debug, None));
    // Missing or unreadable: log everything.
    assert!(c.should_log("log-level.missing", LogLevel::Trace, None));
    let ctx = Contexts::new().with("user", [("tier", "debug")]);
    assert!(c.should_log("log-level.app", LogLevel::Debug, Some(&ctx)));
}

#[test]
fn unknown_configured_level_logs_everything() {
    let (_d, c) = client_with(&[(
        "log-level.x",
        doc(
            "log-level.x",
            "log_level",
            r#"{"type":"log_level","value":"VERBOSE"}"#,
        ),
    )]);
    assert!(c.should_log("log-level.x", LogLevel::Trace, None));
}

#[test]
fn bound_client_should_log_path_merges_the_bound_context() {
    let (_d, c) = logger_client(true);
    let bound = c.with_context(Contexts::new().with("user", [("tier", "debug")]));
    assert!(bound.should_log_path("other", LogLevel::Debug));
    assert!(!c.should_log_path("other", LogLevel::Debug, None));
    // The logger path still wins its own rule.
    assert!(!bound.should_log_path("com.example.Noisy", LogLevel::Warn));
    assert!(bound.should_log("log-level.app", LogLevel::Debug));
}

// --- bound client and context tiers ------------------------------------------

#[test]
fn bound_contexts_chain_and_per_call_wins() {
    let d = r#"{"id":"1","key":"t","type":"config","valueType":"string","default":{"rules":[
        {"criteria":[{"propertyName":"user.plan","operator":"PROP_IS_ONE_OF","valueToMatch":{"type":"string_list","value":["pro"]}},{"propertyName":"team.key","operator":"PROP_IS_ONE_OF","valueToMatch":{"type":"string_list","value":["t1"]}}],"value":{"type":"string","value":"pro-t1"}},
        {"criteria":[{"propertyName":"user.plan","operator":"PROP_IS_ONE_OF","valueToMatch":{"type":"string_list","value":["pro"]}}],"value":{"type":"string","value":"pro"}},
        {"criteria":[{"propertyName":"app.key","operator":"PROP_IS_ONE_OF","valueToMatch":{"type":"string_list","value":["api"]}}],"value":{"type":"string","value":"global"}}]}}"#;
    let (_d, c) = client_with_builder(
        &[("t", d.to_owned())],
        builder().global_context(Contexts::new().with("app", [("key", "api")])),
    );
    assert_eq!(c.get_string_or("t", None, "none"), "global");
    let user = c.with_context(Contexts::new().with("user", [("plan", "pro")]));
    assert_eq!(user.get_string_or("t", "none"), "pro");
    let team = user.with_context(Contexts::new().with("team", [("key", "t1")]));
    assert_eq!(team.get_string("t"), Ok(Some("pro-t1".to_owned())));
    assert_eq!(team.evaluate_details("t").variant(), "targeting:0");
    // A newer tier replaces the whole named context.
    let free = Contexts::new().with("user", [("plan", "free")]);
    assert_eq!(c.get_string_or("t", Some(&free), "none"), "global");
    assert_eq!(user.with_context(free).get_string_or("t", "none"), "global");
    assert!(!team.is_enabled("t"));
}

//! Ported from sdk-go `config_test.go`, the decode-level rows of
//! `envelope_bad_entry_test.go` and `envelope_validation_test.go`, plus the
//! per-type decode table in plan section 6.6.
//!
//! The rows of those Go files that need an HTTP server or an SSE stream
//! (refresh, hedge failover, ETag pinning, SSE event dispatch) are ported
//! with the transport in milestones 8 and 9a; the decode and validate rules
//! they rely on are pinned here.

use super::*;
use crate::testlog;

fn value(s: &str) -> StoredValue {
    decode_stored_value(s).unwrap_or_else(|e| panic!("{s}: {e}"))
}

fn data(s: &str) -> Option<ValueData> {
    value(s).data
}

// --- config_test.go -------------------------------------------------------

#[test]
fn value_unmarshal_bool() {
    let v = value(r#"{"type":"bool","value":true}"#);
    assert_eq!(v.value_type, ValueType::Bool);
    assert_eq!(v.data, Some(ValueData::Bool(true)));
}

#[test]
fn value_unmarshal_int() {
    assert_eq!(
        data(r#"{"type":"int","value":42}"#),
        Some(ValueData::Int(42))
    );
}

#[test]
fn value_unmarshal_int_from_string() {
    assert_eq!(
        data(r#"{"type":"int","value":"99"}"#),
        Some(ValueData::Int(99))
    );
}

#[test]
fn value_unmarshal_double() {
    assert_eq!(
        data(r#"{"type":"double","value":2.75}"#),
        Some(ValueData::Double(2.75))
    );
}

#[test]
fn value_unmarshal_string() {
    assert_eq!(
        data(r#"{"type":"string","value":"hello"}"#),
        Some(ValueData::String("hello".into()))
    );
}

#[test]
fn value_unmarshal_json_object() {
    let v = value(r#"{"type":"json","value":{"a":1,"b":"c"}}"#);
    assert_eq!(v.value_type, ValueType::Json);
    assert_eq!(
        v.data,
        Some(ValueData::Json(serde_json::json!({"a": 1, "b": "c"})))
    );
}

#[test]
fn value_unmarshal_json_array() {
    assert_eq!(
        data(r#"{"type":"json","value":[1,2,3]}"#),
        Some(ValueData::Json(serde_json::json!([1, 2, 3])))
    );
}

/// Divergence from Go, pinned on purpose: Go decodes json values into
/// `interface{}`, where every number becomes float64, so 2^53+1 loses
/// precision and `1.0` re-encodes as `1`. Rust keeps serde_json's exact
/// numbers so `serde_json::from_value::<T>(get_json_or(..))` (plan section
/// 5.3, D15) works for integer fields; a float64 `30.0` would not
/// deserialize into a `u32`. Go `%v` formatting (D12) converts to f64 at
/// format time instead.
#[test]
fn value_unmarshal_json_numbers_stay_exact() {
    let Some(ValueData::Json(v)) =
        data(r#"{"type":"json","value":{"big":9007199254740993,"neg":-5,"whole":1.0,"n":30}}"#)
    else {
        panic!("not json");
    };
    assert_eq!(v["big"].as_u64(), Some(9_007_199_254_740_993));
    assert_eq!(v["neg"].as_i64(), Some(-5));
    assert!(v["whole"].is_f64(), "{v}");
    assert_eq!(v["whole"].as_f64(), Some(1.0));
    assert_eq!(v["n"].as_u64(), Some(30));
}

#[test]
fn value_unmarshal_json_rejects_string() {
    assert!(decode_stored_value(r#"{"type":"json","value":"{\"a\":1}"}"#).is_err());
}

#[test]
fn value_unmarshal_string_list() {
    assert_eq!(
        data(r#"{"type":"string_list","value":["a","b","c"]}"#),
        Some(ValueData::StringList(vec![
            "a".into(),
            "b".into(),
            "c".into()
        ]))
    );
}

#[test]
fn value_unmarshal_weighted_values() {
    let d = data(
        r#"{"type":"weighted_values","value":{"weightedValues":[{"weight":90,"value":{"type":"string","value":"control"}},{"weight":10,"value":{"type":"string","value":"experiment"}}],"hashByPropertyName":"user.key"}}"#,
    );
    let Some(ValueData::WeightedValues(wv)) = d else {
        panic!("expected weighted values, got {d:?}");
    };
    assert_eq!(wv.weighted_values.len(), 2);
    assert_eq!(wv.weighted_values[0].weight, 90);
    assert_eq!(
        wv.weighted_values[1].value.data,
        Some(ValueData::String("experiment".into()))
    );
    assert_eq!(wv.hash_by_property_name, "user.key");
}

#[test]
fn value_unmarshal_confidential() {
    assert!(value(r#"{"type":"string","value":"secret","confidential":true}"#).confidential);
}

/// A value member this SDK does not know (such as the retired decryptWith,
/// of any JSON type) is ignored like any other unknown field.
#[test]
fn value_unmarshal_ignores_unknown_fields() {
    for raw in [
        r#"{"type":"string","value":"v","decryptWith":"key-123"}"#,
        r#"{"type":"string","value":"v","decryptWith":42}"#,
        r#"{"type":"string","value":"v","somethingNew":{"a":1}}"#,
    ] {
        let v = value(raw);
        assert_eq!(v.value_type, ValueType::String, "{raw}");
        assert_eq!(v.data, Some(ValueData::String("v".into())), "{raw}");
    }
}

#[test]
fn value_unmarshal_provided() {
    let v = value(r#"{"type":"provided","value":{"source":"ENV_VAR","lookup":"MY_SECRET"}}"#);
    assert_eq!(v.value_type, ValueType::Provided);
    assert_eq!(
        v.data,
        Some(ValueData::Provided(ProvidedData {
            source: "ENV_VAR".into(),
            lookup: "MY_SECRET".into(),
        }))
    );
}

#[test]
fn value_unmarshal_schema() {
    let v = value(r#"{"type":"schema","value":{"schemaType":"ZOD","schema":"z.string()"}}"#);
    assert_eq!(v.value_type, ValueType::Schema);
    assert_eq!(
        v.data,
        Some(ValueData::Schema(SchemaData {
            schema_type: "ZOD".into(),
            schema: "z.string()".into(),
        }))
    );
}

#[test]
fn config_envelope_unmarshal() {
    let raw = r#"{
        "configs": [
            {
                "id": "cfg-1",
                "key": "feature.enabled",
                "type": "feature_flag",
                "valueType": "bool",
                "sendToClientSdk": false,
                "default": {
                    "rules": [
                        {
                            "criteria": [],
                            "value": {"type": "bool", "value": true}
                        }
                    ]
                }
            }
        ],
        "meta": {
            "version": "v42",
            "environment": "production",
            "workspaceId": "ws-1"
        }
    }"#;
    let env = decode_envelope(raw.as_bytes()).unwrap();
    assert_eq!(env.configs.len(), 1);
    let cfg = &env.configs[0];
    assert_eq!(cfg.key, "feature.enabled");
    assert_eq!(cfg.config_type, ConfigType::FeatureFlag);
    assert_eq!(cfg.default.rules[0].value.data, Some(ValueData::Bool(true)));
    assert_eq!(env.meta.version, "v42");
    assert_eq!(env.meta.workspace_id, "ws-1");
    assert_eq!(env.meta.generation, 0, "a missing generation decodes to 0");
    assert!(env.validate().is_ok());
}

// --- Per-type decode table (plan section 6.6, config.go:140-245) ----------

/// (valueType, raw value JSON, expected). `None` means the entry fails.
#[test]
fn per_type_decode_table() {
    use ValueData as D;
    let s = |x: &str| D::String(x.into());
    let u = |x: &str| D::Unparsed(x.into());
    let rows: Vec<(&str, &str, Option<Option<ValueData>>)> = vec![
        // null or missing value: no value, for any type.
        ("int", "null", Some(None)),
        ("json", "null", Some(None)),
        ("bogus", "null", Some(None)),
        // int from a string.
        ("int", r#""42""#, Some(Some(D::Int(42)))),
        ("int", r#""-7""#, Some(Some(D::Int(-7)))),
        ("int", r#""+7""#, Some(Some(D::Int(7)))),
        ("int", r#""12a""#, Some(Some(u("12a")))),
        ("int", r#""""#, Some(Some(u("")))),
        ("int", r#"" 1""#, Some(Some(u(" 1")))),
        ("int", r#""1_000""#, Some(Some(u("1_000")))),
        (
            "int",
            r#""9223372036854775808""#,
            Some(Some(u("9223372036854775808"))),
        ),
        // int from a number: json.Number then Int64().
        ("int", "42", Some(Some(D::Int(42)))),
        ("int", "-0", Some(Some(D::Int(0)))),
        ("int", "-9223372036854775808", Some(Some(D::Int(i64::MIN)))),
        ("int", "12.0", Some(Some(u("12.0")))),
        ("int", "1e3", Some(Some(u("1e3")))),
        (
            "int",
            "9223372036854775808",
            Some(Some(u("9223372036854775808"))),
        ),
        // int from anything else: the entry fails.
        ("int", "true", None),
        ("int", "{}", None),
        ("int", "[1]", None),
        // double from a number.
        ("double", "1.5", Some(Some(D::Double(1.5)))),
        ("double", "3", Some(Some(D::Double(3.0)))),
        ("double", "-0", Some(Some(D::Double(-0.0)))),
        ("double", "1e-400", Some(Some(D::Double(0.0)))),
        // Go's json.Unmarshal into float64 fails on overflow, then the
        // string attempt fails too: the entry fails.
        ("double", "1e400", None),
        // double from a string: Go ParseFloat; failures kept raw.
        ("double", r#""2.5""#, Some(Some(D::Double(2.5)))),
        ("double", r#""0x1p-2""#, Some(Some(D::Double(0.25)))),
        ("double", r#""1_000.5""#, Some(Some(D::Double(1000.5)))),
        ("double", r#""inf""#, Some(Some(D::Double(f64::INFINITY)))),
        ("double", r#""abc""#, Some(Some(u("abc")))),
        ("double", r#""1e400""#, Some(Some(u("1e400")))),
        ("double", r#""+nan""#, Some(Some(u("+nan")))),
        // double from anything else.
        ("double", "false", None),
        ("double", "{}", None),
        // bool.
        ("bool", "false", Some(Some(D::Bool(false)))),
        ("bool", r#""true""#, None),
        ("bool", "1", None),
        // string, log_level, duration: a JSON string only.
        ("string", r#""aé\n""#, Some(Some(s("a\u{e9}\n")))),
        ("log_level", r#""DEBUG""#, Some(Some(s("DEBUG")))),
        ("duration", r#""PT1.5S""#, Some(Some(s("PT1.5S")))),
        (
            "duration",
            r#""not-a-duration""#,
            Some(Some(s("not-a-duration"))),
        ),
        ("string", "1", None),
        ("log_level", "{}", None),
        ("duration", "60", None),
        // json: anything but a JSON string.
        (
            "json",
            r#"{"a":[1,"x",null]}"#,
            Some(Some(D::Json(serde_json::json!({"a":[1,"x",null]})))),
        ),
        ("json", "7", Some(Some(D::Json(serde_json::json!(7))))),
        ("json", "true", Some(Some(D::Json(serde_json::json!(true))))),
        ("json", r#""{}""#, None),
        // string_list: strings only; a null element is "" as in Go.
        (
            "string_list",
            r#"["a",null,"b"]"#,
            Some(Some(D::StringList(vec![
                "a".into(),
                String::new(),
                "b".into(),
            ]))),
        ),
        ("string_list", "[]", Some(Some(D::StringList(vec![])))),
        ("string_list", "[1]", None),
        ("string_list", r#""a""#, None),
        ("string_list", "{}", None),
        // provided, schema, weighted_values: JSON objects only.
        (
            "provided",
            r#"{"source":"ENV_VAR"}"#,
            Some(Some(D::Provided(ProvidedData {
                source: "ENV_VAR".into(),
                lookup: String::new(),
            }))),
        ),
        ("provided", r#"["ENV_VAR","X"]"#, None),
        ("provided", r#""ENV_VAR""#, None),
        ("schema", "[]", None),
        ("weighted_values", "[]", None),
        (
            "weighted_values",
            r#"{"weightedValues":[{"weight":1.5}]}"#,
            None,
        ),
        (
            "weighted_values",
            r#"{"weightedValues":[{"weight":1,"value":{"type":"json","value":"x"}}]}"#,
            None,
        ),
        (
            "weighted_values",
            r#"{"weightedValues":null}"#,
            Some(Some(D::WeightedValues(WeightedValuesData::default()))),
        ),
        // Unknown types keep any JSON, strings included.
        (
            "bogus",
            r#""text""#,
            Some(Some(D::Other(serde_json::json!("text")))),
        ),
        (
            "",
            r#"{"x":1}"#,
            Some(Some(D::Other(serde_json::json!({"x":1})))),
        ),
    ];
    let mut failures = Vec::new();
    for (vt, raw, want) in rows {
        let doc = format!(r#"{{"type":"{vt}","value":{raw}}}"#);
        let got = decode_stored_value(&doc).ok().map(|v| v.data);
        // f64 -0.0 == 0.0, so compare doubles by bits.
        let same = match (&got, &want) {
            (Some(Some(D::Double(a))), Some(Some(D::Double(b)))) => a.to_bits() == b.to_bits(),
            _ => got == want,
        };
        if !same {
            failures.push(format!("{vt} {raw}: want {want:?}, got {got:?}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn missing_value_member_is_no_value() {
    let v = value(r#"{"type":"int"}"#);
    assert_eq!(v.value_type, ValueType::Int);
    assert_eq!(v.data, None);
}

#[test]
fn value_must_be_an_object() {
    assert!(decode_stored_value(r#"["int",1]"#).is_err());
    assert!(decode_stored_value(r#""x""#).is_err());
    assert_eq!(value("null"), StoredValue::default());
}

#[test]
fn decode_errors_never_quote_the_value() {
    for doc in [
        r#"{"type":"bool","value":"hunter2-secret"}"#,
        r#"{"type":"string_list","value":["ok", 1, "hunter2-secret"]}"#,
        r#"{"type":"json","value":"hunter2-secret"}"#,
        r#"{"type":"double","value":{"hunter2-secret":1}}"#,
    ] {
        let env = format!(
            r#"{{"configs":[{{"key":"k","valueType":"x","default":{{"rules":[{{"value":{doc}}}]}}}}],"meta":{{"version":"v"}}}}"#
        );
        let err = decode_envelope(env.as_bytes()).unwrap_err();
        assert!(!err.to_string().contains("hunter2"), "{doc}: {err}");
    }
}

// --- envelope_bad_entry_test.go ------------------------------------------

const GOOD_FLAG: &str = r#"{"key":"good.flag","type":"feature_flag","valueType":"bool","default":{"rules":[{"criteria":[{"operator":"ALWAYS_TRUE"}],"value":{"type":"bool","value":true}}]}}"#;

/// A json config stored in the legacy stringified form.
const BAD_JSON_CONFIG: &str = r#"{"key":"bad.json","type":"config","valueType":"json","default":{"rules":[{"criteria":[{"operator":"ALWAYS_TRUE"}],"value":{"type":"json","value":"{\"a\":1}"}}]}}"#;

fn envelope_json(configs: &[&str]) -> String {
    format!(
        r#"{{"configs":[{}],"meta":{{"version":"gen-1","environment":"Production","generation":1}}}}"#,
        configs.join(",")
    )
}

#[test]
fn bad_config_entry_is_skipped_with_a_warn_naming_the_key() {
    let body = envelope_json(&[GOOD_FLAG, BAD_JSON_CONFIG]);
    let (env, lines) = testlog::capture(|| decode_envelope(body.as_bytes()));
    let env = env.unwrap();
    assert_eq!(env.configs.len(), 1);
    assert_eq!(env.configs[0].key, "good.flag");
    assert_eq!(env.meta.generation, 1);

    let warns: Vec<_> = lines
        .iter()
        .filter(|l| l.level == log::Level::Warn && l.target == "quonfig")
        .collect();
    assert_eq!(warns.len(), 1, "{lines:?}");
    let msg = &warns[0].message;
    assert!(msg.contains("bad.json"), "{msg}");
    assert!(msg.contains("json"), "{msg}");
    assert!(msg.contains("gen-1"), "{msg}");
    assert!(
        msg.contains("skipping config that failed to decode"),
        "{msg}"
    );
}

/// If every entry fails, the envelope is rejected rather than installed as
/// an empty workspace (which would wipe every key).
#[test]
fn all_config_entries_bad_rejects_envelope() {
    let body = envelope_json(&[BAD_JSON_CONFIG, BAD_JSON_CONFIG]);
    let (res, _) = testlog::capture(|| decode_envelope(body.as_bytes()));
    assert!(res.is_err());
}

/// A stored int that does not parse installs (the getter reports
/// UnableToCoerce, milestone 4); nothing about it may print the raw value.
#[test]
fn malformed_int_installs_and_never_leaks_value() {
    for confidential in [r#","confidential":true"#, ""] {
        let bad = format!(
            r#"{{"key":"db.port","type":"config","valueType":"int","default":{{"rules":[{{"criteria":[{{"operator":"ALWAYS_TRUE"}}],"value":{{"type":"int","value":"hunter2-secret"{confidential}}}}}]}}}}"#
        );
        let body = envelope_json(&[GOOD_FLAG, &bad]);
        let (env, lines) = testlog::capture(|| decode_envelope(body.as_bytes()));
        let env = env.unwrap();
        assert_eq!(env.configs.len(), 2);
        assert_eq!(
            env.configs[1].default.rules[0].value.data,
            Some(ValueData::Unparsed("hunter2-secret".into()))
        );
        assert!(
            lines.iter().all(|l| !l.message.contains("hunter2")),
            "{lines:?}"
        );
    }
}

#[test]
fn bad_entry_warn_names_key_and_value_type_only() {
    let bad = r#"{"key":"db.flag","type":"config","valueType":"bool","default":{"rules":[{"value":{"type":"bool","value":"hunter2-secret"}}]}}"#;
    let body = envelope_json(&[GOOD_FLAG, bad]);
    let (_, lines) = testlog::capture(|| decode_envelope(body.as_bytes()));
    let warn = lines
        .iter()
        .find(|l| l.level == log::Level::Warn)
        .expect("a WARN for the bad entry");
    assert!(warn.message.contains("db.flag"), "{}", warn.message);
    assert!(warn.message.contains("bool"), "{}", warn.message);
    assert!(!warn.message.contains("hunter2"), "{}", warn.message);
}

#[test]
fn bad_entry_with_a_non_string_key_still_warns() {
    let bad = r#"{"key":7,"valueType":"bool"}"#;
    let body = envelope_json(&[GOOD_FLAG, bad]);
    let (env, lines) = testlog::capture(|| decode_envelope(body.as_bytes()));
    assert_eq!(env.unwrap().configs.len(), 1);
    assert_eq!(
        lines.iter().filter(|l| l.level == log::Level::Warn).count(),
        1
    );
}

#[test]
fn duplicate_config_keys_all_decode() {
    // Last-wins is applied by the store at install, not by the decode.
    let a = GOOD_FLAG;
    let b = GOOD_FLAG.replace("true}}", "false}}");
    let env = decode_envelope(envelope_json(&[a, &b]).as_bytes()).unwrap();
    assert_eq!(env.configs.len(), 2);
}

#[test]
fn a_null_entry_decodes_to_an_empty_config_like_go() {
    let env = decode_envelope(envelope_json(&[GOOD_FLAG, "null"]).as_bytes()).unwrap();
    assert_eq!(env.configs.len(), 2);
    assert_eq!(env.configs[1], ConfigResponse::default());
}

#[test]
fn unknown_config_types_are_stored() {
    let other = r#"{"key":"x","type":"brand_new_kind","valueType":"mystery","default":{"rules":[{"value":{"type":"mystery","value":[1]}}]}}"#;
    let env = decode_envelope(envelope_json(&[other]).as_bytes()).unwrap();
    assert_eq!(
        env.configs[0].config_type,
        ConfigType::Other("brand_new_kind".into())
    );
    assert_eq!(
        env.configs[0].value_type,
        ValueType::Other("mystery".into())
    );
}

#[test]
fn decrypt_with_is_ignored_on_the_wire() {
    let cfg = r#"{"key":"s","type":"config","valueType":"string","default":{"rules":[{"value":{"type":"string","value":"v","decryptWith":"k"}}]}}"#;
    let env = decode_envelope(envelope_json(&[cfg]).as_bytes()).unwrap();
    assert_eq!(
        env.configs[0].default.rules[0].value.data,
        Some(ValueData::String("v".into()))
    );
}

#[test]
fn environment_rules_decode() {
    let cfg = r#"{"key":"f","type":"feature_flag","valueType":"bool","default":{"rules":[]},"environment":{"id":"Production","rules":[{"criteria":[{"propertyName":"user.key","operator":"PROP_IS_ONE_OF","valueToMatch":{"type":"string_list","value":["a"]}}],"value":{"type":"bool","value":true}}]}}"#;
    let env = decode_envelope(envelope_json(&[cfg]).as_bytes()).unwrap();
    let e = env.configs[0].environment.as_ref().unwrap();
    assert_eq!(e.id, "Production");
    let c = &e.rules[0].criteria[0];
    assert_eq!(c.property_name, "user.key");
    assert_eq!(c.operator, "PROP_IS_ONE_OF");
    assert_eq!(
        c.value_to_match.as_ref().unwrap().data,
        Some(ValueData::StringList(vec!["a".into()]))
    );
}

// --- envelope_validation_test.go (decode-level rows) ---------------------

/// A 200 or SSE event whose body is not a config envelope must never
/// install (qfg-9dxb.3).
#[test]
fn non_envelope_bodies_fail_validation() {
    for body in [
        "{}",
        r#"{"error":"upstream maintenance"}"#,
        r#"{"meta":{}}"#,
        r#"{"configs":[]}"#,
        r#"{"configs":[],"meta":{"environment":"Production"}}"#,
        "null",
    ] {
        let env = decode_envelope(body.as_bytes())
            .unwrap_or_else(|e| panic!("{body} should decode: {e}"));
        let err = env.validate().unwrap_err();
        assert!(
            err.to_string().contains("not a config envelope"),
            "{body}: {err}"
        );
    }
}

#[test]
fn non_object_bodies_do_not_decode() {
    for body in [
        "[]",
        r#""x""#,
        "7",
        "",
        "{",
        r#"{"configs":{}}"#,
        r#"{"meta":[]}"#,
    ] {
        assert!(decode_envelope(body.as_bytes()).is_err(), "{body}");
    }
}

#[test]
fn valid_envelope_passes_validation() {
    let body =
        r#"{"configs":[],"meta":{"version":"v9","environment":"Production","generation":9}}"#;
    let env = decode_envelope(body.as_bytes()).unwrap();
    env.validate().unwrap();
    assert_eq!(env.meta.version, "v9");
    assert_eq!(env.meta.generation, 9);
}

/// qfg-serve style: version and environment but no generation. Valid; the
/// generation guard (milestone 8) decides whether it installs.
#[test]
fn unversioned_payload_is_valid_with_generation_zero() {
    let body = r#"{"configs":[],"meta":{"version":"local-abc123","environment":"development"}}"#;
    let env = decode_envelope(body.as_bytes()).unwrap();
    env.validate().unwrap();
    assert_eq!(env.meta.generation, 0);
}

#[test]
fn a_non_integer_generation_rejects_the_envelope() {
    for g in ["7.0", r#""7""#, "1e3", "9223372036854775808"] {
        let body = format!(r#"{{"configs":[],"meta":{{"version":"v","generation":{g}}}}}"#);
        assert!(decode_envelope(body.as_bytes()).is_err(), "{g}");
    }
}

#[test]
fn trailing_data_is_rejected() {
    let body = r#"{"configs":[],"meta":{"version":"v"}} {}"#;
    assert!(decode_envelope(body.as_bytes()).is_err());
}

#[test]
fn feature_flags_always_go_to_client_sdks() {
    assert!(effective_send_to_client_sdk(
        &ConfigType::FeatureFlag,
        false
    ));
    assert!(!effective_send_to_client_sdk(&ConfigType::Config, false));
    assert!(effective_send_to_client_sdk(&ConfigType::Config, true));
}

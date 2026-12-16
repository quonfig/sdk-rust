//! Evaluator tests: ports of `sdk-go/evalcore/evaluator_test.go` (the
//! non-segment, non-weighted cases) and golden-corpus rows with null and
//! list context values.

use super::*;
use crate::config::ValueData;
use crate::context::ContextValue;

/// Decodes a workspace config document (with an `environments` list) the
/// way a delivered config arrives: only the block for `env_id` is kept.
fn workspace_config(doc: &str, env_id: &str) -> Compiled {
    let mut v: serde_json::Value = serde_json::from_str(doc).unwrap();
    let envs = v
        .as_object_mut()
        .unwrap()
        .remove("environments")
        .unwrap_or_default();
    if let Some(env) = envs
        .as_array()
        .into_iter()
        .flatten()
        .find(|e| e["id"] == env_id)
    {
        v["environment"] = env.clone();
    }
    let cfg: ConfigResponse = serde_json::from_value(v).unwrap();
    Compiled::new(cfg, env_id)
}

/// A config with `criteria` on its first rule (value true) and an
/// `ALWAYS_TRUE` fallback (value false), as the Go operator tests build.
fn flag(criteria: serde_json::Value) -> Compiled {
    let doc = serde_json::json!({
        "key": "test", "type": "feature_flag", "valueType": "bool",
        "default": {"rules": [
            {"criteria": criteria, "value": {"type": "bool", "value": true}},
            {"criteria": [{"operator": "ALWAYS_TRUE"}], "value": {"type": "bool", "value": false}}
        ]}
    });
    Compiled::new(serde_json::from_value(doc).unwrap(), "")
}

fn criterion(property: &str, operator: &str, value: serde_json::Value) -> serde_json::Value {
    serde_json::json!([{"propertyName": property, "operator": operator, "valueToMatch": value}])
}

fn bool_of(m: Option<EvalMatch<'_>>) -> bool {
    match m.map(|m| &m.value.data) {
        Some(Some(ValueData::Bool(b))) => *b,
        other => panic!("expected a bool match, got {other:?}"),
    }
}

fn string_of(m: Option<EvalMatch<'_>>) -> String {
    match m.map(|m| &m.value.data) {
        Some(Some(ValueData::String(s))) => s.clone(),
        other => panic!("expected a string match, got {other:?}"),
    }
}

fn ctx<V: Into<ContextValue>>(
    name: &str,
    props: impl IntoIterator<Item = (&'static str, V)>,
) -> Contexts {
    Contexts::new().with(name, props)
}

#[test]
fn always_true() {
    let cfg = workspace_config(include_str!("testdata/test-flag-1.json"), "");
    let m = cfg.evaluate(&[]).unwrap();
    assert_eq!(m.value.value_type, ValueType::Bool);
    assert!(!bool_of(Some(m)));
}

#[test]
fn environment_specific_rules_win_and_others_fall_back() {
    let doc = include_str!("testdata/feature.new-ui.json");
    assert!(bool_of(workspace_config(doc, "Production").evaluate(&[])));
    assert!(!bool_of(workspace_config(doc, "").evaluate(&[])));
    assert!(!bool_of(
        workspace_config(doc, "SomeOtherEnv").evaluate(&[])
    ));
}

#[test]
fn multiple_environments() {
    let doc = include_str!("testdata/flag-with-variant.json");
    assert_eq!(
        string_of(workspace_config(doc, "Production").evaluate(&[])),
        "a"
    );
    assert_eq!(
        string_of(workspace_config(doc, "Staging2").evaluate(&[])),
        "other"
    );
    assert_eq!(string_of(workspace_config(doc, "").evaluate(&[])), "a");
}

#[test]
fn an_environment_block_for_another_environment_is_ignored() {
    // A config whose delivered block names another environment (Go's
    // FindEnvironment matches by id) evaluates only its default rules.
    let mut v: serde_json::Value =
        serde_json::from_str(include_str!("testdata/feature.new-ui.json")).unwrap();
    let env = v["environments"][0].clone();
    v.as_object_mut().unwrap().remove("environments");
    v["environment"] = env;
    let cfg: ConfigResponse = serde_json::from_value(v).unwrap();
    assert!(!bool_of(Compiled::new(cfg, "Staging").evaluate(&[])));
}

#[test]
fn string_config() {
    let cfg = workspace_config(include_str!("testdata/test-config.json"), "");
    assert_eq!(string_of(cfg.evaluate(&[])), "test-value");
}

#[test]
fn prop_is_one_of() {
    let cfg = workspace_config(include_str!("testdata/ben-test-1.json"), "");
    let ben = ctx("identity", [("id", "ben")]);
    let m = cfg.evaluate(&[&ben]).unwrap();
    assert!(!bool_of(Some(m)));
    assert_eq!(m.rule_index, 0);

    let alice = ctx("identity", [("id", "alice")]);
    let m = cfg.evaluate(&[&alice]).unwrap();
    assert!(bool_of(Some(m)));
    assert_eq!(m.rule_index, 1);

    assert!(bool_of(cfg.evaluate(&[])));

    let prod = workspace_config(include_str!("testdata/ben-test-1.json"), "Production");
    assert!(bool_of(prod.evaluate(&[&ben])));
}

#[test]
fn string_prefix_suffix_and_contains_operators() {
    let starts = flag(criterion(
        "user.email",
        "PROP_STARTS_WITH_ONE_OF",
        serde_json::json!({"type": "string_list", "value": ["admin@", "root@"]}),
    ));
    assert!(bool_of(
        starts.evaluate(&[&ctx("user", [("email", "admin@example.com")])])
    ));
    assert!(!bool_of(
        starts.evaluate(&[&ctx("user", [("email", "user@example.com")])])
    ));

    let ends = flag(criterion(
        "user.email",
        "PROP_ENDS_WITH_ONE_OF",
        serde_json::json!({"type": "string_list", "value": ["@company.com", "@corp.com"]}),
    ));
    assert!(bool_of(
        ends.evaluate(&[&ctx("user", [("email", "alice@company.com")])])
    ));
    assert!(!bool_of(
        ends.evaluate(&[&ctx("user", [("email", "alice@gmail.com")])])
    ));

    let contains = flag(criterion(
        "user.name",
        "PROP_CONTAINS_ONE_OF",
        serde_json::json!({"type": "string_list", "value": ["admin", "root"]}),
    ));
    assert!(bool_of(
        contains.evaluate(&[&ctx("user", [("name", "superadmin")])])
    ));
    assert!(!bool_of(
        contains.evaluate(&[&ctx("user", [("name", "regular-user")])])
    ));
}

#[test]
fn prop_matches_and_does_not_match() {
    let m = flag(criterion(
        "user.email",
        "PROP_MATCHES",
        serde_json::json!({"type": "string", "value": r"^[a-z]+@example\.com$"}),
    ));
    assert!(bool_of(
        m.evaluate(&[&ctx("user", [("email", "alice@example.com")])])
    ));
    assert!(!bool_of(
        m.evaluate(&[&ctx("user", [("email", "ALICE@example.com")])])
    ));

    let n = flag(criterion(
        "user.email",
        "PROP_DOES_NOT_MATCH",
        serde_json::json!({"type": "string", "value": r".*@spam\.com$"}),
    ));
    assert!(bool_of(
        n.evaluate(&[&ctx("user", [("email", "alice@example.com")])])
    ));
    assert!(!bool_of(
        n.evaluate(&[&ctx("user", [("email", "spammer@spam.com")])])
    ));

    // An invalid pattern is false for both operators.
    for op in ["PROP_MATCHES", "PROP_DOES_NOT_MATCH"] {
        let bad = flag(criterion(
            "user.email",
            op,
            serde_json::json!({"type": "string", "value": "("}),
        ));
        assert!(
            !bool_of(bad.evaluate(&[&ctx("user", [("email", "(")])])),
            "{op}"
        );
    }
}

#[test]
fn numeric_comparisons() {
    let age18 = serde_json::json!({"type": "int", "value": 18});
    let cases: &[(&str, ContextValue, bool)] = &[
        ("PROP_GREATER_THAN", 20i64.into(), true),
        ("PROP_GREATER_THAN", 18i64.into(), false),
        ("PROP_GREATER_THAN", 10i64.into(), false),
        ("PROP_GREATER_THAN_OR_EQUAL", 18i64.into(), true),
        ("PROP_GREATER_THAN_OR_EQUAL", 17i64.into(), false),
        ("PROP_LESS_THAN", 10i64.into(), true),
        ("PROP_LESS_THAN", 18i64.into(), false),
        ("PROP_LESS_THAN", 20i64.into(), false),
        ("PROP_LESS_THAN_OR_EQUAL", 18i64.into(), true),
        ("PROP_LESS_THAN_OR_EQUAL", 19i64.into(), false),
        ("PROP_GREATER_THAN", 18.5.into(), true),
        ("PROP_LESS_THAN", 17.5.into(), true),
        // Strings are not numbers here (Go IsNumber), even numeric ones.
        ("PROP_GREATER_THAN", "20".into(), false),
    ];
    for (op, age, want) in cases {
        let cfg = flag(criterion("user.age", op, age18.clone()));
        let c = ctx("user", [("age", age.clone())]);
        assert_eq!(bool_of(cfg.evaluate(&[&c])), *want, "{op} age={age:?}");
    }
}

#[test]
fn in_int_range() {
    let cfg = flag(criterion(
        "user.age",
        "IN_INT_RANGE",
        serde_json::json!({"type": "int_range", "value": {"start": 18, "end": 65}}),
    ));
    let cases: &[(ContextValue, bool)] = &[
        (25i64.into(), true),
        (18i64.into(), true),
        (64i64.into(), true),
        (65i64.into(), false),
        (17i64.into(), false),
        (30.5.into(), true),
        // Go's ToFloat64 parses strings here.
        ("30".into(), true),
        ("x".into(), false),
        (ContextValue::Null, false),
    ];
    for (age, want) in cases {
        let c = ctx("user", [("age", age.clone())]);
        assert_eq!(bool_of(cfg.evaluate(&[&c])), *want, "age={age:?}");
    }
}

#[test]
fn hierarchical_match() {
    let cfg = flag(criterion(
        "user.team",
        "HIERARCHICAL_MATCH",
        serde_json::json!({"type": "string", "value": "engineering.backend"}),
    ));
    for (team, want) in [
        ("engineering.backend.api", true),
        ("engineering.backend", true),
        ("engineering.frontend", false),
        ("marketing", false),
    ] {
        assert_eq!(
            bool_of(cfg.evaluate(&[&ctx("user", [("team", team)])])),
            want,
            "{team}"
        );
    }
}

#[test]
fn semver_operators() {
    let cases = [
        ("PROP_SEMVER_GREATER_THAN", "1.0.0", "2.0.0", true),
        ("PROP_SEMVER_GREATER_THAN", "1.0.0", "1.0.0", false),
        ("PROP_SEMVER_GREATER_THAN", "1.0.0", "0.9.0", false),
        ("PROP_SEMVER_EQUAL", "1.2.3", "1.2.3", true),
        ("PROP_SEMVER_EQUAL", "1.2.3", "1.2.4", false),
        ("PROP_SEMVER_LESS_THAN", "2.0.0", "1.9.9", true),
        ("PROP_SEMVER_LESS_THAN", "2.0.0", "2.0.0", false),
        ("PROP_SEMVER_LESS_THAN", "2.0.0", "2.0.1", false),
        ("PROP_SEMVER_LESS_THAN", "1.0.0", "1.0.0-alpha", true),
        ("PROP_SEMVER_GREATER_THAN", "1.0.0-alpha", "1.0.0", true),
        ("PROP_SEMVER_EQUAL", "2", "2.0.0", true),
        ("PROP_SEMVER_EQUAL", "2.0.0", "v2.0.0", false),
    ];
    for (op, target, version, want) in cases {
        let cfg = flag(criterion(
            "device.version",
            op,
            serde_json::json!({"type": "string", "value": target}),
        ));
        let c = ctx("device", [("version", version)]);
        assert_eq!(
            bool_of(cfg.evaluate(&[&c])),
            want,
            "{op} {target} vs {version}"
        );
    }
}

#[test]
fn prop_before_and_after() {
    let before = flag(criterion(
        "event.timestamp",
        "PROP_BEFORE",
        serde_json::json!({"type": "int", "value": 1_700_000_000_000i64}),
    ));
    let after = flag(criterion(
        "event.timestamp",
        "PROP_AFTER",
        serde_json::json!({"type": "int", "value": 1_700_000_000_000i64}),
    ));
    let early = ctx("event", [("timestamp", 1_699_999_999_000i64)]);
    let late = ctx("event", [("timestamp", 1_700_000_001_000i64)]);
    assert!(bool_of(before.evaluate(&[&early])));
    assert!(!bool_of(before.evaluate(&[&late])));
    assert!(!bool_of(after.evaluate(&[&early])));
    assert!(bool_of(after.evaluate(&[&late])));

    // RFC 3339 on either side, and a numeric string on the context side.
    let by_date = flag(criterion(
        "event.at",
        "PROP_BEFORE",
        serde_json::json!({"type": "string", "value": "2024-01-01T00:00:00Z"}),
    ));
    assert!(bool_of(
        by_date.evaluate(&[&ctx("event", [("at", "2023-12-31T23:59:59Z")])])
    ));
    assert!(bool_of(
        by_date.evaluate(&[&ctx("event", [("at", "1700000000000")])])
    ));
    assert!(!bool_of(
        by_date.evaluate(&[&ctx("event", [("at", "2024-01-01T00:00:01Z")])])
    ));
    assert!(!bool_of(
        by_date.evaluate(&[&ctx("event", [("at", "yesterday")])])
    ));
    assert!(!bool_of(by_date.evaluate(&[&ctx("event", [("at", true)])])));
}

#[test]
fn current_time_properties_read_the_clock_not_the_context() {
    for prop in CURRENT_TIME_PROPERTIES {
        let after_2020 = flag(criterion(
            prop,
            "PROP_AFTER",
            serde_json::json!({"type": "string", "value": "2020-01-01T00:00:00Z"}),
        ));
        let before_2999 = flag(criterion(
            prop,
            "PROP_BEFORE",
            serde_json::json!({"type": "string", "value": "2999-01-01T00:00:00Z"}),
        ));
        // A context value under the same name is ignored.
        let (context, key) = split_property(prop);
        let decoy = Contexts::new().with(context, [(key, 0i64)]);
        assert!(bool_of(after_2020.evaluate(&[])), "{prop}");
        assert!(bool_of(after_2020.evaluate(&[&decoy])), "{prop}");
        assert!(bool_of(before_2999.evaluate(&[&decoy])), "{prop}");
    }
}

#[test]
fn multiple_criteria_are_anded() {
    let cfg = flag(serde_json::json!([
        {"propertyName": "user.country", "operator": "PROP_IS_ONE_OF",
         "valueToMatch": {"type": "string_list", "value": ["US", "CA"]}},
        {"propertyName": "user.age", "operator": "PROP_GREATER_THAN_OR_EQUAL",
         "valueToMatch": {"type": "int", "value": 21}}
    ]));
    let user = |country: &str, age: i64| {
        Contexts::new().with(
            "user",
            [
                ("country", ContextValue::from(country)),
                ("age", age.into()),
            ],
        )
    };
    assert!(bool_of(cfg.evaluate(&[&user("US", 25)])));
    assert!(!bool_of(cfg.evaluate(&[&user("US", 18)])));
    assert!(!bool_of(cfg.evaluate(&[&user("UK", 25)])));
}

#[test]
fn negated_operators() {
    let cfg = flag(criterion(
        "user.email",
        "PROP_IS_NOT_ONE_OF",
        serde_json::json!({"type": "string_list", "value": ["blocked@evil.com"]}),
    ));
    assert!(bool_of(
        cfg.evaluate(&[&ctx("user", [("email", "good@example.com")])])
    ));
    assert!(!bool_of(
        cfg.evaluate(&[&ctx("user", [("email", "blocked@evil.com")])])
    ));
    assert!(
        bool_of(cfg.evaluate(&[])),
        "no context: the negated default"
    );
}

#[test]
fn is_present_and_is_not_present() {
    let present = flag(serde_json::json!([{"propertyName": "user.id", "operator": "IS_PRESENT"}]));
    let absent =
        flag(serde_json::json!([{"propertyName": "user.id", "operator": "IS_NOT_PRESENT"}]));
    let user = |v: ContextValue| ctx("user", [("id", v)]);
    let cases: &[(Contexts, bool)] = &[
        (user("abc".into()), true),
        (user("".into()), true),
        (user(0i64.into()), true),
        (user(0.0.into()), true),
        (user(false.into()), true),
        (user(ContextValue::Null), false),
        (ctx("user", [("name", "bob")]), false),
        (ctx("device", [("id", "x")]), false),
        (Contexts::new(), false),
    ];
    for (c, want) in cases {
        assert_eq!(bool_of(present.evaluate(&[c])), *want, "IS_PRESENT {c:?}");
        assert_eq!(
            bool_of(absent.evaluate(&[c])),
            !*want,
            "IS_NOT_PRESENT {c:?}"
        );
    }
}

#[test]
fn no_rules_match() {
    let doc = serde_json::json!({
        "key": "no-match", "type": "feature_flag", "valueType": "bool",
        "default": {"rules": [
            {"criteria": [{"operator": "NOT_SET"}], "value": {"type": "bool", "value": true}}
        ]}
    });
    let cfg = Compiled::new(serde_json::from_value(doc).unwrap(), "");
    assert!(cfg.evaluate(&[]).is_none());
}

#[test]
fn a_property_with_no_dot_reads_the_unnamed_context() {
    let cfg = flag(criterion(
        "domain",
        "PROP_IS_ONE_OF",
        serde_json::json!({"type": "string_list", "value": ["something.com"]}),
    ));
    let c = Contexts::new().with("", [("domain", "something.com")]);
    assert!(bool_of(cfg.evaluate(&[&c])));
    let other = Contexts::new().with("user", [("domain", "something.com")]);
    assert!(!bool_of(cfg.evaluate(&[&other])));
}

#[test]
fn reasons() {
    // No targeting rules and the first rule: STATIC.
    let cfg = workspace_config(include_str!("testdata/test-config.json"), "");
    assert_eq!(cfg.evaluate(&[]).unwrap().reason, EvalReason::Static);
    // A targeting config: TARGETING_MATCH, even on its fallback rule.
    let cfg = workspace_config(include_str!("testdata/ben-test-1.json"), "");
    assert_eq!(
        cfg.evaluate(&[]).unwrap().reason,
        EvalReason::TargetingMatch
    );
    // Go counts targeting in the environment block even when the block is
    // for another environment.
    let mut v: serde_json::Value =
        serde_json::from_str(include_str!("testdata/test-config.json")).unwrap();
    v["environment"] = serde_json::json!({"id": "Other", "rules": [
        {"criteria": [{"propertyName": "user.id", "operator": "PROP_IS_ONE_OF",
                       "valueToMatch": {"type": "string_list", "value": ["x"]}}],
         "value": {"type": "string", "value": "y"}}]});
    let cfg = Compiled::new(serde_json::from_value(v).unwrap(), "Production");
    assert!(cfg.has_targeting_rules);
    assert_eq!(
        cfg.evaluate(&[]).unwrap().reason,
        EvalReason::TargetingMatch
    );
}

#[test]
fn tiers_merge_by_named_context() {
    let cfg = flag(criterion(
        "user.isHuman",
        "PROP_IS_ONE_OF",
        serde_json::json!({"type": "string_list", "value": ["verified"]}),
    ));
    let verified = ctx("user", [("isHuman", "verified")]);
    let unknown = ctx("user", [("isHuman", "?")]);
    let other = ctx("device", [("os", "ios")]);
    assert!(bool_of(cfg.evaluate(&[&unknown, &verified])));
    assert!(!bool_of(cfg.evaluate(&[&verified, &unknown])));
    assert!(bool_of(cfg.evaluate(&[&verified, &other])));
    // A newer user context without the property hides the older one.
    let bare = ctx("user", [("name", "x")]);
    assert!(!bool_of(cfg.evaluate(&[&verified, &bare])));
}

/// Golden-corpus rows (ITD `corpus/golden-v1`, oracle sdk-go) whose
/// criteria read a null or a mixed-type list context value, on configs
/// that need no segments, weighted values, ENV_VAR or secrets. The rows
/// were selected from `cases.jsonl.gz`; durations hold the stored ISO
/// string whose millis the corpus expects. The workspace comes from ITD.
#[test]
fn golden_corpus_rows_with_null_and_list_values() {
    let dir = crate::testitd::itd_path(&["corpus", "golden-v1", "workspace"]);
    let load = crate::workspace::load_workspace_envelope(&dir, Some("production")).unwrap();
    let env_id = load.envelope.meta.environment.clone();
    let configs: std::collections::HashMap<String, Compiled> = load
        .envelope
        .configs
        .into_iter()
        .map(|c| (c.key.clone(), Compiled::new(c, &env_id)))
        .collect();

    let rows = include_str!("testdata/golden-v1-null-and-list-rows.jsonl");
    let mut checked = 0;
    for line in rows.lines() {
        let row: serde_json::Value = serde_json::from_str(line).unwrap();
        let id = row["id"].as_str().unwrap();
        let cfg = &configs[row["key"].as_str().unwrap()];
        let tiers: Vec<Contexts> = ["global", "block", "local"]
            .iter()
            .filter_map(|t| row["contexts"].get(*t))
            .map(contexts_from_json)
            .collect();
        let refs: Vec<&Contexts> = tiers.iter().collect();
        let got = cfg.evaluate(&refs);
        let expected = &row["expected"];
        if expected["found"] == false {
            assert!(got.is_none(), "{id}: expected no match, got {got:?}");
        } else {
            let got = got.unwrap_or_else(|| panic!("{id}: expected a match"));
            assert!(
                json_eq(&stored_json(got.value), &expected["value"]),
                "{id}: got {:?}, want {}",
                got.value,
                expected["value"]
            );
        }
        checked += 1;
    }
    assert!(checked >= 30, "only {checked} rows");
}

fn contexts_from_json(tier: &serde_json::Value) -> Contexts {
    let mut c = Contexts::new();
    for (name, props) in tier.as_object().unwrap() {
        let props: Vec<(String, ContextValue)> = props
            .as_object()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.clone(), context_value(v)))
            .collect();
        c = c.with(name.clone(), props);
    }
    c
}

/// The corpus reading of a JSON context value (README "Context values").
fn context_value(v: &serde_json::Value) -> ContextValue {
    match v {
        serde_json::Value::Null => ContextValue::Null,
        serde_json::Value::Bool(b) => ContextValue::Bool(*b),
        serde_json::Value::Number(n) => match n.as_i64() {
            Some(i) => ContextValue::Int(i),
            None => ContextValue::Double(n.as_f64().unwrap()),
        },
        serde_json::Value::String(s) => ContextValue::String(s.clone()),
        serde_json::Value::Array(items) => {
            ContextValue::List(items.iter().map(context_value).collect())
        }
        serde_json::Value::Object(_) => panic!("no object-valued context properties"),
    }
}

fn stored_json(v: &StoredValue) -> serde_json::Value {
    match &v.data {
        Some(ValueData::Bool(b)) => (*b).into(),
        Some(ValueData::Int(i)) => (*i).into(),
        Some(ValueData::Double(f)) => (*f).into(),
        Some(ValueData::String(s)) => s.clone().into(),
        Some(ValueData::StringList(l)) => l.clone().into(),
        Some(ValueData::Json(j)) => j.clone(),
        other => panic!("unexpected value {other:?}"),
    }
}

/// Structural JSON equality with numbers compared by value.
fn json_eq(a: &serde_json::Value, b: &serde_json::Value) -> bool {
    use serde_json::Value;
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

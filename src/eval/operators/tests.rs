//! Operator tests for Go's nil, list and type-conversion semantics (plan
//! section 5.5).

use super::*;
use crate::config::decode_stored_value;

fn value(json: &str) -> StoredValue {
    decode_stored_value(json).unwrap()
}

fn matcher(op: &str, json: Option<&str>) -> Matcher {
    let v = json.map(value);
    Matcher::new(op, v.as_ref())
}

fn no_segments(_: &str) -> Option<bool> {
    None
}

fn eval(m: &Matcher, cv: Option<ContextValue>) -> bool {
    m.matches(cv.as_ref(), no_segments)
}

fn list(items: Vec<ContextValue>) -> Option<ContextValue> {
    Some(ContextValue::List(items))
}

const ONE_OF_ABC: &str = r#"{"type":"string_list","value":["a","1","true",""]}"#;

#[test]
fn one_of_with_null_never_matches() {
    // Go: toStringSlice(nil) is nil, so PROP_IS_ONE_OF is false (even when
    // the list holds ""), and PROP_IS_NOT_ONE_OF is true.
    let is = matcher("PROP_IS_ONE_OF", Some(ONE_OF_ABC));
    let not = matcher("PROP_IS_NOT_ONE_OF", Some(ONE_OF_ABC));
    assert!(!eval(&is, Some(ContextValue::Null)));
    assert!(eval(&not, Some(ContextValue::Null)));
    // Absent: IS false, NOT true.
    assert!(!eval(&is, None));
    assert!(eval(&not, None));
}

#[test]
fn one_of_reads_each_list_element_through_to_string() {
    let is = matcher("PROP_IS_ONE_OF", Some(ONE_OF_ABC));
    assert!(eval(&is, list(vec![ContextValue::Int(1), "x".into()])));
    assert!(eval(&is, list(vec![ContextValue::Double(1.0)])));
    assert!(eval(&is, list(vec![ContextValue::Bool(true)])));
    // A null element is ToString(nil) == "".
    assert!(eval(&is, list(vec![ContextValue::Null])));
    assert!(!eval(
        &is,
        list(vec!["b".into(), ContextValue::Double(1.5)])
    ));
    assert!(!eval(&is, list(vec![])));
    // Scalars go through ToString too.
    assert!(eval(&is, Some(ContextValue::Int(1))));
    assert!(eval(&is, Some(ContextValue::Double(1.0))));
    assert!(eval(&is, Some(ContextValue::Bool(true))));
}

#[test]
fn one_of_with_a_large_list_uses_the_same_answers() {
    let items: Vec<String> = (0..40).map(|i| format!("v{i}")).collect();
    let json = serde_json::json!({"type": "string_list", "value": items}).to_string();
    let is = matcher("PROP_IS_ONE_OF", Some(&json));
    assert!(eval(&is, Some("v39".into())));
    assert!(eval(&is, list(vec!["nope".into(), "v0".into()])));
    assert!(!eval(&is, Some("v40".into())));
}

#[test]
fn a_one_of_match_value_that_is_not_a_list_is_nil() {
    // StringListValue() is nil for a string: IS false, NOT true.
    let is = matcher("PROP_IS_ONE_OF", Some(r#"{"type":"string","value":"a"}"#));
    let not = matcher(
        "PROP_IS_NOT_ONE_OF",
        Some(r#"{"type":"string","value":"a"}"#),
    );
    assert!(!eval(&is, Some("a".into())));
    assert!(eval(&not, Some("a".into())));
    // A JSON array reads element by element as %v.
    let json = matcher(
        "PROP_IS_ONE_OF",
        Some(r#"{"type":"json","value":[1,"a",1.5]}"#),
    );
    assert!(eval(&json, Some("1".into())));
    assert!(eval(&json, Some("1.5".into())));
    assert!(eval(&json, Some(ContextValue::Int(1))));
}

#[test]
fn string_operators_read_null_as_empty_and_lists_as_percent_v() {
    let starts = matcher(
        "PROP_STARTS_WITH_ONE_OF",
        Some(r#"{"type":"string_list","value":["", "[a"]}"#),
    );
    // ToString(nil) is "", and every string starts with "".
    assert!(eval(&starts, Some(ContextValue::Null)));
    let contains = matcher(
        "PROP_CONTAINS_ONE_OF",
        Some(r#"{"type":"string_list","value":["a 1 true"]}"#),
    );
    assert!(eval(
        &contains,
        list(vec![
            "a".into(),
            ContextValue::Int(1),
            ContextValue::Bool(true)
        ])
    ));
    let ends = matcher(
        "PROP_ENDS_WITH_ONE_OF",
        Some(r#"{"type":"string_list","value":["1.234567e+06]"]}"#),
    );
    assert!(eval(&ends, list(vec![ContextValue::Double(1234567.0)])));
    // A whole float alone renders as digits.
    let digits = matcher(
        "PROP_ENDS_WITH_ONE_OF",
        Some(r#"{"type":"string_list","value":["4567"]}"#),
    );
    assert!(eval(&digits, Some(ContextValue::Double(1234567.0))));
    let not = matcher(
        "PROP_DOES_NOT_START_WITH_ONE_OF",
        Some(r#"{"type":"string_list","value":["x"]}"#),
    );
    assert!(eval(&not, Some(ContextValue::Null)));
    assert!(eval(&not, None));
}

#[test]
fn matches_needs_strings_on_both_sides() {
    let m = matcher("PROP_MATCHES", Some(r#"{"type":"string","value":"^1$"}"#));
    let n = matcher(
        "PROP_DOES_NOT_MATCH",
        Some(r#"{"type":"string","value":"^1$"}"#),
    );
    assert!(eval(&m, Some("1".into())));
    for cv in [
        Some(ContextValue::Int(1)),
        Some(ContextValue::Null),
        list(vec!["1".into()]),
        None,
    ] {
        assert!(!eval(&m, cv.clone()), "{cv:?}");
        assert!(!eval(&n, cv.clone()), "{cv:?}");
    }
    // A non-string match value is false for both.
    let int = matcher("PROP_MATCHES", Some(r#"{"type":"int","value":1}"#));
    assert!(!eval(&int, Some("1".into())));
    // A stored int that did not parse is a Go string, so it is a pattern.
    let raw = matcher("PROP_MATCHES", Some(r#"{"type":"int","value":"a+"}"#));
    assert!(eval(&raw, Some("aaa".into())));
}

#[test]
fn is_present_is_false_for_null() {
    let p = matcher("IS_PRESENT", None);
    assert!(!eval(&p, Some(ContextValue::Null)));
    assert!(eval(&p, list(vec![])));
    assert!(!eval(&p, None));
}

#[test]
fn comparisons_and_dates_with_null_and_lists_are_false() {
    for op in [
        "PROP_GREATER_THAN",
        "PROP_GREATER_THAN_OR_EQUAL",
        "PROP_LESS_THAN",
        "PROP_LESS_THAN_OR_EQUAL",
        "PROP_BEFORE",
        "PROP_AFTER",
    ] {
        let m = matcher(op, Some(r#"{"type":"int","value":5}"#));
        assert!(!eval(&m, Some(ContextValue::Null)), "{op}");
        assert!(!eval(&m, list(vec![ContextValue::Int(5)])), "{op}");
        assert!(!eval(&m, None), "{op}");
    }
    let range = matcher(
        "IN_INT_RANGE",
        Some(r#"{"type":"int_range","value":{"start":1,"end":10}}"#),
    );
    assert!(!eval(&range, Some(ContextValue::Null)));
    assert!(!eval(&range, list(vec![ContextValue::Int(5)])));
}

#[test]
fn hierarchical_reads_go_string_value() {
    let m = matcher(
        "HIERARCHICAL_MATCH",
        Some(r#"{"type":"string","value":"a.b"}"#),
    );
    assert!(eval(&m, Some("a.b.c".into())));
    assert!(!eval(&m, Some(ContextValue::Null)));
    // A nil match value reads as "<nil>".
    let nil = matcher("HIERARCHICAL_MATCH", Some(r#"{"type":"string"}"#));
    assert!(eval(&nil, Some("<nil>x".into())));
    assert!(!eval(&nil, None));
}

#[test]
fn int_range_bounds_follow_go_conversions() {
    // Missing bounds are open; a string bound goes through ParseInt; a
    // non-object match value is the whole range.
    let open = matcher(
        "IN_INT_RANGE",
        Some(r#"{"type":"int_range","value":{"start":5}}"#),
    );
    assert!(eval(&open, Some(ContextValue::Int(i64::MAX / 2))));
    assert!(!eval(&open, Some(ContextValue::Int(4))));
    let strs = matcher(
        "IN_INT_RANGE",
        Some(r#"{"type":"int_range","value":{"start":"5","end":"x"}}"#),
    );
    // "x" parses to 0, so the range is empty.
    assert!(!eval(&strs, Some(ContextValue::Int(6))));
    let whole = matcher("IN_INT_RANGE", Some(r#"{"type":"int","value":3}"#));
    assert!(eval(&whole, Some(ContextValue::Int(-99))));
    let truncated = matcher(
        "IN_INT_RANGE",
        Some(r#"{"type":"int_range","value":{"start":1.9,"end":3.9}}"#),
    );
    assert!(eval(&truncated, Some(ContextValue::Double(1.0))));
    assert!(!eval(&truncated, Some(ContextValue::Int(3))));
}

#[test]
fn segment_operators_without_a_segment() {
    let in_seg = matcher("IN_SEG", Some(r#"{"type":"string","value":"seg"}"#));
    let not_in = matcher("NOT_IN_SEG", Some(r#"{"type":"string","value":"seg"}"#));
    assert!(!eval(&in_seg, None));
    assert!(eval(&not_in, None));
    assert!(in_seg.matches(None, |k| (k == "seg").then_some(true)));
    assert!(!not_in.matches(None, |k| (k == "seg").then_some(true)));
    let no_key = matcher("NOT_IN_SEG", None);
    assert!(eval(&no_key, None));
}

#[test]
fn unknown_and_not_set_are_false() {
    assert!(!eval(&matcher("SOMETHING_NEW", None), Some("x".into())));
    assert!(!eval(&matcher("NOT_SET", None), Some("x".into())));
    assert!(eval(&matcher("ALWAYS_TRUE", None), None));
}

#[test]
fn go_string_value_of_stored_values() {
    assert_eq!(
        go_string_value(&value(r#"{"type":"string","value":"s"}"#)),
        "s"
    );
    assert_eq!(
        go_string_value(&value(r#"{"type":"int","value":42}"#)),
        "42"
    );
    assert_eq!(
        go_string_value(&value(r#"{"type":"double","value":1e6}"#)),
        "1e+06"
    );
    assert_eq!(
        go_string_value(&value(r#"{"type":"bool","value":true}"#)),
        "true"
    );
    assert_eq!(
        go_string_value(&value(r#"{"type":"string_list","value":["a","b"]}"#)),
        "[a b]"
    );
    assert_eq!(
        go_string_value(&value(r#"{"type":"json","value":{"b":1,"a":[true]}}"#)),
        "map[a:[true] b:1]"
    );
    assert_eq!(go_string_value(&value(r#"{"type":"string"}"#)), "<nil>");
    assert_eq!(
        go_string_value(&value(
            r#"{"type":"provided","value":{"source":"ENV_VAR","lookup":"X"}}"#
        )),
        "&{ENV_VAR X}"
    );
}

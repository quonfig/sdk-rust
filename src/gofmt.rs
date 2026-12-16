//! Go's `%v` formatting and sdk-go's `ToString`, reproduced where they leak
//! into evaluation (plan sections 5.5 and 6.7).
//!
//! sdk-go renders context and config values with `fmt.Sprintf("%v", v)` in
//! the string operators, in `Value.StringValue()` and (from milestone 6) in
//! telemetry. Any SDK that formats them differently matches different
//! rules, so the layout is copied exactly: floats as `strconv.FormatFloat(f,
//! 'g', -1, 64)` (`1e+06`, `1e-05`, `1.5e+300`), lists as `[a 1 true]`,
//! maps as `map[a:1 b:2]` with sorted keys, nil as `<nil>`.

use std::borrow::Cow;
use std::fmt::Write as _;

use crate::context::ContextValue;

/// 2^53: below it every integer is exact in an `f64` (Go `maxExactFloatInt`).
const MAX_EXACT_FLOAT_INT: f64 = 9_007_199_254_740_992.0;

/// Go `fmt.Sprintf("%v", f)` for an `f64`.
pub(crate) fn go_fmt_float(f: f64) -> String {
    let mut out = String::new();
    write_go_float(&mut out, f);
    out
}

/// Appends Go's `%v` of `f`: `strconv.FormatFloat(f, 'g', -1, 64)`. The
/// shortest digits that round-trip, in exponent form when the decimal
/// exponent is below -4 or at least 6 (Go's shortest `%g` precision).
pub(crate) fn write_go_float(out: &mut String, f: f64) {
    if f.is_nan() {
        out.push_str("NaN");
        return;
    }
    if f.is_infinite() {
        out.push_str(if f > 0.0 { "+Inf" } else { "-Inf" });
        return;
    }
    if f == 0.0 {
        out.push_str(if f.is_sign_negative() { "-0" } else { "0" });
        return;
    }
    // Rust's `{:e}` gives the same shortest round-trip digits as Go's
    // FormatFloat(-1): "d.ddde<exp>".
    let sci = format!("{f:e}");
    let (mantissa, exp) = sci.split_once('e').expect("{:e} always has an exponent");
    let exp: i32 = exp.parse().expect("{:e} exponent is an integer");
    let (neg, mantissa) = match mantissa.strip_prefix('-') {
        Some(m) => (true, m),
        None => (false, mantissa),
    };
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    if neg {
        out.push('-');
    }
    if !(-4..6).contains(&exp) {
        out.push_str(&digits[..1]);
        if digits.len() > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        out.push('e');
        out.push(if exp < 0 { '-' } else { '+' });
        let _ = write!(out, "{:02}", exp.unsigned_abs());
        return;
    }
    // Plain form: the decimal point goes after `exp + 1` digits.
    let point = exp + 1;
    if point <= 0 {
        out.push_str("0.");
        for _ in 0..-point {
            out.push('0');
        }
        out.push_str(&digits);
    } else {
        let point = point as usize;
        if point >= digits.len() {
            out.push_str(&digits);
            for _ in digits.len()..point {
                out.push('0');
            }
        } else {
            out.push_str(&digits[..point]);
            out.push('.');
            out.push_str(&digits[point..]);
        }
    }
}

/// Appends Go's `%v` of a context value. A list's elements use `%v` too, so
/// a whole float inside a list keeps the exponent form (`[1.234567e+06]`).
pub(crate) fn write_go_v_context(out: &mut String, v: &ContextValue) {
    match v {
        ContextValue::Null => out.push_str("<nil>"),
        ContextValue::String(s) => out.push_str(s),
        ContextValue::Int(i) => {
            let _ = write!(out, "{i}");
        }
        ContextValue::Double(f) => write_go_float(out, *f),
        ContextValue::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        ContextValue::List(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(' ');
                }
                write_go_v_context(out, item);
            }
            out.push(']');
        }
    }
}

/// Appends Go's `%v` of a value decoded by `encoding/json` into an
/// `interface{}`: numbers are `float64`, objects are maps printed with
/// sorted keys.
pub(crate) fn write_go_v_json(out: &mut String, v: &serde_json::Value) {
    use serde_json::Value;
    match v {
        Value::Null => out.push_str("<nil>"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => write_go_float(out, n.as_f64().unwrap_or(f64::NAN)),
        Value::String(s) => out.push_str(s),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(' ');
                }
                write_go_v_json(out, item);
            }
            out.push(']');
        }
        Value::Object(map) => {
            // Go's fmt sorts map keys; serde_json's map order depends on the
            // preserve_order feature, so sort here either way.
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push_str("map[");
            for (i, k) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push(' ');
                }
                out.push_str(k);
                out.push(':');
                write_go_v_json(out, &map[k]);
            }
            out.push(']');
        }
    }
}

/// Go `%v` of a JSON value, as a new string.
pub(crate) fn go_fmt_v_json(v: &serde_json::Value) -> String {
    let mut out = String::new();
    write_go_v_json(&mut out, v);
    out
}

/// sdk-go's `ToString` (`evalcore/operators.go:267-293`): the canonical
/// string form the string operators compare. Strings as-is, nil as `""`,
/// a whole float strictly inside (-2^53, 2^53) as plain digits, anything
/// else as `%v`.
pub(crate) fn to_canonical_string(v: &ContextValue) -> Cow<'_, str> {
    match v {
        ContextValue::String(s) => Cow::Borrowed(s),
        ContextValue::Null => Cow::Borrowed(""),
        ContextValue::Bool(b) => Cow::Borrowed(if *b { "true" } else { "false" }),
        ContextValue::Double(f) => match integral_float_string(*f) {
            Some(s) => Cow::Owned(s),
            None => Cow::Owned(go_fmt_float(*f)),
        },
        other => {
            let mut out = String::new();
            write_go_v_context(&mut out, other);
            Cow::Owned(out)
        }
    }
}

/// Go `integralFloatString`: plain digits for a whole number strictly inside
/// (-2^53, 2^53).
fn integral_float_string(f: f64) -> Option<String> {
    if f != f.trunc() || f.abs() >= MAX_EXACT_FLOAT_INT {
        return None;
    }
    Some(format!("{}", f as i64))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Expected strings captured from Go 1.26 `fmt.Printf("%v", f)`.
    #[test]
    fn go_fmt_float_matches_go_percent_v() {
        let cases: &[(f64, &str)] = &[
            (0.0, "0"),
            (-0.0, "-0"),
            (1.0, "1"),
            (1.5, "1.5"),
            (100000.0, "100000"),
            (1234567.0, "1.234567e+06"),
            (1e20, "1e+20"),
            (1e21, "1e+21"),
            (1e-4, "0.0001"),
            (1e-5, "1e-05"),
            (0.000123, "0.000123"),
            (123456789012.0, "1.23456789012e+11"),
            (1.5e300, "1.5e+300"),
            (f64::INFINITY, "+Inf"),
            (f64::NEG_INFINITY, "-Inf"),
            (f64::NAN, "NaN"),
            (5e-324, "5e-324"),
            (1.7976931348623157e308, "1.7976931348623157e+308"),
            (0.1, "0.1"),
            (2.5e-7, "2.5e-07"),
            (123456.7, "123456.7"),
            (1e6, "1e+06"),
            (999999.0, "999999"),
            (12345678.9, "1.23456789e+07"),
            (-42.5, "-42.5"),
            (-1234567.0, "-1.234567e+06"),
        ];
        for (f, want) in cases {
            assert_eq!(go_fmt_float(*f), *want, "go_fmt_float({f:?})");
        }
    }

    /// Captured from Go: `fmt.Printf("%v", []interface{}{"a", 1.0, true,
    /// nil, 1234567.0, int64(5), []interface{}{"x"}})`.
    #[test]
    fn go_fmt_v_of_a_mixed_list() {
        let list = ContextValue::List(vec![
            "a".into(),
            ContextValue::Double(1.0),
            true.into(),
            ContextValue::Null,
            ContextValue::Double(1234567.0),
            ContextValue::Int(5),
            ContextValue::List(vec!["x".into()]),
        ]);
        let mut out = String::new();
        write_go_v_context(&mut out, &list);
        assert_eq!(out, "[a 1 true <nil> 1.234567e+06 5 [x]]");
    }

    /// Captured from Go: `fmt.Printf("%v", map[string]interface{}{"b": 1.0,
    /// "a": "z"})` inside a list, and a map holding nil.
    #[test]
    fn go_fmt_v_of_json_maps_sorts_keys() {
        let v = serde_json::json!(["a", 1, true, null, 1234567, [ "x" ], {"b": 1, "a": "z"}]);
        assert_eq!(
            go_fmt_v_json(&v),
            "[a 1 true <nil> 1.234567e+06 [x] map[a:z b:1]]"
        );
        assert_eq!(
            go_fmt_v_json(&serde_json::json!({"b": 1.0, "a": null})),
            "map[a:<nil> b:1]"
        );
        assert_eq!(go_fmt_v_json(&serde_json::Value::Null), "<nil>");
    }

    /// Port of `TestToStringCanonicalFormOnJSONDecodedContext`
    /// (`evalcore/canonical_string_test.go`): every JSON number reaches Go
    /// as a float64, and a whole one renders as plain digits.
    #[test]
    fn to_canonical_string_on_json_decoded_values() {
        let cases: &[(ContextValue, &str)] = &[
            (ContextValue::Double(1234567.0), "1234567"),
            (ContextValue::Double(5e9), "5000000000"),
            (ContextValue::Double(1.0), "1"),
            (ContextValue::Double(1.5), "1.5"),
            (ContextValue::Double(-42.0), "-42"),
            (ContextValue::Double(0.0), "0"),
            (ContextValue::Double(9007199254740991.0), "9007199254740991"),
            // At 2^53 and above the digits are no longer exact: %v.
            (
                ContextValue::Double(9007199254740992.0),
                "9.007199254740992e+15",
            ),
            (ContextValue::Bool(true), "true"),
            (ContextValue::Bool(false), "false"),
            (ContextValue::from("abc"), "abc"),
            (ContextValue::Int(1234567), "1234567"),
            (ContextValue::Null, ""),
        ];
        for (v, want) in cases {
            assert_eq!(to_canonical_string(v), *want, "ToString({v:?})");
        }
        // A list renders as %v, element by element, without the integral
        // float rule (operators.go:285).
        let list = ContextValue::List(vec![
            ContextValue::Double(1234567.0),
            ContextValue::Double(1.0),
            "x".into(),
        ]);
        assert_eq!(to_canonical_string(&list), "[1.234567e+06 1 x]");
    }
}

//! The canonical output form of ITD `corpus/golden-v1` (corpus README,
//! "Canonical output"), as sdk-go `golden_corpus_test.go` writes it.

use quonfig::ContextValue;
use serde_json::value::RawValue;

/// A JSON string with no HTML escaping, as Go's `json.Encoder` with
/// `SetEscapeHTML(false)` writes it.
pub fn json_string(s: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            // Go 1.22 and later (sdk-go's go.mod is go 1.23).
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            // Go escapes the other control characters, and U+2028 and
            // U+2029, as \u00XX / \u202X even with HTML escaping off.
            c if c < ' ' || c == '\u{2028}' || c == '\u{2029}' => {
                let _ = write!(out, "\\u{:04x}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// A corpus context value, sdk-go `goldenV1Value`: the number token's own
/// text decides, so an integer token is an `i64` (clamped to the `i64`
/// range, as Go's ignored `strconv.ParseInt` error leaves it; `-0` is 0), a
/// token with `.`, `e` or `E` a double, `null` a present null, an array a
/// list. Read from the raw text, so it does not depend on serde_json's
/// `arbitrary_precision` feature.
pub fn context_value(raw: &RawValue) -> Result<ContextValue, String> {
    let text = raw.get().trim();
    match text.as_bytes().first() {
        Some(b'-' | b'0'..=b'9') => {
            if text.contains(['.', 'e', 'E']) {
                text.parse::<f64>()
                    .map(ContextValue::Double)
                    .map_err(|e| format!("number {text}: {e}"))
            } else {
                let digits = text.strip_prefix('-').unwrap_or(text);
                if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(format!("number {text}"));
                }
                Ok(ContextValue::Int(text.parse::<i64>().unwrap_or(
                    if text.starts_with('-') {
                        i64::MIN
                    } else {
                        i64::MAX
                    },
                )))
            }
        }
        Some(b'[') => {
            let items: Vec<Box<RawValue>> =
                serde_json::from_str(text).map_err(|e| format!("list {text}: {e}"))?;
            items
                .iter()
                .map(|i| context_value(i))
                .collect::<Result<_, _>>()
                .map(ContextValue::List)
        }
        Some(b'{') => Err("object-valued context property".into()),
        _ => match serde_json::from_str::<serde_json::Value>(text)
            .map_err(|e| format!("value {text}: {e}"))?
        {
            serde_json::Value::Null => Ok(ContextValue::Null),
            serde_json::Value::Bool(b) => Ok(ContextValue::Bool(b)),
            serde_json::Value::String(s) => Ok(ContextValue::String(s)),
            _ => Err(format!("unexpected context value {text}")),
        },
    }
}

/// A binary64 in the corpus's canonical double form. `None` for a
/// non-finite value, which has none.
pub fn canonical_double(f: f64) -> Option<String> {
    if !f.is_finite() {
        return None;
    }
    if f == 0.0 {
        return Some(if f.is_sign_negative() { "-0.0" } else { "0.0" }.to_owned());
    }
    let sign = if f < 0.0 { "-" } else { "" };
    // `{:e}` writes the shortest round-trip digits: `1.25e2`, `1e-7`.
    let e = format!("{:e}", f.abs());
    let (mant, exp) = e.split_once('e')?;
    let digits = mant.replace('.', "");
    let exp: i64 = exp.parse().ok()?;
    let k = i64::try_from(digits.len()).ok()?;
    let n = exp + 1;
    let zeros = |count: i64| "0".repeat(usize::try_from(count).unwrap_or(0));
    let split = |at: i64| digits.split_at(usize::try_from(at).unwrap_or(0));
    // ECMAScript Number::toString layout, with ".0" when it has no '.' or 'e'.
    let body = if k <= n && n <= 21 {
        format!("{digits}{}.0", zeros(n - k))
    } else if 0 < n && n <= 21 {
        let (int, frac) = split(n);
        format!("{int}.{frac}")
    } else if -6 < n && n <= 0 {
        format!("0.{}{digits}", zeros(-n))
    } else {
        let (first, rest) = split(1);
        let rest = if rest.is_empty() {
            String::new()
        } else {
            format!(".{rest}")
        };
        let e = n - 1;
        let esign = if e >= 0 { "+" } else { "-" };
        format!("{first}{rest}e{esign}{}", e.abs())
    };
    Some(format!("{sign}{body}"))
}

/// A `json` value in canonical form. `None` for a number with no finite
/// binary64 value.
pub fn canonical_json(v: &serde_json::Value) -> Option<String> {
    use serde_json::Value;
    Some(match v {
        Value::Null => "null".to_owned(),
        Value::Bool(b) => b.to_string(),
        Value::String(s) => json_string(s),
        Value::Number(n) => canonical_number(n)?,
        Value::Array(items) => {
            let parts: Option<Vec<String>> = items.iter().map(canonical_json).collect();
            format!("[{}]", parts?.join(","))
        }
        Value::Object(map) => {
            // Go sort.Strings orders by bytes; every corpus key is ASCII,
            // where that is the UTF-16 order the README names.
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut parts = Vec::with_capacity(keys.len());
            for k in keys {
                parts.push(format!("{}:{}", json_string(k), canonical_json(&map[k])?));
            }
            format!("{{{}}}", parts.join(","))
        }
    })
}

/// 2^53: Go `goldenV1MaxExactInt`.
const MAX_EXACT_INT: i64 = 1 << 53;

/// Go `goldenV1JSONValue` for a number: an int64 inside the open range
/// +/-2^53 as digits; otherwise the binary64, as digits when whole and
/// within +/-2^53, else as a canonical double.
fn canonical_number(n: &serde_json::Number) -> Option<String> {
    if let Some(i) = n.as_i64() {
        if -MAX_EXACT_INT < i && i < MAX_EXACT_INT {
            return Some(i.to_string());
        }
    }
    let f = n.as_f64()?;
    #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
    if f.is_finite() && f == f.trunc() && f.abs() <= MAX_EXACT_INT as f64 {
        return Some((f as i64).to_string());
    }
    canonical_double(f)
}

#[cfg(test)]
mod tests {
    use super::*;

    // ITD corpus/golden-v1/generator/canonical_test.go TestCanonicalDouble.
    #[test]
    fn canonical_double_matches_the_generator() {
        for (input, want) in [
            (3.0, "3.0"),
            (-2.5, "-2.5"),
            (0.5, "0.5"),
            (125.875, "125.875"),
            (1e300, "1e+300"),
            (9_007_199_254_740_992.0, "9007199254740992.0"),
            (1e20, "100000000000000000000.0"),
            (1e21, "1e+21"),
            (1.5e21, "1.5e+21"),
            (0.000_001, "0.000001"),
            (1e-7, "1e-7"),
            (1.25e-7, "1.25e-7"),
            (0.0, "0.0"),
            (0.1, "0.1"),
            (123_456_789.125, "123456789.125"),
            // Go golden_corpus_test.go goldenV1Double: the sign of zero.
            (-0.0, "-0.0"),
        ] {
            assert_eq!(canonical_double(input).as_deref(), Some(want), "{input:e}");
        }
        assert_eq!(canonical_double(f64::NAN), None);
        assert_eq!(canonical_double(f64::INFINITY), None);
    }

    // ITD corpus/golden-v1/generator/canonical_test.go TestCanonicalJSONValue.
    #[test]
    fn canonical_json_sorts_keys_and_writes_whole_numbers_as_integers() {
        let v = serde_json::json!({
            "b": [true, null, 3.0, 2.5, "x<y"],
            "a": 9_007_199_254_740_993.0_f64,
        });
        assert_eq!(
            canonical_json(&v).as_deref(),
            Some(r#"{"a":9007199254740992,"b":[true,null,3,2.5,"x<y"]}"#)
        );
    }

    // Go goldenV1JSONValue: an int64 within the open range +/-2^53 is
    // written as digits, anything larger as a canonical double.
    #[test]
    fn canonical_json_integers_outside_2_pow_53_are_doubles() {
        let v = serde_json::json!([
            9_007_199_254_740_991_i64,
            9_007_199_254_740_993_i64,
            u64::MAX
        ]);
        assert_eq!(
            canonical_json(&v).as_deref(),
            // 2^53+1 rounds to 2^53, which is whole and within 2^53.
            Some("[9007199254740991,9007199254740992,18446744073709552000.0]")
        );
    }

    #[test]
    fn json_string_escapes_as_go_without_html_escaping() {
        assert_eq!(json_string("x<y>&z"), r#""x<y>&z""#);
        assert_eq!(json_string("a\"b\\c"), r#""a\"b\\c""#);
        assert_eq!(json_string("\n\r\t"), r#""\n\r\t""#);
        assert_eq!(json_string("\u{1}\u{1f}"), r#""\u0001\u001f""#);
        assert_eq!(json_string("\u{2028}\u{2029}"), "\"\\u2028\\u2029\"");
        // Go 1.22+ writes U+0008 and U+000C as \b and \f.
        assert_eq!(json_string("a\u{8}b\u{c}c"), r#""a\bb\fc""#);
        assert_eq!(json_string("h\u{e9}llo"), "\"h\u{e9}llo\"");
    }

    fn raw(s: &str) -> Box<RawValue> {
        RawValue::from_string(s.to_owned()).unwrap()
    }

    // sdk-go goldenV1Value: the token text decides int or double.
    #[test]
    fn context_value_follows_the_token_text() {
        use quonfig::ContextValue as V;
        for (token, want) in [
            ("-0", V::Int(0)),
            ("7", V::Int(7)),
            ("-12", V::Int(-12)),
            // strconv.ParseInt clamps out of range; Go ignores the error.
            ("99999999999999999999", V::Int(i64::MAX)),
            ("-99999999999999999999", V::Int(i64::MIN)),
            ("1.5", V::Double(1.5)),
            ("-0.0", V::Double(-0.0)),
            ("1e2", V::Double(100.0)),
            ("2E-1", V::Double(0.2)),
            ("null", V::Null),
            ("true", V::Bool(true)),
            ("\"s\"", V::String("s".into())),
            (
                "[1, 2.0, \"x\"]",
                V::List(vec![V::Int(1), V::Double(2.0), V::String("x".into())]),
            ),
        ] {
            assert_eq!(context_value(&raw(token)).unwrap(), want, "token {token}");
        }
        assert!(context_value(&raw("{}")).is_err());
    }
}

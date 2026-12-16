//! Criterion operators, ported from `sdk-go/evalcore/operators.go`.
//!
//! Each criterion's `valueToMatch` is prepared once, when the snapshot is
//! built (plan section 6.7): string lists boxed (a hash set above
//! [`SET_THRESHOLD`] items), regexes compiled, numbers, dates, ranges and
//! versions parsed. [`Matcher::matches`] then only reads the context value.
//!
//! Go's operators work on `interface{}` values and lean on its conversions
//! (`StringValue`, `StringListValue`, `ToString`, `ToFloat64`, `%v`). The
//! helpers below reproduce those conversions over the typed values here,
//! so that every input gives Go's answer, nil and mixed lists included.

use std::borrow::Cow;
use std::collections::HashSet;

use regex::Regex;

use crate::config::{StoredValue, ValueData};
use crate::context::ContextValue;
use crate::eval::regex_go;
use crate::eval::rfc3339::parse_rfc3339_millis;
use crate::eval::semver::SemVer;
use crate::gofmt::{go_fmt_float, to_canonical_string, write_go_v_json};
use crate::goparse;

/// Above this many items a one-of list is also kept as a hash set.
const SET_THRESHOLD: usize = 16;

/// A prepared `PROP_*_ONE_OF` list.
#[derive(Debug)]
pub(crate) struct StringList {
    items: Box<[Box<str>]>,
    set: Option<HashSet<Box<str>>>,
}

impl StringList {
    fn new(items: Vec<String>) -> Self {
        let items: Box<[Box<str>]> = items.into_iter().map(String::into_boxed_str).collect();
        let set = (items.len() > SET_THRESHOLD).then(|| items.iter().cloned().collect());
        Self { items, set }
    }

    fn contains(&self, s: &str) -> bool {
        match &self.set {
            Some(set) => set.contains(s),
            None => self.items.iter().any(|i| &**i == s),
        }
    }
}

/// How a numeric comparison reads Go's `compareNumbers` result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Cmp {
    Gt,
    Gte,
    Lt,
    Lte,
}

/// Which `PROP_SEMVER_*` operator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SemverOp {
    Lt,
    Eq,
    Gt,
}

/// A criterion's operator with its prepared `valueToMatch`. A `None`
/// operand is Go's nil `valueToMatch` (or a match value of the wrong
/// shape), which each operator handles as Go does.
#[derive(Debug)]
pub(crate) enum Matcher {
    NotSet,
    AlwaysTrue,
    OneOf {
        list: Option<StringList>,
        negate: bool,
    },
    StartsWith {
        list: Option<StringList>,
        negate: bool,
    },
    EndsWith {
        list: Option<StringList>,
        negate: bool,
    },
    Contains {
        list: Option<StringList>,
        negate: bool,
    },
    /// `None` when the match value is nil or not a string; `Some(Err)` for
    /// a pattern that does not compile.
    Matches {
        regex: Option<Result<Regex, ()>>,
        negate: bool,
    },
    Hierarchical(Option<Box<str>>),
    IntRange(Option<(i64, i64)>),
    /// `None` unless the match value is a number.
    Compare {
        target: Option<f64>,
        cmp: Cmp,
    },
    /// `None` for a nil match value; `Some(Err)` when it is not a date.
    Date {
        target: Option<Result<i64, ()>>,
        before: bool,
    },
    /// `None` unless the match value is a string that parses.
    Semver {
        target: Option<SemVer>,
        op: SemverOp,
    },
    Present {
        negate: bool,
    },
    /// The segment key (Go `StringValue()` of the match value).
    InSeg {
        segment: Option<Box<str>>,
        negate: bool,
    },
    Unknown,
}

impl Matcher {
    /// Prepares `operator` against `value_to_match`.
    pub(crate) fn new(operator: &str, value_to_match: Option<&StoredValue>) -> Self {
        let mv = value_to_match;
        let list = || mv.and_then(go_string_list).map(StringList::new);
        match operator {
            "NOT_SET" => Self::NotSet,
            "ALWAYS_TRUE" => Self::AlwaysTrue,
            "PROP_IS_ONE_OF" | "PROP_IS_NOT_ONE_OF" => Self::OneOf {
                list: list(),
                negate: operator == "PROP_IS_NOT_ONE_OF",
            },
            "PROP_STARTS_WITH_ONE_OF" | "PROP_DOES_NOT_START_WITH_ONE_OF" => Self::StartsWith {
                list: list(),
                negate: operator == "PROP_DOES_NOT_START_WITH_ONE_OF",
            },
            "PROP_ENDS_WITH_ONE_OF" | "PROP_DOES_NOT_END_WITH_ONE_OF" => Self::EndsWith {
                list: list(),
                negate: operator == "PROP_DOES_NOT_END_WITH_ONE_OF",
            },
            "PROP_CONTAINS_ONE_OF" | "PROP_DOES_NOT_CONTAIN_ONE_OF" => Self::Contains {
                list: list(),
                negate: operator == "PROP_DOES_NOT_CONTAIN_ONE_OF",
            },
            "PROP_MATCHES" | "PROP_DOES_NOT_MATCH" => Self::Matches {
                regex: mv.and_then(go_str).map(regex_go::compile),
                negate: operator == "PROP_DOES_NOT_MATCH",
            },
            "HIERARCHICAL_MATCH" => Self::Hierarchical(mv.map(|v| go_string_value(v).into())),
            "IN_INT_RANGE" => Self::IntRange(mv.map(int_range)),
            "PROP_GREATER_THAN" => Self::compare(mv, Cmp::Gt),
            "PROP_GREATER_THAN_OR_EQUAL" => Self::compare(mv, Cmp::Gte),
            "PROP_LESS_THAN" => Self::compare(mv, Cmp::Lt),
            "PROP_LESS_THAN_OR_EQUAL" => Self::compare(mv, Cmp::Lte),
            "PROP_BEFORE" | "PROP_AFTER" => Self::Date {
                target: mv.map(stored_date_millis),
                before: operator == "PROP_BEFORE",
            },
            "PROP_SEMVER_LESS_THAN" => Self::semver(mv, SemverOp::Lt),
            "PROP_SEMVER_EQUAL" => Self::semver(mv, SemverOp::Eq),
            "PROP_SEMVER_GREATER_THAN" => Self::semver(mv, SemverOp::Gt),
            "IS_PRESENT" => Self::Present { negate: false },
            "IS_NOT_PRESENT" => Self::Present { negate: true },
            "IN_SEG" | "NOT_IN_SEG" => Self::InSeg {
                segment: mv.map(|v| go_string_value(v).into()),
                negate: operator == "NOT_IN_SEG",
            },
            _ => Self::Unknown,
        }
    }

    fn compare(mv: Option<&StoredValue>, cmp: Cmp) -> Self {
        Self::Compare {
            target: mv.and_then(stored_number),
            cmp,
        }
    }

    fn semver(mv: Option<&StoredValue>, op: SemverOp) -> Self {
        Self::Semver {
            target: mv.and_then(go_str).and_then(SemVer::parse),
            op,
        }
    }

    /// Whether the criterion matches. `cv` is the context value, `None`
    /// when the property is absent (Go `contextExists == false`).
    /// `segment` answers `IN_SEG` / `NOT_IN_SEG`: `Some(result)` for a
    /// segment that evaluated, `None` for a missing (or cyclic) one.
    pub(crate) fn matches(
        &self,
        cv: Option<&ContextValue>,
        segment: impl FnOnce(&str) -> Option<bool>,
    ) -> bool {
        match self {
            Self::NotSet | Self::Unknown => false,
            Self::AlwaysTrue => true,
            Self::OneOf { list, negate } => match (cv, list) {
                (Some(cv), Some(list)) => {
                    let found = match cv {
                        // A plain string is the common case (Go's fast path).
                        ContextValue::String(s) => list.contains(s),
                        ContextValue::Null => false,
                        ContextValue::List(items) => items
                            .iter()
                            .any(|item| list.contains(&to_canonical_string(item))),
                        other => list.contains(&to_canonical_string(other)),
                    };
                    found != *negate
                }
                _ => *negate,
            },
            Self::StartsWith { list, negate } => {
                string_op(cv, list, *negate, |s, p| s.starts_with(p))
            }
            Self::EndsWith { list, negate } => string_op(cv, list, *negate, |s, p| s.ends_with(p)),
            Self::Contains { list, negate } => string_op(cv, list, *negate, |s, p| s.contains(p)),
            Self::Matches { regex, negate } => match (cv, regex) {
                (Some(ContextValue::String(s)), Some(Ok(re))) => re.is_match(s) != *negate,
                _ => false,
            },
            Self::Hierarchical(prefix) => match (cv, prefix) {
                (Some(cv), Some(prefix)) => to_canonical_string(cv).starts_with(&**prefix),
                _ => false,
            },
            Self::IntRange(range) => match (cv, range) {
                (Some(cv), Some((start, end))) => {
                    context_float(cv).is_some_and(|n| n >= *start as f64 && n < *end as f64)
                }
                _ => false,
            },
            Self::Compare { target, cmp } => match (cv, target) {
                (Some(ContextValue::Int(i)), Some(t)) => compare(*i as f64, *t, *cmp),
                (Some(ContextValue::Double(f)), Some(t)) => compare(*f, *t, *cmp),
                _ => false,
            },
            Self::Date { target, before } => match (cv, target) {
                (Some(cv), Some(Ok(t))) => match context_date_millis(cv) {
                    Some(c) if *before => c < *t,
                    Some(c) => c > *t,
                    None => false,
                },
                _ => false,
            },
            Self::Semver { target, op } => match (cv, target) {
                (Some(ContextValue::String(s)), Some(t)) => match SemVer::parse(s) {
                    Some(c) => {
                        let ord = c.compare(t);
                        match op {
                            SemverOp::Lt => ord.is_lt(),
                            SemverOp::Eq => ord.is_eq(),
                            SemverOp::Gt => ord.is_gt(),
                        }
                    }
                    None => false,
                },
                _ => false,
            },
            Self::Present { negate } => {
                let present = cv.is_some_and(|v| *v != ContextValue::Null);
                present != *negate
            }
            Self::InSeg {
                segment: key,
                negate,
            } => match key {
                Some(key) => match segment(key) {
                    Some(result) => result != *negate,
                    None => *negate,
                },
                None => *negate,
            },
        }
    }
}

/// The starts/ends/contains operators: the context value's canonical
/// string against each item.
fn string_op(
    cv: Option<&ContextValue>,
    list: &Option<StringList>,
    negate: bool,
    test: impl Fn(&str, &str) -> bool,
) -> bool {
    match (cv, list) {
        (Some(cv), Some(list)) => {
            let s = to_canonical_string(cv);
            list.items.iter().any(|item| test(&s, item)) != negate
        }
        _ => negate,
    }
}

/// Go `compareNumbers` read by the operator. A NaN compares as equal, as
/// in Go (neither `<` nor `>` holds).
fn compare(a: f64, b: f64, cmp: Cmp) -> bool {
    let ord = if a < b {
        -1
    } else if a > b {
        1
    } else {
        0
    };
    match cmp {
        Cmp::Gt => ord > 0,
        Cmp::Gte => ord >= 0,
        Cmp::Lt => ord < 0,
        Cmp::Lte => ord <= 0,
    }
}

/// Go `ToFloat64` on a context value: numbers, and strings through
/// `strconv.ParseFloat` (an out-of-range string fails, as in Go).
fn context_float(cv: &ContextValue) -> Option<f64> {
    match cv {
        ContextValue::Int(i) => Some(*i as f64),
        ContextValue::Double(f) => Some(*f),
        ContextValue::String(s) => goparse::parse_float(s).ok(),
        _ => None,
    }
}

/// Go `dateToMillis` on a context value: a number is millis (through
/// `float64`, then truncated), a string is RFC 3339 or a base-10 integer.
fn context_date_millis(cv: &ContextValue) -> Option<i64> {
    match cv {
        ContextValue::Int(i) => Some(*i as f64 as i64),
        ContextValue::Double(f) => Some(*f as i64),
        ContextValue::String(s) => string_date_millis(s),
        _ => None,
    }
}

fn string_date_millis(s: &str) -> Option<i64> {
    parse_rfc3339_millis(s).or_else(|| s.parse::<i64>().ok())
}

/// The Go `interface{}` view of a stored value is a string: stored strings
/// (`string`, `log_level`, `duration`), an int or double kept raw because
/// it did not parse, and a JSON string of an unknown value type.
pub(crate) fn go_str(v: &StoredValue) -> Option<&str> {
    match &v.data {
        Some(ValueData::String(s) | ValueData::Unparsed(s)) => Some(s),
        Some(ValueData::Other(serde_json::Value::String(s))) => Some(s),
        _ => None,
    }
}

/// Go `Value.StringValue()`: the string itself, else `%v` of the value.
pub(crate) fn go_string_value(v: &StoredValue) -> Cow<'_, str> {
    if let Some(s) = go_str(v) {
        return Cow::Borrowed(s);
    }
    let mut out = String::new();
    write_go_v_data(&mut out, v.data.as_ref());
    Cow::Owned(out)
}

/// Go `%v` of a stored value's payload.
fn write_go_v_data(out: &mut String, data: Option<&ValueData>) {
    use std::fmt::Write as _;
    match data {
        None => out.push_str("<nil>"),
        Some(ValueData::Bool(b)) => out.push_str(if *b { "true" } else { "false" }),
        Some(ValueData::Int(i)) => {
            let _ = write!(out, "{i}");
        }
        Some(ValueData::Double(f)) => out.push_str(&go_fmt_float(*f)),
        Some(ValueData::String(s) | ValueData::Unparsed(s)) => out.push_str(s),
        Some(ValueData::StringList(items)) => {
            out.push('[');
            out.push_str(&items.join(" "));
            out.push(']');
        }
        Some(ValueData::Json(v) | ValueData::Other(v)) => write_go_v_json(out, v),
        // Pointers to structs print as &{field ...}.
        Some(ValueData::Provided(p)) => {
            let _ = write!(out, "&{{{} {}}}", p.source, p.lookup);
        }
        Some(ValueData::Schema(s)) => {
            let _ = write!(out, "&{{{} {}}}", s.schema_type, s.schema);
        }
        Some(ValueData::WeightedValues(w)) => {
            out.push_str("&{[");
            for (i, wv) in w.weighted_values.iter().enumerate() {
                if i > 0 {
                    out.push(' ');
                }
                let _ = write!(out, "{{{} {{{} ", wv.weight, wv.value.value_type.as_str());
                write_go_v_data(out, wv.value.data.as_ref());
                let _ = write!(out, " {}}}}}", wv.value.confidential);
            }
            let _ = write!(out, "] {}}}", w.hash_by_property_name);
        }
    }
}

/// Go `Value.StringListValue()`: a string list as-is, a JSON array with
/// each element as `%v`, anything else nil.
pub(crate) fn go_string_list(v: &StoredValue) -> Option<Vec<String>> {
    match &v.data {
        Some(ValueData::StringList(items)) => Some(items.clone()),
        Some(ValueData::Json(serde_json::Value::Array(items)))
        | Some(ValueData::Other(serde_json::Value::Array(items))) => Some(
            items
                .iter()
                .map(|item| {
                    let mut s = String::new();
                    write_go_v_json(&mut s, item);
                    s
                })
                .collect(),
        ),
        _ => None,
    }
}

/// Go `IsNumber` and `ToFloat64` on a stored value. JSON numbers are
/// `float64` in Go.
fn stored_number(v: &StoredValue) -> Option<f64> {
    match &v.data {
        Some(ValueData::Int(i)) => Some(*i as f64),
        Some(ValueData::Double(f)) => Some(*f),
        Some(ValueData::Json(serde_json::Value::Number(n)))
        | Some(ValueData::Other(serde_json::Value::Number(n))) => n.as_f64(),
        _ => None,
    }
}

/// Go `dateToMillis` on a stored value.
fn stored_date_millis(v: &StoredValue) -> Result<i64, ()> {
    if let Some(f) = stored_number(v) {
        return Ok(f as i64);
    }
    go_str(v).and_then(string_date_millis).ok_or(())
}

/// Go `extractIntRange`: `start` and `end` of a JSON object, each through
/// `toInt64FromAny`; anything that is not an object is the whole range.
fn int_range(v: &StoredValue) -> (i64, i64) {
    let mut range = (i64::MIN, i64::MAX);
    let (Some(ValueData::Json(serde_json::Value::Object(m)))
    | Some(ValueData::Other(serde_json::Value::Object(m)))) = &v.data
    else {
        return range;
    };
    if let Some(s) = m.get("start") {
        range.0 = json_to_i64(s);
    }
    if let Some(e) = m.get("end") {
        range.1 = json_to_i64(e);
    }
    range
}

/// Go `toInt64FromAny` on a JSON-decoded value: a number truncates, a
/// string goes through `ParseInt` (0 on failure), anything else is 0.
fn json_to_i64(v: &serde_json::Value) -> i64 {
    match v {
        serde_json::Value::Number(n) => n.as_f64().map_or(0, |f| f as i64),
        serde_json::Value::String(s) => s.parse().unwrap_or(0),
        _ => 0,
    }
}

#[cfg(test)]
mod tests;

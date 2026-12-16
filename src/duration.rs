//! The Quonfig ISO 8601 duration grammar, ported from `sdk-go/duration.go`
//! (plan section 5.3; ITD `tests/duration/grammar.yaml` is the definition).
//!
//! `P[nD][T[nH][nM][n[.f]S]]`: days, hours, minutes and seconds in that
//! order, each at most once, ASCII digits only, at least one component, no
//! dangling `T`, a fraction (1 to 9 digits) only on seconds, and a
//! magnitude of at most `P36500D`. Years, months and weeks are not
//! supported. The fraction is converted with integer arithmetic and
//! rounded half up to whole milliseconds.

use std::time::Duration;

/// The magnitude ceiling, `P36500D`, in seconds.
const MAX_SECONDS: u64 = 36500 * 86400;

/// Why a string is not a Quonfig duration. Carries a reason only, never the
/// input: a duration can come from an environment variable, which may hold
/// a secret.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DurationError(pub(crate) &'static str);

impl std::fmt::Display for DurationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "invalid ISO 8601 duration: {}", self.0)
    }
}

/// Go `ParseISO8601Duration`: the duration, with millisecond precision.
pub(crate) fn parse_iso8601_duration(s: &str) -> Result<Duration, DurationError> {
    let syntax = DurationError("not P[nD][T[nH][nM][n[.fff]S]]");
    let rest = s.strip_prefix('P').ok_or(syntax)?;
    let (days, rest) = component(rest, b'D');
    let (t_sep, hours, minutes, secs, frac, rest) = match rest.strip_prefix('T') {
        Some(rest) => {
            let (hours, rest) = component(rest, b'H');
            let (minutes, rest) = component(rest, b'M');
            let (secs, frac, rest) = seconds(rest);
            (true, hours, minutes, secs, frac, rest)
        }
        None => (false, None, None, None, None, rest),
    };
    if !rest.is_empty() {
        return Err(syntax);
    }
    if t_sep && hours.is_none() && minutes.is_none() && secs.is_none() {
        return Err(DurationError("a T with no time component"));
    }
    if days.is_none() && !t_sep {
        return Err(DurationError("no component"));
    }

    let too_big = DurationError("exceeds P36500D");
    let mut total: u64 = 0;
    for (digits, unit) in [(days, 86400), (hours, 3600), (minutes, 60), (secs, 1)] {
        let Some(digits) = digits else { continue };
        // Bound each component before multiplying so nothing can overflow.
        let n: u64 = digits.parse().map_err(|_| too_big)?;
        if n > MAX_SECONDS / unit {
            return Err(too_big);
        }
        total += n * unit;
    }
    let frac_nanos: u64 = match frac {
        Some(f) => format!("{f:0<9}").parse().map_err(|_| syntax)?,
        None => 0,
    };
    if total > MAX_SECONDS || (total == MAX_SECONDS && frac_nanos > 0) {
        return Err(too_big);
    }
    // Round half up to whole milliseconds.
    let millis = total * 1000 + (frac_nanos + 500_000) / 1_000_000;
    Ok(Duration::from_millis(millis))
}

/// `(?:([0-9]+)<unit>)?`: the digits when `s` starts with them followed by
/// `unit`, and the rest.
fn component(s: &str, unit: u8) -> (Option<&str>, &str) {
    let n = leading_digits(s);
    if n > 0 && s.as_bytes().get(n) == Some(&unit) {
        (Some(&s[..n]), &s[n + 1..])
    } else {
        (None, s)
    }
}

/// `(?:([0-9]+)(?:\.([0-9]{1,9}))?S)?`.
fn seconds(s: &str) -> (Option<&str>, Option<&str>, &str) {
    let n = leading_digits(s);
    if n == 0 {
        return (None, None, s);
    }
    let after = &s[n..];
    if let Some(rest) = after.strip_prefix('S') {
        return (Some(&s[..n]), None, rest);
    }
    if let Some(frac_and_rest) = after.strip_prefix('.') {
        let m = leading_digits(frac_and_rest);
        if (1..=9).contains(&m) {
            if let Some(rest) = frac_and_rest[m..].strip_prefix('S') {
                return (Some(&s[..n]), Some(&frac_and_rest[..m]), rest);
            }
        }
    }
    (None, None, s)
}

fn leading_digits(s: &str) -> usize {
    s.bytes().take_while(u8::is_ascii_digit).count()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn millis(s: &str) -> Result<u128, DurationError> {
        parse_iso8601_duration(s).map(|d| d.as_millis())
    }

    #[test]
    fn valid_values() {
        for (s, want) in [
            ("PT0S", 0),
            ("P0D", 0),
            ("P1D", 86_400_000),
            ("PT1H", 3_600_000),
            ("PT1M", 60_000),
            ("PT1S", 1000),
            ("PT05S", 5000),
            ("PT90S", 90_000),
            ("PT1H30M", 5_400_000),
            ("P1DT6H2M1.5S", 108_121_500),
            ("PT0.2S", 200),
            ("PT2.01S", 2010),
            ("PT1.005S", 1005),
            ("PT0.0005S", 1),
            ("PT0.0004S", 0),
            ("PT0.123456789S", 123),
            ("PT0.999999999S", 1000),
            ("P36500D", 3_153_600_000_000),
            ("PT876000H", 3_153_600_000_000),
            ("PT5M", 300_000),
            ("PT1M5S", 65_000),
        ] {
            assert_eq!(millis(s), Ok(want), "{s}");
        }
    }

    #[test]
    fn invalid_values() {
        for s in [
            "",
            "P",
            "PT",
            "P1DT",
            "PT0.5H",
            "PT1.5M",
            "P1.5D",
            "PT1.S",
            "PT.5S",
            "PT0.1234567890S",
            "P1Y",
            "P1W",
            "P1M",
            "PT1S1M",
            "PT1H1H",
            "pt1s",
            "PT1s",
            "30s",
            " PT1S",
            "PT1S ",
            "PT1S\n",
            "PT\u{0661}S",
            "P36501D",
            "P36500DT0.001S",
            "P36500DT1S",
            "PT99999999999999999999999S",
            "-PT1S",
            "P1Y2M3W4DT5H6M7.89S",
            "X",
            "P1",
            "PT.S",
            "PT..S",
            "P1.2.3DT",
        ] {
            assert!(millis(s).is_err(), "{s:?} parsed as {:?}", millis(s));
        }
    }

    #[test]
    fn error_never_echoes_the_input() {
        let err = parse_iso8601_duration("Ps3cr3t").unwrap_err();
        assert!(!err.to_string().contains("s3cr3t"), "{err}");
    }
}

//! Go `time.Parse(time.RFC3339, s)` to Unix milliseconds, reproduced
//! exactly for `PROP_BEFORE` / `PROP_AFTER` (plan section 4: `chrono` is
//! more lenient in some places and stricter in others).
//!
//! Go tries a strict fast path and then its general layout parser, which
//! accepts a superset: a one-digit hour, a `,` before the fraction, and a
//! zone offset up to `+24:00` or with minute 60. Anything the general
//! parser accepts is accepted here, with the same result.

/// Parses `s` as Go's `time.Parse(time.RFC3339, s)` does and returns
/// `UnixMilli()`, or `None` where Go returns an error.
pub(crate) fn parse_rfc3339_millis(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    let mut p = Cursor { b, i: 0 };

    // stdLongYear: exactly four digits.
    let year = p.fixed_digits(4)?;
    p.literal(b'-')?;
    let month = p.num(true)?;
    if !(1..=12).contains(&month) {
        return None;
    }
    p.literal(b'-')?;
    let day = p.num(true)?;
    p.literal(b'T')?;
    // stdHour accepts one or two digits.
    let hour = p.num(false)?;
    if hour >= 24 {
        return None;
    }
    p.literal(b':')?;
    let min = p.num(true)?;
    if min >= 60 {
        return None;
    }
    p.literal(b':')?;
    let sec = p.num(true)?;
    if sec >= 60 {
        return None;
    }

    // A fraction after the seconds: '.' or ',' and at least one digit. Go
    // reads at most nine digits and ignores the rest.
    let mut nsec: i64 = 0;
    if p.rest().len() >= 2 && matches!(p.rest()[0], b'.' | b',') && p.rest()[1].is_ascii_digit() {
        p.i += 1;
        let start = p.i;
        while p.i < b.len() && b[p.i].is_ascii_digit() {
            p.i += 1;
        }
        let digits = &b[start..p.i];
        for k in 0..9 {
            nsec = nsec * 10 + digits.get(k).map_or(0, |d| i64::from(d - b'0'));
        }
    }

    // stdISO8601ColonTZ: "Z", or "+hh:mm" / "-hh:mm" with hh <= 24 and
    // mm <= 60 (Go's general parser allows both bounds).
    let offset_secs: i64 = if p.rest().first() == Some(&b'Z') {
        p.i += 1;
        0
    } else {
        let r = p.rest();
        if r.len() < 6 || r[3] != b':' {
            return None;
        }
        let two = |x: &[u8]| -> Option<i64> {
            (x[0].is_ascii_digit() && x[1].is_ascii_digit())
                .then(|| i64::from(x[0] - b'0') * 10 + i64::from(x[1] - b'0'))
        };
        let hh = two(&r[1..3])?;
        let mm = two(&r[4..6])?;
        if hh > 24 || mm > 60 {
            return None;
        }
        let off = (hh * 60 + mm) * 60;
        let off = match r[0] {
            b'+' => off,
            b'-' => -off,
            _ => return None,
        };
        p.i += 6;
        off
    };
    if !p.rest().is_empty() {
        return None;
    }
    if day < 1 || day > days_in(month, year) {
        return None;
    }

    let days = days_from_civil(year, month, day);
    let secs = days * 86_400 + hour * 3_600 + min * 60 + sec - offset_secs;
    Some(secs * 1_000 + nsec / 1_000_000)
}

struct Cursor<'a> {
    b: &'a [u8],
    i: usize,
}

impl Cursor<'_> {
    fn rest(&self) -> &[u8] {
        &self.b[self.i..]
    }

    fn literal(&mut self, c: u8) -> Option<()> {
        (self.rest().first() == Some(&c)).then(|| self.i += 1)
    }

    fn fixed_digits(&mut self, n: usize) -> Option<i64> {
        let r = self.rest();
        if r.len() < n || !r[..n].iter().all(u8::is_ascii_digit) {
            return None;
        }
        let v = r[..n]
            .iter()
            .fold(0i64, |acc, d| acc * 10 + i64::from(d - b'0'));
        self.i += n;
        Some(v)
    }

    /// Go `getnum(s, fixed)`: two digits, or one when not `fixed` and the
    /// second byte is not a digit.
    fn num(&mut self, fixed: bool) -> Option<i64> {
        let r = self.rest();
        if !r.first()?.is_ascii_digit() {
            return None;
        }
        if !r.get(1).is_some_and(u8::is_ascii_digit) {
            if fixed {
                return None;
            }
            return self.fixed_digits(1);
        }
        self.fixed_digits(2)
    }
}

fn is_leap(year: i64) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

fn days_in(month: i64, year: i64) -> i64 {
    match month {
        2 if is_leap(year) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Days since 1970-01-01 of a proleptic Gregorian date (Howard Hinnant's
/// `days_from_civil`).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Expected values captured from Go 1.26:
    /// `t, err := time.Parse(time.RFC3339, s); t.UnixMilli()`.
    #[test]
    fn matches_go_time_parse_rfc3339() {
        let cases: &[(&str, Option<i64>)] = &[
            ("2024-01-02T03:04:05Z", Some(1704164645000)),
            ("2020-01-01T00:00:00Z", Some(1577836800000)),
            ("2999-01-01T00:00:00Z", Some(32472144000000)),
            ("2024-01-02T03:04:05.123Z", Some(1704164645123)),
            ("2024-01-02T03:04:05.123456789123Z", Some(1704164645123)),
            ("2024-01-02T03:04:05,5Z", Some(1704164645500)),
            ("2024-01-02T3:04:05Z", Some(1704164645000)),
            ("2024-01-02T03:04:05+05:30", Some(1704144845000)),
            ("2024-01-02T03:04:05-08:00", Some(1704193445000)),
            ("2024-01-02T03:04:05+24:00", Some(1704078245000)),
            ("2024-01-02T03:04:05+25:00", None),
            ("2024-01-02T03:04:05+05:60", Some(1704143045000)),
            ("2024-01-02T03:04:05+05:61", None),
            ("2024-02-29T00:00:00Z", Some(1709164800000)),
            ("2023-02-29T00:00:00Z", None),
            ("2024-13-01T00:00:00Z", None),
            ("2024-01-02t03:04:05Z", None),
            ("2024-01-02T03:04:05", None),
            ("2024-01-02T24:00:00Z", None),
            ("2024-01-02T03:60:00Z", None),
            ("2024-01-02T03:04:60Z", None),
            ("0000-01-01T00:00:00Z", Some(-62167219200000)),
            ("1969-12-31T23:59:59.999Z", Some(-1)),
            ("2024-01-02T03:04:05Zjunk", None),
            ("2024-1-02T03:04:05Z", None),
            ("2024-01-02 03:04:05Z", None),
            ("2024-01-02T03:04:05.Z", None),
            ("24-01-02T03:04:05Z", None),
            ("2024-01-02T03:04:05+0530", None),
            ("1700000000000", None),
            ("", None),
        ];
        for (s, want) in cases {
            assert_eq!(parse_rfc3339_millis(s), *want, "{s:?}");
        }
    }
}

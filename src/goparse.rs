//! Go `strconv.ParseFloat(s, 64)`, reproduced exactly (plan sections 6.6
//! and 6.7).
//!
//! Stored doubles and (from milestone 3b) ENV_VAR doubles are parsed the way
//! sdk-go parses them, so the same input installs or fails the same way in
//! every SDK. Rust's `f64::from_str` differs: it has no hex floats, no `_`
//! digit separators, accepts `+nan`, and returns `Ok(inf)` on overflow where
//! Go reports `ErrRange`.
//!
//! The grammar check is a port of Go's `special`, `readFloat` and
//! `underscoreOK` (`strconv/atof.go`, `strconv/atoi.go`). Decimal values are
//! then converted by `f64::from_str`, which, like Go, rounds correctly, so
//! the bits agree. Hex values go through a port of Go's `atofHex`.

/// Why a string is not a Go float.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ParseFloatError {
    /// Not Go float syntax (`strconv.ErrSyntax`).
    Syntax,
    /// Well formed but beyond the `f64` range (`strconv.ErrRange`). Go
    /// returns +/-Inf with this error; callers treat it as a failure.
    Range,
}

/// Parses `s` exactly as Go's `strconv.ParseFloat(s, 64)` does.
pub(crate) fn parse_float(s: &str) -> Result<f64, ParseFloatError> {
    if let Some((f, n)) = special(s.as_bytes()) {
        return if n == s.len() {
            Ok(f)
        } else {
            Err(ParseFloatError::Syntax)
        };
    }
    let r = read_float(s.as_bytes()).ok_or(ParseFloatError::Syntax)?;
    if r.consumed != s.len() {
        return Err(ParseFloatError::Syntax);
    }
    if r.hex {
        return atof_hex(r.mantissa, r.exp, r.neg, r.trunc);
    }
    // Decimal: the grammar is Go's and already checked. Rust's parser rounds
    // correctly, as Go's does, once the `_` separators are gone.
    let cleaned: String = s.chars().filter(|&c| c != '_').collect();
    let f: f64 = cleaned.parse().map_err(|_| ParseFloatError::Syntax)?;
    if f.is_infinite() {
        // Go's special values are handled above, so an infinity here is an
        // overflow.
        return Err(ParseFloatError::Range);
    }
    Ok(f)
}

/// Go's `special`: `[+-]inf`, `[+-]infinity` and `nan`, any case. Returns
/// the value and how many bytes it used.
fn special(s: &[u8]) -> Option<(f64, usize)> {
    let first = *s.first()?;
    let (sign, nsign, rest) = match first {
        b'+' => (1.0, 1, &s[1..]),
        b'-' => (-1.0, 1, &s[1..]),
        _ => (1.0, 0, s),
    };
    let c = rest.first().map(u8::to_ascii_lowercase);
    if nsign == 1 || c == Some(b'i') {
        let mut n = common_prefix_len_ignore_case(rest, b"infinity");
        if 3 < n && n < 8 {
            n = 3;
        }
        if n == 3 || n == 8 {
            return Some((sign * f64::INFINITY, nsign + n));
        }
        return None;
    }
    if c == Some(b'n') && common_prefix_len_ignore_case(rest, b"nan") == 3 {
        return Some((f64::NAN, 3));
    }
    None
}

fn common_prefix_len_ignore_case(s: &[u8], prefix: &[u8]) -> usize {
    s.iter()
        .zip(prefix)
        .take_while(|(a, b)| a.to_ascii_lowercase() == **b)
        .count()
}

/// What Go's `readFloat` returns when it succeeds.
struct ReadFloat {
    mantissa: u64,
    exp: i64,
    neg: bool,
    trunc: bool,
    hex: bool,
    consumed: usize,
}

/// Port of Go's `readFloat`.
fn read_float(s: &[u8]) -> Option<ReadFloat> {
    let mut i = 0;
    let mut neg = false;
    if let Some(&c) = s.first() {
        if c == b'+' {
            i += 1;
        } else if c == b'-' {
            neg = true;
            i += 1;
        }
    }

    let mut base: u64 = 10;
    let mut max_mant_digits = 19;
    let mut exp_char = b'e';
    let mut hex = false;
    if i + 2 < s.len() && s[i] == b'0' && s[i + 1].eq_ignore_ascii_case(&b'x') {
        base = 16;
        max_mant_digits = 16;
        i += 2;
        exp_char = b'p';
        hex = true;
    }

    let mut underscores = false;
    let mut sawdot = false;
    let mut sawdigits = false;
    let mut nd: i64 = 0;
    let mut nd_mant: i64 = 0;
    let mut dp: i64 = 0;
    let mut mantissa: u64 = 0;
    let mut trunc = false;
    while i < s.len() {
        let c = s[i];
        let lower = c.to_ascii_lowercase();
        if c == b'_' {
            underscores = true;
        } else if c == b'.' {
            if sawdot {
                break;
            }
            sawdot = true;
            dp = nd;
        } else if c.is_ascii_digit() {
            sawdigits = true;
            if c == b'0' && nd == 0 {
                // Leading zeros.
                dp -= 1;
            } else {
                nd += 1;
                if nd_mant < max_mant_digits {
                    mantissa = mantissa * base + u64::from(c - b'0');
                    nd_mant += 1;
                } else if c != b'0' {
                    trunc = true;
                }
            }
        } else if base == 16 && (b'a'..=b'f').contains(&lower) {
            sawdigits = true;
            nd += 1;
            if nd_mant < max_mant_digits {
                mantissa = mantissa * 16 + u64::from(lower - b'a' + 10);
                nd_mant += 1;
            } else {
                trunc = true;
            }
        } else {
            break;
        }
        i += 1;
    }
    if !sawdigits {
        return None;
    }
    if !sawdot {
        dp = nd;
    }
    if base == 16 {
        dp *= 4;
        nd_mant *= 4;
    }

    if i < s.len() && s[i].to_ascii_lowercase() == exp_char {
        i += 1;
        if i >= s.len() {
            return None;
        }
        let mut esign = 1;
        if s[i] == b'+' {
            i += 1;
        } else if s[i] == b'-' {
            i += 1;
            esign = -1;
        }
        if i >= s.len() || !s[i].is_ascii_digit() {
            return None;
        }
        let mut e: i64 = 0;
        while i < s.len() && (s[i].is_ascii_digit() || s[i] == b'_') {
            if s[i] == b'_' {
                underscores = true;
            } else if e < 10000 {
                e = e * 10 + i64::from(s[i] - b'0');
            }
            i += 1;
        }
        dp += e * esign;
    } else if base == 16 {
        // A hex mantissa needs a 'p' exponent.
        return None;
    }

    let exp = if mantissa != 0 { dp - nd_mant } else { 0 };
    if underscores && !underscore_ok(&s[..i]) {
        return None;
    }
    Some(ReadFloat {
        mantissa,
        exp,
        neg,
        trunc,
        hex,
        consumed: i,
    })
}

/// Port of Go's `underscoreOK`: `_` only between digits, or between a base
/// prefix and a digit.
fn underscore_ok(s: &[u8]) -> bool {
    // '^' start, '0' digit or base prefix, '_' underscore, '!' other.
    let mut saw = b'^';
    let mut s = s;
    if let Some(&c) = s.first() {
        if c == b'-' || c == b'+' {
            s = &s[1..];
        }
    }
    let mut i = 0;
    let mut hex = false;
    if s.len() >= 2 && s[0] == b'0' && matches!(s[1].to_ascii_lowercase(), b'b' | b'o' | b'x') {
        i = 2;
        saw = b'0';
        hex = s[1].eq_ignore_ascii_case(&b'x');
    }
    while i < s.len() {
        let c = s[i];
        if c.is_ascii_digit() || hex && (b'a'..=b'f').contains(&c.to_ascii_lowercase()) {
            saw = b'0';
        } else if c == b'_' {
            if saw != b'0' {
                return false;
            }
            saw = b'_';
        } else {
            if saw == b'_' {
                return false;
            }
            saw = b'!';
        }
        i += 1;
    }
    saw != b'_'
}

/// Port of Go's `atofHex` for `float64` (52 mantissa bits, 11 exponent
/// bits, bias -1023), including its rounding and its denormal loop.
fn atof_hex(mut mantissa: u64, exp: i64, neg: bool, trunc: bool) -> Result<f64, ParseFloatError> {
    const MANTBITS: u32 = 52;
    const EXPBITS: u32 = 11;
    const BIAS: i64 = -1023;
    let max_exp: i64 = (1 << EXPBITS) + BIAS - 2;
    let min_exp: i64 = BIAS + 1;
    let mut exp = exp + i64::from(MANTBITS);

    while mantissa != 0 && mantissa >> (MANTBITS + 2) == 0 {
        mantissa <<= 1;
        exp -= 1;
    }
    if trunc {
        mantissa |= 1;
    }
    while mantissa >> (1 + MANTBITS + 2) != 0 {
        mantissa = (mantissa >> 1) | (mantissa & 1);
        exp += 1;
    }

    // Denormalize when the exponent is too small (the -2 is for the
    // rounding bits).
    while mantissa > 1 && exp < min_exp - 2 {
        mantissa = (mantissa >> 1) | (mantissa & 1);
        exp += 1;
    }

    // Round using the two bottom bits, to even.
    let mut round = mantissa & 3;
    mantissa >>= 2;
    round |= mantissa & 1;
    exp += 2;
    if round == 3 {
        mantissa += 1;
        if mantissa == 1 << (1 + MANTBITS) {
            mantissa >>= 1;
            exp += 1;
        }
    }

    if mantissa >> MANTBITS == 0 {
        // Denormal or zero.
        exp = BIAS;
    }
    if exp > max_exp {
        return Err(ParseFloatError::Range);
    }

    let mut bits = mantissa & ((1 << MANTBITS) - 1);
    // In range here: BIAS <= exp <= max_exp, so exp - BIAS fits 11 bits.
    bits |= (((exp - BIAS) as u64) & ((1 << EXPBITS) - 1)) << MANTBITS;
    if neg {
        bits |= 1 << 63;
    }
    Ok(f64::from_bits(bits))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// (input, outcome, f64 bits) captured from Go 1.26
    /// `strconv.ParseFloat(s, 64)`. Outcome is "ok", "syntax" or "range".
    /// Bits are only compared for "ok" rows ("NaN" for any NaN).
    const GO_VECTORS: &[(&str, &str, &str)] = &[
        ("", "syntax", "0x0000000000000000"),
        ("1", "ok", "0x3ff0000000000000"),
        ("-1", "ok", "0xbff0000000000000"),
        ("+1", "ok", "0x3ff0000000000000"),
        ("1.5", "ok", "0x3ff8000000000000"),
        (".5", "ok", "0x3fe0000000000000"),
        ("5.", "ok", "0x4014000000000000"),
        (".", "syntax", "0x0000000000000000"),
        ("+.5", "ok", "0x3fe0000000000000"),
        ("-.5e1", "ok", "0xc014000000000000"),
        ("1e5", "ok", "0x40f86a0000000000"),
        ("1E+5", "ok", "0x40f86a0000000000"),
        ("1e-5", "ok", "0x3ee4f8b588e368f1"),
        ("1e", "syntax", "0x0000000000000000"),
        ("1e+", "syntax", "0x0000000000000000"),
        ("e5", "syntax", "0x0000000000000000"),
        ("1_000", "ok", "0x408f400000000000"),
        ("1_000.5", "ok", "0x408f440000000000"),
        ("1__0", "syntax", "0x0000000000000000"),
        ("_1", "syntax", "0x0000000000000000"),
        ("1_", "syntax", "0x0000000000000000"),
        ("0x1p-2", "ok", "0x3fd0000000000000"),
        ("0X1P+2", "ok", "0x4010000000000000"),
        ("0x1.8p1", "ok", "0x4008000000000000"),
        ("0x1", "syntax", "0x0000000000000000"),
        ("0x.8p1", "ok", "0x3ff0000000000000"),
        ("0x_1p0", "ok", "0x3ff0000000000000"),
        ("0x1_0p0", "ok", "0x4030000000000000"),
        ("0x1.fffffffffffff8p1023", "range", "0x7ff0000000000000"),
        ("0x1p1024", "range", "0x7ff0000000000000"),
        ("0x1p-1074", "ok", "0x0000000000000001"),
        ("0x1p-1075", "ok", "0x0000000000000000"),
        ("0x1.8p-1075", "ok", "0x0000000000000001"),
        ("0x3p-1076", "ok", "0x0000000000000001"),
        ("inf", "ok", "0x7ff0000000000000"),
        ("Inf", "ok", "0x7ff0000000000000"),
        ("+inf", "ok", "0x7ff0000000000000"),
        ("-Infinity", "ok", "0xfff0000000000000"),
        ("infinity", "ok", "0x7ff0000000000000"),
        ("INFINITY", "ok", "0x7ff0000000000000"),
        ("infin", "syntax", "0x0000000000000000"),
        ("nan", "ok", "NaN"),
        ("NaN", "ok", "NaN"),
        ("+nan", "syntax", "0x0000000000000000"),
        ("-nan", "syntax", "0x0000000000000000"),
        ("nana", "syntax", "0x0000000000000000"),
        ("1e400", "range", "0x7ff0000000000000"),
        ("-1e400", "range", "0xfff0000000000000"),
        ("1e-400", "ok", "0x0000000000000000"),
        ("1.7976931348623157e308", "ok", "0x7fefffffffffffff"),
        ("1.7976931348623159e308", "range", "0x7ff0000000000000"),
        ("4.9e-324", "ok", "0x0000000000000001"),
        ("2e-324", "ok", "0x0000000000000000"),
        ("3e-324", "ok", "0x0000000000000001"),
        (" 1", "syntax", "0x0000000000000000"),
        ("1 ", "syntax", "0x0000000000000000"),
        ("0x", "syntax", "0x0000000000000000"),
        ("0xp1", "syntax", "0x0000000000000000"),
        ("1.2.3", "syntax", "0x0000000000000000"),
        ("00012", "ok", "0x4028000000000000"),
        ("0012.5e0_1", "ok", "0x405f400000000000"),
        ("1e1_0", "ok", "0x4202a05f20000000"),
        ("0b101", "syntax", "0x0000000000000000"),
        ("0o7", "syntax", "0x0000000000000000"),
        ("12345678901234567890123456789", "ok", "0x45c3f20d99235f65"),
        ("0.1", "ok", "0x3fb999999999999a"),
        ("3.14", "ok", "0x40091eb851eb851f"),
        ("-0", "ok", "0x8000000000000000"),
        ("-0.0", "ok", "0x8000000000000000"),
        ("0x0p0", "ok", "0x0000000000000000"),
        ("0x1p", "syntax", "0x0000000000000000"),
        ("0x1.p1", "ok", "0x4000000000000000"),
        ("0x.p1", "syntax", "0x0000000000000000"),
        ("1.e3", "ok", "0x408f400000000000"),
        // Second capture (also checked against Go 1.26): long hex mantissas (truncation and sticky bit),
        // huge exponents, underscores around dots and signs.
        ("0x1.00000000000008p0", "ok", "0x3ff0000000000000"),
        ("0x1.00000000000008000001p0", "ok", "0x3ff0000000000001"),
        ("0x1.00000000000018p0", "ok", "0x3ff0000000000002"),
        ("0x123456789abcdef0123p0", "ok", "0x44723456789abcdf"),
        ("0xFFFFFFFFFFFFFFFFFFp-8", "ok", "0x43f0000000000000"),
        ("1e99999999999", "range", "0x7ff0000000000000"),
        ("0e99999999999", "ok", "0x0000000000000000"),
        ("1e-99999999999", "ok", "0x0000000000000000"),
        ("0x1p99999999", "range", "0x7ff0000000000000"),
        ("0x1p-99999999", "ok", "0x0000000000000000"),
        ("1_0.5", "ok", "0x4025000000000000"),
        ("1._5", "syntax", "0x0000000000000000"),
        ("1_.5", "syntax", "0x0000000000000000"),
        ("-_1", "syntax", "0x0000000000000000"),
        ("+0x1p0", "ok", "0x3ff0000000000000"),
        ("-0x1p0", "ok", "0xbff0000000000000"),
        ("1e_1", "syntax", "0x0000000000000000"),
        ("0x1p_1", "syntax", "0x0000000000000000"),
        ("0x1p1_0", "ok", "0x4090000000000000"),
        ("0x1e", "syntax", "0x0000000000000000"),
        ("0x1ep1", "ok", "0x404e000000000000"),
        ("Infinityx", "syntax", "0x0000000000000000"),
        ("+-1", "syntax", "0x0000000000000000"),
        ("1٣", "syntax", "0x0000000000000000"),
        (
            "0.000000000000000000000000000000000000001e-300",
            "ok",
            "0x0000000000000000",
        ),
        ("2.2250738585072011e-308", "ok", "0x000fffffffffffff"),
        ("0x0.0000000000001p-1022", "ok", "0x0000000000000001"),
        ("0x1.0000000000000fp-1022", "ok", "0x0010000000000001"),
    ];

    #[test]
    fn matches_go_parse_float() {
        let mut failures = Vec::new();
        for (input, outcome, bits) in GO_VECTORS {
            let got = parse_float(input);
            let ok = match (*outcome, got) {
                ("ok", Ok(f)) if *bits == "NaN" => f.is_nan(),
                ("ok", Ok(f)) => format!("{:#018x}", f.to_bits()) == *bits,
                ("syntax", Err(ParseFloatError::Syntax)) => true,
                ("range", Err(ParseFloatError::Range)) => true,
                _ => false,
            };
            if !ok {
                failures.push(format!("{input:?}: want {outcome} {bits}, got {got:?}"));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }
}

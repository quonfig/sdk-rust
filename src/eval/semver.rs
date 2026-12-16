//! Semantic versions for the `PROP_SEMVER_*` operators, ported from
//! `sdk-go/evalcore/semver.go`.
//!
//! SemVer 2.0 plus the abbreviated forms `x` and `x.y`, read as `x.0.0` and
//! `x.y.0`. Prerelease and build metadata need the full `x.y.z` form, and a
//! `v` prefix is not a version. Hand-written rather than the `semver`
//! crate, which rejects the abbreviated forms (plan section 4).

use std::cmp::Ordering;

/// A parsed version.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SemVer {
    major: i64,
    minor: i64,
    patch: i64,
    prerelease: Box<str>,
    build: Box<str>,
}

impl SemVer {
    /// Go `ParseSemverQuietly`: `None` for anything Go rejects.
    pub(crate) fn parse(s: &str) -> Option<Self> {
        // The build metadata only follows a full x.y.z, so split it off
        // first; a '+' anywhere else fails the core grammar below.
        let (core, build) = match s.split_once('+') {
            Some((c, b)) => (c, Some(b)),
            None => (s, None),
        };
        // '-' starts the prerelease, which may itself contain '-'.
        let (nums, pre) = match core.split_once('-') {
            Some((n, p)) => (n, Some(p)),
            None => (core, None),
        };
        let parts: Vec<&str> = nums.split('.').collect();
        if parts.is_empty() || parts.len() > 3 {
            return None;
        }
        if (pre.is_some() || build.is_some()) && parts.len() != 3 {
            return None;
        }
        let mut n = [0i64; 3];
        for (i, part) in parts.iter().enumerate() {
            n[i] = numeric_component(part)?;
        }
        if let Some(pre) = pre {
            if !pre.split('.').all(valid_prerelease_identifier) {
                return None;
            }
        }
        if let Some(build) = build {
            if !build.split('.').all(valid_build_identifier) {
                return None;
            }
        }
        Some(Self {
            major: n[0],
            minor: n[1],
            patch: n[2],
            prerelease: pre.unwrap_or_default().into(),
            build: build.unwrap_or_default().into(),
        })
    }

    /// Go `SemanticVersion.Compare`. Build metadata is ignored.
    pub(crate) fn compare(&self, other: &Self) -> Ordering {
        self.major
            .cmp(&other.major)
            .then(self.minor.cmp(&other.minor))
            .then(self.patch.cmp(&other.patch))
            .then_with(|| compare_prerelease(&self.prerelease, &other.prerelease))
    }
}

impl std::fmt::Display for SemVer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)?;
        if !self.prerelease.is_empty() {
            write!(f, "-{}", self.prerelease)?;
        }
        if !self.build.is_empty() {
            write!(f, "+{}", self.build)?;
        }
        Ok(())
    }
}

/// `0|[1-9]\d*` that fits Go's `int` (Atoi overflow is an error).
fn numeric_component(s: &str) -> Option<i64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) || (s.len() > 1 && s.starts_with('0'))
    {
        return None;
    }
    s.parse().ok()
}

fn is_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'-'
}

/// `0|[1-9]\d*|\d*[a-zA-Z-][0-9a-zA-Z-]*`.
fn valid_prerelease_identifier(s: &str) -> bool {
    if s.is_empty() || !s.bytes().all(is_ident_char) {
        return false;
    }
    if s.bytes().all(|b| b.is_ascii_digit()) {
        return s == "0" || !s.starts_with('0');
    }
    true
}

/// `[0-9a-zA-Z-]+`.
fn valid_build_identifier(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(is_ident_char)
}

/// Go `strconv.Atoi`: an optional sign, then digits, within `int`.
fn go_atoi(s: &str) -> Option<i64> {
    let digits = s.strip_prefix(['+', '-']).unwrap_or(s);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

fn compare_prerelease_identifiers(a: &str, b: &str) -> Ordering {
    match (go_atoi(a), go_atoi(b)) {
        (Some(x), Some(y)) => x.cmp(&y),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => a.cmp(b),
    }
}

/// Go `comparePreRelease`: no prerelease ranks above any prerelease.
fn compare_prerelease(a: &str, b: &str) -> Ordering {
    match (a.is_empty(), b.is_empty()) {
        (true, true) => return Ordering::Equal,
        (true, false) => return Ordering::Greater,
        (false, true) => return Ordering::Less,
        (false, false) => {}
    }
    let ia: Vec<&str> = a.split('.').collect();
    let ib: Vec<&str> = b.split('.').collect();
    for (x, y) in ia.iter().zip(&ib) {
        let c = compare_prerelease_identifiers(x, y);
        if c != Ordering::Equal {
            return c;
        }
    }
    ia.len().cmp(&ib.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Port of `TestParseSemverAbbreviated` (`evalcore/canonical_string_test.go`).
    #[test]
    fn parses_abbreviated_versions() {
        for (input, want) in [
            ("2", "2.0.0"),
            ("2.0", "2.0.0"),
            ("4.1", "4.1.0"),
            ("0", "0.0.0"),
            ("2.0.0", "2.0.0"),
            ("1.0.0-beta.1", "1.0.0-beta.1"),
            ("1.0.0+b.5", "1.0.0+b.5"),
        ] {
            let sv = SemVer::parse(input).unwrap_or_else(|| panic!("{input:?} should parse"));
            assert_eq!(sv.to_string(), want, "{input:?}");
        }
        for input in [
            "v2.0.0", "v2", "2.", "2.0.", "02", "2.01", "2-beta", "2.0-beta", "2+b", "2.0.0.0", "",
            "x",
        ] {
            assert_eq!(SemVer::parse(input), None, "{input:?} should not parse");
        }
        let two = SemVer::parse("2").unwrap();
        let full = SemVer::parse("2.0.0").unwrap();
        assert_eq!(two.compare(&full), Ordering::Equal);
    }

    #[test]
    fn rejects_what_the_go_pattern_rejects() {
        for input in [
            "1.0.0-",
            "1.0.0-01",
            "1.0.0-a..b",
            "1.0.0+",
            "1.0.0+a_b",
            "1.0.0-be_ta",
            "99999999999999999999.0.0",
            " 1.0.0",
            "1.0.0 ",
            "\u{0661}.0.0",
        ] {
            assert_eq!(SemVer::parse(input), None, "{input:?} should not parse");
        }
        for input in [
            "1.0.0-0a",
            "1.0.0--1",
            "1.0.0-x-y",
            "1.0.0-0",
            "1.0.0-a+b-c.d",
        ] {
            assert!(SemVer::parse(input).is_some(), "{input:?} should parse");
        }
    }

    #[test]
    fn orders_like_semver_2() {
        let order = [
            "1.0.0-alpha",
            "1.0.0-alpha.1",
            "1.0.0-alpha.beta",
            "1.0.0-beta",
            "1.0.0-beta.2",
            "1.0.0-beta.11",
            "1.0.0-rc.1",
            "1.0.0",
            "1.0.1",
            "1.1.0",
            "2.0.0",
        ];
        for w in order.windows(2) {
            let a = SemVer::parse(w[0]).unwrap();
            let b = SemVer::parse(w[1]).unwrap();
            assert_eq!(a.compare(&b), Ordering::Less, "{} < {}", w[0], w[1]);
            assert_eq!(b.compare(&a), Ordering::Greater, "{} > {}", w[1], w[0]);
        }
        // Build metadata does not affect precedence.
        let a = SemVer::parse("1.0.0+a").unwrap();
        let b = SemVer::parse("1.0.0+b").unwrap();
        assert_eq!(a.compare(&b), Ordering::Equal);
        // Go's isNumeric is Atoi, which takes a sign: "-1" is numeric -1.
        let a = SemVer::parse("1.0.0--1").unwrap();
        let b = SemVer::parse("1.0.0-0").unwrap();
        assert_eq!(a.compare(&b), Ordering::Less);
    }
}

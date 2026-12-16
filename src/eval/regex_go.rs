//! Compiles a `PROP_MATCHES` pattern so it matches what Go's `regexp`
//! matches (plan section 6.7, "Regex dialect").
//!
//! Both engines are RE2-family, but they disagree in a few places that a
//! legacy pattern can reach (the ITD dialect rejects these at write time,
//! `tests/regex/dialect.yaml`, but SDKs still compile and search what is
//! stored):
//!
//! - `\d \w \s` and their negations are ASCII in Go and Unicode in the
//!   `regex` crate; `\s` in Go is `[\t\n\f\r ]` (no `\v`). They are
//!   rewritten to explicit ASCII classes. `\b \B` become `(?-u:\b)`.
//! - Go reads `\Q...\E` as literal text; `regex` has no such escape.
//! - Go reads a `{` that does not start a valid `{n}`, `{n,}` or `{n,m}` as
//!   a literal; `regex` rejects it. Go rejects counts above 1000.
//! - Inside a class, Go reads `[` (other than `[:name:]`), `&` and `~` as
//!   literals; `regex` reads nested classes and `&&`/`~~` set operations.
//!
//! A small scanner does the rewrite rather than the `regex-syntax` parser,
//! which would be a new direct dependency. A pattern either engine rejects
//! compiles to `Err`, which makes both operators false, as in Go.

use regex::Regex;

/// Go's limit on a repeat count (`syntax.maxRepeat` checks).
const MAX_REPEAT: u32 = 1000;

/// Compiles `pattern` with Go `regexp` semantics. `Err(())` when Go or the
/// `regex` crate rejects it.
pub(crate) fn compile(pattern: &str) -> Result<Regex, ()> {
    let rewritten = rewrite(pattern)?;
    Regex::new(&rewritten).map_err(|_| ())
}

/// Rewrites a Go pattern into an equivalent `regex` crate pattern.
pub(crate) fn rewrite(pattern: &str) -> Result<String, ()> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut out = String::with_capacity(pattern.len() + 8);
    let mut in_class = false;
    // True right after `[` or `[^`, where a `]` is a literal.
    let mut class_start = false;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '\\' {
            let Some(&next) = chars.get(i + 1) else {
                return Err(()); // trailing backslash
            };
            class_start = false;
            i += 2;
            match next {
                'd' | 'D' | 'w' | 'W' | 's' | 'S' => {
                    let (set, negated) = match next {
                        'd' => ("0-9", false),
                        'D' => ("0-9", true),
                        'w' => ("0-9A-Za-z_", false),
                        'W' => ("0-9A-Za-z_", true),
                        's' => (r"\t\n\x0C\r ", false),
                        _ => (r"\t\n\x0C\r ", true),
                    };
                    // A nested class works both inside and outside a class.
                    out.push('[');
                    if negated {
                        out.push('^');
                    }
                    out.push_str(set);
                    out.push(']');
                }
                'b' | 'B' if !in_class => {
                    out.push_str("(?-u:\\");
                    out.push(next);
                    out.push(')');
                }
                'Q' => {
                    // Literal text up to \E or the end of the pattern.
                    while i < chars.len() {
                        if chars[i] == '\\' && chars.get(i + 1) == Some(&'E') {
                            i += 2;
                            break;
                        }
                        push_literal(&mut out, chars[i]);
                        i += 1;
                    }
                }
                _ => {
                    out.push('\\');
                    out.push(next);
                }
            }
            continue;
        }

        if in_class {
            match c {
                ']' if !class_start => {
                    in_class = false;
                    out.push(']');
                }
                ']' => out.push_str("\\]"),
                '[' if chars.get(i + 1) == Some(&':') => {
                    // A POSIX class [:name:] or [:^name:]: copy it through.
                    let end = (i + 2..chars.len().saturating_sub(1))
                        .find(|&j| chars[j] == ':' && chars[j + 1] == ']');
                    match end {
                        Some(j) => {
                            out.extend(&chars[i..j + 2]);
                            i = j + 2;
                            class_start = false;
                            continue;
                        }
                        None => out.push_str("\\["),
                    }
                }
                '[' | '&' | '~' => {
                    out.push('\\');
                    out.push(c);
                }
                _ => out.push(c),
            }
            class_start = false;
            i += 1;
            continue;
        }

        match c {
            '[' => {
                in_class = true;
                class_start = true;
                out.push('[');
                if chars.get(i + 1) == Some(&'^') {
                    out.push('^');
                    i += 1;
                }
            }
            '{' => match go_repeat(&chars[i..]) {
                Some((len, min, max)) => {
                    if min > MAX_REPEAT || max.is_some_and(|m| m > MAX_REPEAT || m < min) {
                        return Err(());
                    }
                    out.extend(&chars[i..i + len]);
                    i += len;
                    continue;
                }
                None => out.push_str("\\{"),
            },
            '}' => out.push_str("\\}"),
            _ => out.push(c),
        }
        i += 1;
    }
    Ok(out)
}

/// Escapes `c` if it is a regex metacharacter.
fn push_literal(out: &mut String, c: char) {
    let mut buf = [0u8; 4];
    out.push_str(&regex::escape(c.encode_utf8(&mut buf)));
}

/// Go `parseRepeat` on text starting at `{`: `{n}`, `{n,}` or `{n,m}` with
/// decimal digits. Returns (length in chars, min, max) where max `None` is
/// unbounded and an exact count has max == min. A count too large for
/// `u32` reads as over the limit.
fn go_repeat(s: &[char]) -> Option<(usize, u32, Option<u32>)> {
    let mut i = 1;
    let num = |i: &mut usize| -> Option<u32> {
        let start = *i;
        while s.get(*i).is_some_and(char::is_ascii_digit) {
            *i += 1;
        }
        if *i == start {
            return None;
        }
        let text: String = s[start..*i].iter().collect();
        Some(text.parse().unwrap_or(u32::MAX))
    };
    let min = num(&mut i)?;
    let max = if s.get(i) == Some(&',') {
        i += 1;
        if s.get(i) == Some(&'}') {
            None
        } else {
            Some(num(&mut i)?)
        }
    } else {
        Some(min)
    };
    (s.get(i) == Some(&'}')).then_some((i + 1, min, max))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_match(pattern: &str, s: &str) -> Option<bool> {
        compile(pattern).ok().map(|re| re.is_match(s))
    }

    /// Go's perl classes are ASCII: `\d` does not match Arabic-Indic digits
    /// and `\w` does not match accented letters (Go 1.26:
    /// `regexp.MustCompile(`\d`).MatchString("\u0661")` is false).
    #[test]
    fn perl_classes_are_ascii_like_go() {
        assert_eq!(is_match(r"^\d+$", "123"), Some(true));
        assert_eq!(is_match(r"^\d+$", "\u{0661}\u{0662}"), Some(false));
        assert_eq!(is_match(r"^\w+$", "abc_1"), Some(true));
        assert_eq!(is_match(r"^\w+$", "caf\u{e9}"), Some(false));
        assert_eq!(is_match(r"^\D$", "\u{0661}"), Some(true));
        assert_eq!(is_match(r"^\W$", "\u{e9}"), Some(true));
        // Go's \s has no \v.
        assert_eq!(is_match(r"^\s$", "\t"), Some(true));
        assert_eq!(is_match(r"^\s$", "\u{0b}"), Some(false));
        assert_eq!(is_match(r"^\s$", "\u{a0}"), Some(false));
        assert_eq!(is_match(r"^\S$", "\u{0b}"), Some(true));
        // Inside a class too.
        assert_eq!(is_match(r"^[\d.]+$", "1.2"), Some(true));
        assert_eq!(is_match(r"^[\d.]+$", "\u{0661}"), Some(false));
        assert_eq!(is_match(r"^[^\d]$", "a"), Some(true));
        assert_eq!(is_match(r"^[^\d]$", "5"), Some(false));
        // ASCII word boundary: an accented letter is not a word character.
        assert_eq!(is_match(r"\bcaf\b", "caf\u{e9}"), Some(true));
        assert_eq!(is_match(r"\bcaf\b", "cafe"), Some(false));
    }

    #[test]
    fn go_literals_the_regex_crate_would_reject() {
        // A brace that is not a repeat is literal in Go.
        assert_eq!(is_match(r"^a{x}$", "a{x}"), Some(true));
        assert_eq!(is_match(r"^{}$", "{}"), Some(true));
        assert_eq!(is_match(r"^a{,3}$", "a{,3}"), Some(true));
        assert_eq!(is_match(r"^a{2}$", "aa"), Some(true));
        assert_eq!(is_match(r"^a{2,}$", "aaa"), Some(true));
        assert_eq!(is_match(r"^a{1,2}$", "aaa"), Some(false));
        // \Q..\E is literal text.
        assert_eq!(is_match(r"^\Qa.b*\E$", "a.b*"), Some(true));
        assert_eq!(is_match(r"^\Qa.b*\E$", "axb"), Some(false));
        assert_eq!(is_match(r"^\Qa.b", "a.b"), Some(true));
        // In a class, [ & ~ are literals; [:alpha:] is a POSIX class.
        assert_eq!(is_match(r"^[[]$", "["), Some(true));
        assert_eq!(is_match(r"^[a&&b]+$", "a&b"), Some(true));
        assert_eq!(is_match(r"^[~~]$", "~"), Some(true));
        assert_eq!(is_match(r"^[[:alpha:]]+$", "abc"), Some(true));
        assert_eq!(is_match(r"^[]a]+$", "]a"), Some(true));
    }

    #[test]
    fn patterns_go_rejects_compile_to_err() {
        for p in [
            r"a{1001}",
            r"a{2,1}",
            r"(",
            r"[a",
            r"a\",
            r"*a",
            r"a{1,1001}",
        ] {
            assert!(compile(p).is_err(), "{p:?} should not compile");
        }
        assert!(compile(r"a{1000}").is_ok());
    }

    #[test]
    fn ordinary_patterns_pass_through() {
        assert_eq!(
            rewrite(r"^[a-z]+@example\.com$").unwrap(),
            r"^[a-z]+@example\.com$"
        );
        assert_eq!(
            is_match(r"^[a-z]+@example\.com$", "alice@example.com"),
            Some(true)
        );
        assert_eq!(is_match(r"(?i)^abc$", "ABC"), Some(true));
    }
}

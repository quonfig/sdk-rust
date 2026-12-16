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
//! - Go reads `\Q...\E` as literal text; `regex` has no such escape. Go
//!   rejects `\Q` inside a class.
//! - Go reads a `{` that does not start a valid `{n}`, `{n,}` or `{n,m}` as
//!   a literal; `regex` rejects it. Go rejects counts above 1000.
//! - Go rejects a repetition operator stacked on another (`a**`, `.*+`,
//!   `a{2}{3}`); one lazy `?` may follow a repeat. `regex` accepts them.
//! - Go's escapes are a fixed set. Escaped ASCII punctuation is a literal,
//!   so `\<` and `\>` match `<` and `>` (in `regex` they are word-boundary
//!   assertions). Go reads `\0`, `\012` and `\12` as octal, which `regex`
//!   rejects. Other escapes `regex` knows and Go does not (`\u`, `\U`, `\e`,
//!   ...) are rejected.
//! - Go's `(?flags)` takes only `i m s U` and needs a flag after `-`;
//!   `regex` also takes `x`, `u` and `R`, but rejects a repeated flag and
//!   an empty `(?)`, which Go accepts. Flag groups are re-emitted in the
//!   form Go parsed. Group names are dropped (matching ignores them), since
//!   Go allows a leading digit and duplicates and `regex` does not.
//! - Inside a class, Go reads `[` (other than `[:name:]`), `&` and `~` as
//!   literals; `regex` reads nested classes and `&&`/`~~` set operations.
//!
//! Known gaps, all rare:
//!
//! - `--` inside a class: a set difference in `regex`, a range ending at
//!   `-` in Go.
//! - Go's `(?i)` folding of characters like the Kelvin sign.
//! - `\p{..}` names follow the `regex` crate's Unicode tables. Go's set
//!   varies by Go release: 1.26 takes `\p{Letter}` and rejects
//!   `\p{Alphabetic}`.
//! - A repeat right after a flag group (`a(?i)*`), which Go applies to `a`
//!   and `regex` rejects.
//! - Surrogate escapes like `\x{D800}`, which Go accepts; here they are
//!   `Err`.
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

/// Where the scanner is relative to a repetition operator, for Go's
/// "invalid nested repetition operator" check.
#[derive(Clone, Copy, PartialEq)]
enum Repeat {
    /// The last token was not a repetition operator.
    None,
    /// The last token was a repetition operator; a lazy `?` may follow.
    Open,
    /// A repetition operator and its lazy `?`: nothing more may follow.
    Closed,
}

impl Repeat {
    /// Go `parser.repeat` with `PerlX`: an operator after an operator is
    /// an error, except one `?` that makes the first lazy.
    fn operator(&mut self, lazy_mark: bool) -> Result<(), ()> {
        *self = match (*self, lazy_mark) {
            (Self::None, _) => Self::Open,
            (Self::Open, true) => Self::Closed,
            _ => return Err(()),
        };
        Ok(())
    }
}

/// Rewrites a Go pattern into an equivalent `regex` crate pattern.
pub(crate) fn rewrite(pattern: &str) -> Result<String, ()> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut out = String::with_capacity(pattern.len() + 8);
    let mut in_class = false;
    // True right after `[` or `[^`, where a `]` is a literal.
    let mut class_start = false;
    let mut repeat = Repeat::None;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '\\' {
            i = escape(&chars, i, in_class, &mut out)?;
            class_start = false;
            repeat = Repeat::None;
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
                repeat = Repeat::None;
                out.push('[');
                if chars.get(i + 1) == Some(&'^') {
                    out.push('^');
                    i += 1;
                }
            }
            '*' | '+' | '?' => {
                repeat.operator(c == '?')?;
                out.push(c);
            }
            '{' => match go_repeat(&chars[i..]) {
                Some((len, min, max)) => {
                    if min > MAX_REPEAT || max.is_some_and(|m| m > MAX_REPEAT || m < min) {
                        return Err(());
                    }
                    repeat.operator(false)?;
                    out.extend(&chars[i..i + len]);
                    i += len;
                    continue;
                }
                None => {
                    repeat = Repeat::None;
                    out.push_str("\\{");
                }
            },
            '(' if chars.get(i + 1) == Some(&'?') => {
                i = group(&chars, i, &mut out)?;
                repeat = Repeat::None;
                continue;
            }
            '}' => {
                repeat = Repeat::None;
                out.push_str("\\}");
            }
            _ => {
                repeat = Repeat::None;
                out.push(c);
            }
        }
        i += 1;
    }
    Ok(out)
}

/// Go `parseEscape` (and the `\Q` and perl-class cases of `parse` and
/// `parseClass`) for the backslash at `chars[i]`. Writes the `regex`
/// equivalent and returns the index after the escape.
fn escape(chars: &[char], i: usize, in_class: bool, out: &mut String) -> Result<usize, ()> {
    let next = *chars.get(i + 1).ok_or(())?; // a trailing backslash
    let mut i = i + 2;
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
        'A' | 'z' if !in_class => {
            out.push('\\');
            out.push(next);
        }
        'Q' if !in_class => {
            // Literal text up to \E or the end of the pattern.
            while i < chars.len() {
                if chars[i] == '\\' && chars.get(i + 1) == Some(&'E') {
                    i += 2;
                    break;
                }
                push_literal(out, chars[i]);
                i += 1;
            }
        }
        'a' | 'f' | 't' | 'n' | 'r' | 'v' => {
            out.push('\\');
            out.push(next);
        }
        'p' | 'P' => {
            let mut negated = next == 'P';
            let name: String = if chars.get(i) == Some(&'{') {
                let end = (i + 1..chars.len()).find(|&j| chars[j] == '}').ok_or(())?;
                let mut name = &chars[i + 1..end];
                if name.first() == Some(&'^') {
                    negated = !negated;
                    name = &name[1..];
                }
                i = end + 1;
                name.iter().collect()
            } else {
                let c = *chars.get(i).ok_or(())?;
                i += 1;
                c.to_string()
            };
            if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                return Err(());
            }
            out.push_str(if negated { "\\P{" } else { "\\p{" });
            out.push_str(&name);
            out.push('}');
        }
        'x' => {
            let code = if chars.get(i) == Some(&'{') {
                let end = (i + 1..chars.len()).find(|&j| chars[j] == '}').ok_or(())?;
                let digits: String = chars[i + 1..end].iter().collect();
                i = end + 1;
                hex_value(&digits)?
            } else {
                let digits: String = chars.get(i..i + 2).ok_or(())?.iter().collect();
                i += 2;
                hex_value(&digits)?
            };
            push_code_point(out, code)?;
        }
        '0'..='7' => {
            // Go: a lone \1-\7 is a backreference, which is not supported;
            // \0 or a digit followed by another octal digit is octal, up to
            // three digits.
            let is_octal = |c: Option<&char>| c.is_some_and(|c| ('0'..='7').contains(c));
            if next != '0' && !is_octal(chars.get(i)) {
                return Err(());
            }
            let mut code = next.to_digit(8).ok_or(())?;
            for _ in 0..2 {
                match chars.get(i) {
                    Some(d) if is_octal(Some(d)) => {
                        code = code * 8 + d.to_digit(8).ok_or(())?;
                        i += 1;
                    }
                    _ => break,
                }
            }
            push_code_point(out, code)?;
        }
        // Go: any ASCII character that is not a letter or digit.
        c if c.is_ascii() && !c.is_ascii_alphanumeric() => push_literal(out, c),
        _ => return Err(()),
    }
    Ok(i)
}

/// Go `parsePerlFlags` for the `(?` at `chars[i]`: a named group, which is
/// written as a plain capture group, or a flag group, written in the form
/// Go parsed it. Returns the index after the group opener.
fn group(chars: &[char], i: usize, out: &mut String) -> Result<usize, ()> {
    let mut i = i + 2;
    // (?P<name> or (?<name>
    let named = match (chars.get(i), chars.get(i + 1)) {
        (Some('P'), Some('<')) => Some(i + 2),
        (Some('P'), _) => return Err(()),
        (Some('<'), _) => Some(i + 1),
        _ => None,
    };
    if let Some(start) = named {
        let end = (start..chars.len()).find(|&j| chars[j] == '>').ok_or(())?;
        let name = &chars[start..end];
        if name.is_empty() || !name.iter().all(|c| c.is_ascii_alphanumeric() || *c == '_') {
            return Err(());
        }
        out.push('(');
        return Ok(end + 1);
    }

    // Flags i, m, s, U; the last setting of each wins.
    let mut flags: [(char, Option<bool>); 4] = [('i', None), ('m', None), ('s', None), ('U', None)];
    let mut negative = false;
    let mut saw_flag = false;
    loop {
        let c = *chars.get(i).ok_or(())?;
        i += 1;
        match c {
            'i' | 'm' | 's' | 'U' => {
                let slot = flags.iter_mut().find(|(f, _)| *f == c).ok_or(())?;
                slot.1 = Some(!negative);
                saw_flag = true;
            }
            '-' if !negative => {
                negative = true;
                saw_flag = false;
            }
            ':' | ')' => {
                if negative && !saw_flag {
                    return Err(());
                }
                let on: String = flags
                    .iter()
                    .filter(|f| f.1 == Some(true))
                    .map(|f| f.0)
                    .collect();
                let off: String = flags
                    .iter()
                    .filter(|f| f.1 == Some(false))
                    .map(|f| f.0)
                    .collect();
                if on.is_empty() && off.is_empty() {
                    if c == ':' {
                        out.push_str("(?:");
                    }
                    // Go reads `(?)` as an empty flag group: nothing to write.
                    return Ok(i);
                }
                out.push_str("(?");
                out.push_str(&on);
                if !off.is_empty() {
                    out.push('-');
                    out.push_str(&off);
                }
                out.push(c);
                return Ok(i);
            }
            _ => return Err(()),
        }
    }
}

/// Parses Go hex escape digits: at least one hex digit, at most U+10FFFF.
fn hex_value(digits: &str) -> Result<u32, ()> {
    if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(());
    }
    match u32::from_str_radix(digits, 16) {
        Ok(v) if v <= 0x10FFFF => Ok(v),
        _ => Err(()),
    }
}

/// Writes a code point as a `regex` hex escape. A surrogate, which Go
/// accepts and `regex` cannot express, is `Err`.
fn push_code_point(out: &mut String, code: u32) -> Result<(), ()> {
    char::from_u32(code).ok_or(())?;
    out.push_str(&format!("\\x{{{code:X}}}"));
    Ok(())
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

    /// Each row is (pattern, input, Go 1.26 result), captured with
    /// `regexp.Compile(p)` then `MatchString(s)`; `None` is a compile error.
    const GO_CAPTURED: &[(&str, &str, Option<bool>)] = &[
        // Go rejects a repetition operator stacked on another one. Only one
        // lazy `?` may follow a repeat.
        (r".*+", "x", None),
        (r"a**", "a", None),
        (r"a+?+", "a", None),
        (r"a{2}{3}", "aaaaaa", None),
        (r"a*{2}", "a", None),
        (r"a??+", "a", None),
        (r"a{2}?*", "aa", None),
        (r"^a*?$", "aaa", Some(true)),
        (r"^a{2}?$", "aa", Some(true)),
        (r"^a+?b$", "aab", Some(true)),
        (r"^\x{41}*$", "AAA", Some(true)),
        (r"^*$", "", Some(true)),
        (r"a|*", "A", None),
        (r"(*)", "A", None),
        (r"\Q\E*", "A", None),
        // Go's flags are i, m, s and U; a `-` must be followed by a flag.
        (r"(?x) a", "a", None),
        (r"(?x)a", "a", None),
        (r"(?u)a", "a", None),
        (r"(?i-)a", "a", None),
        (r"(?-)a", "a", None),
        (r"(?-:a)", "a", None),
        (r"(?i-m:A)", "a", Some(true)),
        (r"(?ii)a", "A", Some(true)),
        (r"(?i-i)a", "A", Some(false)),
        (r"(?)a", "a", Some(true)),
        (r"(?U)^a+$", "aaa", Some(true)),
        (r"(?sm)^a.b$", "a\nb", Some(true)),
        (r"(?#c)a", "a", None),
        (r"(?=a)", "a", None),
        (r"(?<=a)b", "ab", None),
        // Group names: Go allows a leading digit and duplicate names.
        (r"(?P=n)", "a", None),
        (r"(?P>n)", "a", None),
        (r"(?P<>a)", "a", None),
        (r"(?P<a.b>a)", "a", None),
        (r"(?P<1>a)", "a", Some(true)),
        (r"(?<n>a)(?P<m>b)", "ab", Some(true)),
        (r"(?P<a>x)(?P<a>y)", "xy", Some(true)),
        // Escapes. Escaped ASCII punctuation is a literal in Go, so `\<`
        // and `\>` are not word-boundary assertions.
        (r"^\<$", "<", Some(true)),
        (r"^\>$", ">", Some(true)),
        (r"^\<a\>$", "<a>", Some(true)),
        (r"\<a", "<a", Some(true)),
        (r"^\#\ \~\-$", "# ~-", Some(true)),
        (r"^[\<]$", "<", Some(true)),
        (r"^[\-a]+$", "-a", Some(true)),
        (r#"^\!\"\%\'\,\/\:\;\=\@\_\`$"#, "!\"%',/:;=@_`", Some(true)),
        (r"[\Q]\E]", "]", None),
        (r"\e", "\x1b", None),
        ("\\u0041", "A", None),
        (r"\U00000041", "A", None),
        (r"\8", "8", None),
        (r"\1", "1", None),
        (r"(a)\1", "aa", None),
        (r"[\b]", "\x08", None),
        (r"[\A]", "A", None),
        (r"\Z", "Z", None),
        (r"\K", "K", None),
        ("\\\u{e9}", "\u{e9}", None),
        (r"\cA", "\x01", None),
        (r"\G", "G", None),
        (r"\h", "h", None),
        (r"^\0$", "\0", Some(true)),
        (r"^\012$", "\n", Some(true)),
        (r"^\12$", "\n", Some(true)),
        (r"^\101$", "A", Some(true)),
        (r"^\1012$", "A2", Some(true)),
        (r"^\x41$", "A", Some(true)),
        (r"^\x{263a}$", "\u{263a}", Some(true)),
        (r"\x4", "a", None),
        (r"\x{}", "a", None),
        (r"\xZZ", "a", None),
        (r"^\a\f\t\n\r\v$", "\x07\x0c\t\n\r\x0b", Some(true)),
        (r"\Aa\z", "a", Some(true)),
        (r"\p{Lu}", "A", Some(true)),
        (r"\p{Greek}", "\u{3b1}", Some(true)),
        (r"\p{^Greek}", "a", Some(true)),
        (r"\P{^Greek}", "\u{3b1}", Some(true)),
        (r"\pL", "a", Some(true)),
        (r"\pN", "1", Some(true)),
        (r"[\p{Lu}]", "A", Some(true)),
        (r"\p{Any}", "x", Some(true)),
        (r"\p{}", "a", None),
        (r"\p{Han", "a", None),
        (r"\p^", "a", None),
    ];

    #[test]
    fn go_captured_dialect_edges() {
        let mut wrong = Vec::new();
        for &(pattern, input, want) in GO_CAPTURED {
            let got = is_match(pattern, input);
            if got != want {
                wrong.push(format!(
                    "{pattern:?} on {input:?}: got {got:?}, Go {want:?}"
                ));
            }
        }
        assert!(wrong.is_empty(), "differs from Go:\n{}", wrong.join("\n"));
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

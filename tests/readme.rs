//! Guards on README.md (plan milestone 12). `src/lib.rs` includes the README
//! under `cfg(doctest)`, so `cargo test --doc` compiles every Rust snippet in
//! it. These tests make sure that stays true: a snippet fenced as `ignore` or
//! `text` would compile nothing, and a README with no snippets would pass
//! vacuously.

const README: &str = include_str!("../README.md");
const LIB_RS: &str = include_str!("../src/lib.rs");

/// Fence languages that are not Rust. rustdoc compiles every other fenced
/// block as a doctest, and a bare `ignore`, `compile_fail` or `should_panic`
/// fence counts as Rust too, so the check below treats any fence outside this
/// list as a Rust snippet.
const NON_RUST: &[&str] = &["toml", "sh", "bash", "text", "console", "json"];

/// The info strings of every fenced code block in `doc`.
fn fences(doc: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut open = false;
    for line in doc.lines() {
        if let Some(info) = line.trim_start().strip_prefix("```") {
            if !open {
                out.push(info.trim());
            }
            open = !open;
        }
    }
    assert!(!open, "README has an unclosed code fence");
    out
}

/// Counts the Rust snippets in `doc` that rustdoc compiles, or names the first
/// fence that would make rustdoc skip compiling a snippet.
fn compiled_rust_snippets(doc: &str) -> Result<usize, String> {
    let mut count = 0;
    for info in fences(doc) {
        let tokens: Vec<&str> = info
            .split(|c: char| c == ',' || c.is_whitespace())
            .filter(|t| !t.is_empty())
            .collect();
        if tokens.len() == 1 && NON_RUST.contains(&tokens[0]) {
            continue;
        }
        if tokens.first() != Some(&"rust")
            || !tokens[1..]
                .iter()
                .all(|t| matches!(*t, "no_run" | "should_panic"))
        {
            return Err(format!(
                "README snippet fenced `{info}`: fence Rust as `rust`, `rust,no_run` or `rust,should_panic` so it stays compiled, or use one of {NON_RUST:?}"
            ));
        }
        count += 1;
    }
    Ok(count)
}

#[test]
fn lib_rs_compiles_the_readme_as_doctests() {
    assert!(
        LIB_RS.contains("#[cfg(doctest)]") && LIB_RS.contains("include_str!(\"../README.md\")"),
        "src/lib.rs must include README.md under cfg(doctest)"
    );
}

#[test]
fn every_rust_snippet_is_compiled() {
    let n = compiled_rust_snippets(README).unwrap_or_else(|e| panic!("{e}"));
    assert!(
        n >= 10,
        "expected the README to carry at least 10 Rust snippets, found {n}"
    );
}

#[test]
fn the_snippet_check_flags_fences_that_skip_compilation() {
    for fence in [
        "ignore",
        "compile_fail",
        "rust,ignore",
        "rust,edition2021",
        "",
        "text,ignore",
        "should_panic",
    ] {
        let doc = format!("```toml\na = 1\n```\n\n```{fence}\nfn main() {{}}\n```\n");
        assert!(
            compiled_rust_snippets(&doc).is_err(),
            "a fence of `{fence}` must be flagged"
        );
    }
    let ok = "```rust,no_run\nfn main() {}\n```\n```rust\nfn main() {}\n```\n```sh\nls\n```\n";
    assert_eq!(compiled_rust_snippets(ok), Ok(2));
}

#[test]
fn readme_covers_the_sections_the_plan_lists() {
    for heading in [
        "## Install",
        "## Quickstart",
        "## Typed getters",
        "## If Quonfig is unreachable at startup",
        "## Contexts",
        "## Secrets",
        "## Telemetry",
        "## Shutdown",
        "## Logging",
        "## Panics",
    ] {
        assert!(
            README.lines().any(|l| l.starts_with(heading)),
            "README.md is missing the section {heading:?}"
        );
    }
    assert!(
        README.contains("WeakClient"),
        "the shutdown section must show WeakClient in on_config_update"
    );
}

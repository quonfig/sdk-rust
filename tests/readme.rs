//! Guards on README.md (plan milestone 12). `src/lib.rs` includes the README
//! under `cfg(doctest)`, so `cargo test --doc` compiles every Rust snippet in
//! it. These tests make sure that stays true: a snippet fenced as `ignore` or
//! `text` would compile nothing, and a README with no snippets would pass
//! vacuously.

const README: &str = include_str!("../README.md");
const LIB_RS: &str = include_str!("../src/lib.rs");

/// The info strings of every fenced code block in the README.
fn fences() -> Vec<&'static str> {
    let mut out = Vec::new();
    let mut open = false;
    for line in README.lines() {
        if let Some(info) = line.trim_start().strip_prefix("```") {
            if !open {
                out.push(info.trim());
            }
            open = !open;
        }
    }
    assert!(!open, "README.md has an unclosed code fence");
    out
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
    let rust: Vec<_> = fences()
        .into_iter()
        .filter(|f| f.split(',').next() == Some("rust"))
        .collect();
    assert!(
        rust.len() >= 10,
        "expected the README to carry at least 10 Rust snippets, found {}",
        rust.len()
    );
    for info in &rust {
        for attr in info.split(',').skip(1) {
            assert!(
                matches!(attr.trim(), "no_run" | "should_panic"),
                "README snippet fenced `{info}`: only no_run and should_panic keep it compiled"
            );
        }
    }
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

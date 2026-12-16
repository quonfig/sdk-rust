//! Runs the integration-test-data (ITD) suites against the `quonfig` crate.
//!
//! Not published. ITD is read directly (plan section 8, D3 starts as the
//! direct-read runner). The checkout is the sibling directory
//! `../integration-test-data` next to this repo, the same place CI checks it
//! out at the tag pinned in `.github/workflows/test.yaml`; `QUONFIG_ITD_DIR`
//! overrides it for a local run against another checkout.

use std::path::{Path, PathBuf};

// The runner drives the crate from milestone 3a; the dependency (with the
// test-hooks seams) is wired now so the build graph is already in place.
use quonfig as _;

/// The ITD root this run reads.
pub fn itd_root() -> PathBuf {
    if let Some(dir) = std::env::var_os("QUONFIG_ITD_DIR") {
        if !dir.is_empty() {
            return PathBuf::from(dir);
        }
    }
    repo_root()
        .parent()
        .map(|p| p.join("integration-test-data"))
        .unwrap_or_else(|| PathBuf::from("../integration-test-data"))
}

/// The sdk-rust repo root (the workspace root).
pub fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("conformance crate lives inside the sdk-rust workspace")
        .to_path_buf()
}

/// A path inside ITD. Never skips: a missing ITD fails the run, it does not
/// quietly pass it.
///
/// # Errors
///
/// When the path does not exist, with a message saying where ITD should be.
pub fn itd_path(parts: &[&str]) -> Result<PathBuf, String> {
    let mut p = itd_root();
    for part in parts {
        p.push(part);
    }
    if p.exists() {
        Ok(p)
    } else {
        Err(format!(
            "integration-test-data path {} not found (check out integration-test-data next to \
             sdk-rust at the tag pinned in .github/workflows/test.yaml, or set QUONFIG_ITD_DIR)",
            p.display()
        ))
    }
}

/// Parses an ITD YAML file into a JSON value.
///
/// # Errors
///
/// When the file cannot be read or is not valid YAML.
pub fn read_yaml(path: &Path) -> Result<serde_json::Value, String> {
    let text =
        std::fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    serde_norway::from_str(&text).map_err(|e| format!("parse {}: {e}", path.display()))
}

/// The number of cases in an eval YAML document (`tests[].cases[]`).
pub fn eval_case_count(doc: &serde_json::Value) -> usize {
    doc.get("tests")
        .and_then(serde_json::Value::as_array)
        .map(|groups| {
            groups
                .iter()
                .filter_map(|g| g.get("cases").and_then(serde_json::Value::as_array))
                .map(Vec::len)
                .sum()
        })
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_cases_across_groups() {
        let doc: serde_json::Value = serde_norway::from_str(
            "tests:\n  - cases:\n      - name: a\n      - name: b\n  - cases:\n      - name: c\n",
        )
        .unwrap();
        assert_eq!(eval_case_count(&doc), 3);
    }

    #[test]
    fn missing_itd_path_is_an_error_not_a_skip() {
        let err = itd_path(&["no-such-dir-in-itd"]).unwrap_err();
        assert!(err.contains("QUONFIG_ITD_DIR"), "{err}");
    }
}

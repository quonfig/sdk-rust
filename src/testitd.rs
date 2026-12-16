//! Test-only access to integration-test-data (ITD) from unit tests.
//!
//! Same lookup as the conformance crate: `QUONFIG_ITD_DIR`, else the
//! `integration-test-data` checkout next to this repo (where CI puts it, at
//! the tag pinned in `.github/workflows/test.yaml`). A missing ITD fails the
//! test; it is never skipped.

use std::path::{Path, PathBuf};

pub(crate) fn itd_root() -> PathBuf {
    match std::env::var_os("QUONFIG_ITD_DIR") {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .map(|p| p.join("integration-test-data"))
            .unwrap_or_else(|| PathBuf::from("../integration-test-data")),
    }
}

/// A path inside ITD.
///
/// # Panics
///
/// When it does not exist.
pub(crate) fn itd_path(parts: &[&str]) -> PathBuf {
    let mut p = itd_root();
    p.extend(parts);
    assert!(
        p.exists(),
        "integration-test-data path {} not found (check out integration-test-data next to \
         sdk-rust at the tag pinned in .github/workflows/test.yaml, or set QUONFIG_ITD_DIR)",
        p.display()
    );
    p
}

/// The `*.json` files under `dir` the workspace loader would read: not
/// dotfiles, not under dot-directories.
pub(crate) fn count_json_files(dir: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .filter_map(Result::ok)
        .map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let path = e.path();
            if name.starts_with('.') {
                0
            } else if path.is_dir() {
                count_json_files(&path)
            } else {
                usize::from(name.ends_with(".json"))
            }
        })
        .sum()
}

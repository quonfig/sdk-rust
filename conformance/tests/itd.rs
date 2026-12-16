//! ITD conformance runner. Milestone 1 wires the checkout and the YAML
//! parser: every suite file the plan names must exist at the pinned tag and
//! parse. Later milestones turn each case into its own named trial.

use std::path::PathBuf;

use libtest_mimic::{Arguments, Failed, Trial};
use quonfig_conformance::{eval_case_count, itd_path, read_yaml};

/// Suite files read as YAML, relative to the ITD root.
const YAML_SUITES: &[&str] = &[
    "tests/duration/grammar.yaml",
    "tests/regex/dialect.yaml",
    "tests/openfeature/openfeature.yaml",
];

fn eval_files() -> Result<Vec<PathBuf>, String> {
    let dir = itd_path(&["tests", "eval"])?;
    let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
        .map_err(|e| format!("read {}: {e}", dir.display()))?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "yaml"))
        .collect();
    files.sort();
    if files.is_empty() {
        return Err(format!("no eval YAML under {}", dir.display()));
    }
    Ok(files)
}

fn main() {
    let args = Arguments::from_args();
    let mut trials = Vec::new();

    match eval_files() {
        Ok(files) => {
            for path in files {
                let name = format!(
                    "eval/{}",
                    path.file_name().unwrap_or_default().to_string_lossy()
                );
                trials.push(Trial::test(name, move || {
                    let doc = read_yaml(&path)?;
                    if eval_case_count(&doc) == 0 {
                        return Err(Failed::from(format!("{} has no cases", path.display())));
                    }
                    Ok(())
                }));
            }
        }
        Err(e) => trials.push(Trial::test("eval/locate", move || Err(Failed::from(e)))),
    }

    for rel in YAML_SUITES {
        let parts: Vec<&str> = rel.split('/').collect();
        trials.push(Trial::test(*rel, move || {
            let path = itd_path(&parts)?;
            read_yaml(&path)?;
            Ok(())
        }));
    }

    trials.push(Trial::test("tests/secrets/qf1-vectors.json", || {
        let path = itd_path(&["tests", "secrets", "qf1-vectors.json"])?;
        let text = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
        serde_json::from_str::<serde_json::Value>(&text).map_err(|e| e.to_string())?;
        Ok(())
    }));

    libtest_mimic::run(&args, trials).exit();
}

//! ITD conformance runner: one named trial per eval case, plus parse checks
//! for the suites later milestones run.
//!
//! Cases listed in `conformance/pending.txt` are not supported yet and run
//! as ignored trials. The `eval/pending-list` trial keeps that list honest:
//! every entry must name a real case, and no entry may pass (a passing
//! pending case must be removed, so the list only shrinks).

use libtest_mimic::{Arguments, Failed, Trial};
use quonfig_conformance::eval_cases::{load_eval_cases, pending_ids, run_case};
use quonfig_conformance::{eval_case_count, itd_path, read_yaml, repo_root};

/// Suite files read as YAML, relative to the ITD root.
const YAML_SUITES: &[&str] = &[
    "tests/duration/grammar.yaml",
    "tests/regex/dialect.yaml",
    "tests/openfeature/openfeature.yaml",
];

fn eval_trials(trials: &mut Vec<Trial>) -> Result<(), String> {
    let cases = load_eval_cases()?;
    let pending_path = repo_root().join("conformance").join("pending.txt");
    let pending_text = std::fs::read_to_string(&pending_path)
        .map_err(|e| format!("read {}: {e}", pending_path.display()))?;
    let pending = pending_ids(&pending_text);

    // Every case in the YAML gets exactly one trial.
    let dir = itd_path(&["tests", "eval"])?;
    let mut yaml_count = 0;
    for entry in std::fs::read_dir(&dir).map_err(|e| e.to_string())? {
        let path = entry.map_err(|e| e.to_string())?.path();
        if path.extension().is_some_and(|x| x == "yaml") {
            yaml_count += eval_case_count(&read_yaml(&path)?);
        }
    }
    let ids: std::collections::BTreeSet<&str> = cases.iter().map(|c| c.id.as_str()).collect();
    if ids.len() != cases.len() || cases.len() != yaml_count {
        return Err(format!(
            "case count mismatch: {} unique IDs, {} cases, {yaml_count} in the YAML",
            ids.len(),
            cases.len()
        ));
    }

    let unknown: Vec<String> = pending
        .iter()
        .filter(|id| !ids.contains(id.as_str()))
        .cloned()
        .collect();
    let pending_cases: Vec<_> = cases
        .iter()
        .filter(|c| pending.contains(&c.id))
        .cloned()
        .collect();
    trials.push(Trial::test("eval/pending-list", move || {
        let mut problems: Vec<String> = unknown
            .iter()
            .map(|id| format!("{id}: not an ITD case"))
            .collect();
        for c in &pending_cases {
            if run_case(&c.case).is_ok() {
                problems.push(format!(
                    "{}: passes now; remove it from conformance/pending.txt",
                    c.id
                ));
            }
        }
        if problems.is_empty() {
            Ok(())
        } else {
            Err(Failed::from(problems.join("\n")))
        }
    }));

    for c in cases {
        let ignored = pending.contains(&c.id);
        let name = format!("eval/{}", c.id);
        trials.push(
            Trial::test(name, move || run_case(&c.case).map_err(Failed::from))
                .with_ignored_flag(ignored),
        );
    }
    Ok(())
}

fn main() {
    let args = Arguments::from_args();
    let mut trials = Vec::new();

    if let Err(e) = eval_trials(&mut trials) {
        trials.push(Trial::test("eval/locate", move || Err(Failed::from(e))));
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

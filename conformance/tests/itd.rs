//! ITD conformance runner: one named trial per eval case, plus parse checks
//! for the suites later milestones run.
//!
//! Cases listed in `conformance/pending.txt` are not supported yet and run
//! as ignored trials. The `eval/pending-list` trial keeps that list honest:
//! every entry must name a real case, and no entry may pass (a passing
//! pending case must be removed, so the list only shrinks).

use libtest_mimic::{Arguments, Failed, Trial};
use quonfig::test_hooks::{parse_duration, regex_compiles, regex_is_match};
use quonfig_conformance::eval_cases::{
    EvalCase, load_eval_cases, pending_ids, run_case, shared_client, with_case_env,
};
use quonfig_conformance::openfeature::{load_openfeature_cases, run_openfeature_case};
use quonfig_conformance::{eval_case_count, itd_path, read_yaml, repo_root};

/// `tests/duration/grammar.yaml`: every `valid` value parses to exactly its
/// `millis`, every `invalid` value is rejected.
fn duration_grammar() -> Result<(), Failed> {
    let doc = read_yaml(&itd_path(&["tests", "duration", "grammar.yaml"])?)?;
    let valid = doc["valid"].as_array().ok_or("no valid list")?;
    let invalid = doc["invalid"].as_array().ok_or("no invalid list")?;
    if valid.is_empty() || invalid.is_empty() {
        return Err("empty valid or invalid list".into());
    }
    let mut problems = Vec::new();
    for row in valid {
        let value = row["value"].as_str().ok_or("valid row has no value")?;
        let millis = row["millis"].as_u64().ok_or("valid row has no millis")?;
        match parse_duration(value) {
            Some(d) if d.as_millis() == u128::from(millis) => {}
            got => problems.push(format!("{value:?}: got {got:?}, want {millis}ms")),
        }
    }
    for row in invalid {
        let value = row.as_str().ok_or("invalid row is not a string")?;
        if let Some(d) = parse_duration(value) {
            problems.push(format!("{value:?}: parsed as {d:?}, want an error"));
        }
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems.join("\n").into())
    }
}

/// `tests/regex/dialect.yaml`. SDKs do not validate patterns (that is the
/// writers' job); they compile and search. The dialect is what every SDK
/// engine accepts, so every `accept` pattern must compile here. A `reject`
/// pattern may compile or not (an invalid one makes both operators false),
/// but compiling it must not panic.
/// The text a pattern made only of `\` + ASCII punctuation pairs stands for.
fn punctuation_literal(pattern: &str) -> Option<String> {
    let bytes = pattern.as_bytes();
    if bytes.is_empty() || bytes.len() % 2 != 0 {
        return None;
    }
    bytes
        .chunks(2)
        .map(|pair| (pair[0] == b'\\' && pair[1].is_ascii_punctuation()).then_some(pair[1] as char))
        .collect()
}

fn regex_dialect() -> Result<(), Failed> {
    let doc = read_yaml(&itd_path(&["tests", "regex", "dialect.yaml"])?)?;
    let accept = doc["accept"].as_array().ok_or("no accept list")?;
    let reject = doc["reject"].as_array().ok_or("no reject list")?;
    if accept.is_empty() || reject.is_empty() {
        return Err("empty accept or reject list".into());
    }
    let mut problems = Vec::new();
    for row in accept {
        let pattern = row["pattern"].as_str().ok_or("accept row has no pattern")?;
        if !regex_compiles(pattern) {
            problems.push(format!("{pattern:?} does not compile"));
        }
        // A pattern of only `\` + ASCII punctuation escapes is a literal in
        // every engine (Go included), so it must match its unescaped text:
        // `\<` and `\>` are not word boundaries here.
        if let Some(literal) = punctuation_literal(pattern) {
            if regex_is_match(pattern, &literal) != Some(true) {
                problems.push(format!("{pattern:?} does not match {literal:?}"));
            }
        }
    }
    for row in reject {
        let pattern = row["pattern"].as_str().ok_or("reject row has no pattern")?;
        let _ = regex_compiles(pattern);
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems.join("\n").into())
    }
}

/// Runs an eval case, or an OpenFeature case (ID `openfeature/...`) on the
/// shared client.
fn run_any(c: &EvalCase) -> Result<(), String> {
    if c.id.starts_with("openfeature/") {
        let client = shared_client()?;
        with_case_env(&c.case, || run_openfeature_case(client, &c.case))
    } else {
        run_case(&c.case)
    }
}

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
    // The OpenFeature provider cases run alongside, under their own IDs.
    let of_cases = load_openfeature_cases()?;
    if of_cases.is_empty() {
        return Err("no cases in tests/openfeature/openfeature.yaml".into());
    }
    let mut cases = cases;
    cases.extend(of_cases);
    let ids: std::collections::BTreeSet<String> = cases.iter().map(|c| c.id.clone()).collect();

    let unknown: Vec<String> = pending
        .iter()
        .filter(|id| !ids.contains(*id))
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
            if run_any(c).is_ok() {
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
            Trial::test(name, move || run_any(&c).map_err(Failed::from)).with_ignored_flag(ignored),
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

    trials.push(Trial::test("tests/duration/grammar.yaml", duration_grammar));
    trials.push(Trial::test("tests/regex/dialect.yaml", regex_dialect));

    trials.push(Trial::test("tests/secrets/qf1-vectors.json", || {
        let path = itd_path(&["tests", "secrets", "qf1-vectors.json"])?;
        let text = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
        serde_json::from_str::<serde_json::Value>(&text).map_err(|e| e.to_string())?;
        Ok(())
    }));

    libtest_mimic::run(&args, trials).exit();
}

//! Replay of the shared golden evaluation corpus, ITD `corpus/golden-v1`
//! (plan section 8, milestone 7; sdk-go `golden_corpus_test.go`). The corpus
//! README is the contract; this file follows its "Running a case" and "How
//! SDKs use this corpus" sections.
//!
//! Every read goes through the public client: the datadir builder, the
//! global-context option, `with_context` for the block (and local) tier, the
//! typed `Result` getters and `is_enabled`. Telemetry runs at default
//! settings with the SDK's own sender posting to a local sink.
//!
//! Two gates, both failing:
//!
//! 1. Zero differences from the corpus's expected outputs (sdk-go v2.2.1's
//!    answers). Stricter than sdk-go, whose comparison is report-only: the
//!    plan makes the reference the Rust SDK's gate.
//! 2. The own pin. Each case writes one line to the canonical output stream
//!    (the case id, then each read's canonical JSON, tab separated; a read
//!    checked against `expected_one_of` writes `one_of`). Its SHA-256 must
//!    equal [`WANT_HASH`]. With zero differences the stream is exactly
//!    sdk-go v2.2.1's, so the pin is sdk-go's `goldenV1WantHash`.
//!
//! `QUONFIG_GOLDEN_V1_DUMP=/some/file` writes the stream to that file and
//! `QUONFIG_GOLDEN_V1_REPORT=/some/file` writes every differing read, so two
//! commits can be diffed case by case.
//!
//! The process environment is never read for the SDK's own variables or
//! mutated: bootstrap variables come from an empty map through the
//! `bootstrap_env` seam, and the corpus's ENV_VAR variables reach the SDK
//! through the public `env_lookup` option.

use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Write};
use std::sync::Arc;

use quonfig::test_hooks::{BootstrapEnv, TelemetryStub};
use quonfig::{BoundClient, Client, ContextValue, Contexts, EvalError};
use quonfig_conformance::golden::{canonical_double, canonical_json, json_string};
use quonfig_conformance::itd_path;
use serde::Deserialize;
use serde_json::Value;
use serde_json::value::RawValue;
use sha2::{Digest, Sha256};

/// SHA-256 of the canonical output stream on `corpus/golden-v1`. sdk-go's
/// `goldenV1WantHash` (produced on sdk-go v2.2.1, the oracle). Change it
/// only for an intended behavior change, after diffing
/// `QUONFIG_GOLDEN_V1_DUMP` output from the old and the new commit.
const WANT_HASH: &str = "249016f71ac6599406403c2a0b7e78f6aa9799b25e21a3095e616c6ff03feb03";

/// A dummy key in the `<id>-<environment>-<secret>-SDK` shape the corpus
/// README asks for. Telemetry goes to the local sink only.
const SDK_KEY: &str = "123-production-golden-SDK";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    corpus: String,
    #[allow(dead_code)]
    format: u32,
    #[allow(dead_code)]
    generator_version: String,
    #[allow(dead_code)]
    seed: u64,
    cases: usize,
    #[allow(dead_code)]
    oracle: String,
    workspace: String,
    environment: String,
    env_vars: HashMap<String, String>,
    unset_env_vars: Vec<String>,
    reads: Vec<Read>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Read {
    function: String,
    #[serde(rename = "type", default)]
    ty: Option<String>,
    #[serde(default)]
    expected: Option<Box<RawValue>>,
    #[serde(default)]
    expected_one_of: Option<Vec<Box<RawValue>>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Case {
    id: String,
    key: String,
    contexts: BTreeMap<String, BTreeMap<String, serde_json::Map<String, Value>>>,
    #[allow(dead_code)]
    env_vars: Vec<String>,
    reads: Vec<Read>,
}

/// One read whose output differs from the expected output.
struct Diff {
    id: String,
    key: String,
    read: String,
    got: String,
    want: String,
}

/// Where a case's reads go: the client with the local tier per call, or a
/// client bound to the block tier (and the local tier bound on top).
enum Reader<'a> {
    Client(&'a Client, Option<Contexts>),
    Bound(BoundClient),
}

impl Reader<'_> {
    fn new(client: &Client, block: Option<Contexts>, local: Option<Contexts>) -> Reader<'_> {
        match block {
            None => Reader::Client(client, local),
            Some(block) => {
                let mut bound = client.with_context(block);
                if let Some(local) = local {
                    bound = bound.with_context(local);
                }
                Reader::Bound(bound)
            }
        }
    }
}

/// Calls the same getter on whichever reader the case uses.
macro_rules! read {
    ($reader:expr, $getter:ident, $key:expr) => {
        match $reader {
            Reader::Client(c, ctx) => c.$getter($key, ctx.as_ref()),
            Reader::Bound(b) => b.$getter($key),
        }
    };
}

fn found(v: &str) -> String {
    format!(r#"{{"found":true,"value":{v}}}"#)
}

/// A typed getter's error as the corpus error class (the vocabulary of
/// `tests/eval/get_or_raise.yaml`). An error outside it fails the replay.
fn not_found(r: Result<(), &EvalError>) -> Result<String, String> {
    let class = match r {
        Ok(()) => "missing_default",
        Err(e) if e.is_not_found() => "missing_default",
        Err(EvalError::TypeMismatch { .. }) => "type_mismatch",
        Err(EvalError::UnableToCoerce { .. }) => "unable_to_coerce_env_var",
        Err(EvalError::MissingEnvVar { .. }) => "missing_env_var",
        Err(EvalError::UnableToDecrypt { .. }) => "unable_to_decrypt",
        Err(e) => return Err(format!("error outside the corpus vocabulary: {e}")),
    };
    Ok(format!(r#"{{"found":false,"error":"{class}"}}"#))
}

/// The canonical output of a `Result<Option<T>, EvalError>` read.
fn typed<T>(
    r: Result<Option<T>, EvalError>,
    render: impl FnOnce(T) -> Result<String, String>,
) -> Result<String, String> {
    match r {
        Ok(Some(v)) => render(v).map(|s| found(&s)),
        Ok(None) => not_found(Ok(())),
        Err(e) => not_found(Err(&e)),
    }
}

/// Performs one read and returns its canonical output (corpus README,
/// "Canonical output").
fn do_read(r: &Reader<'_>, key: &str, rd: &Read) -> Result<String, String> {
    if rd.function == "enabled" {
        let on = read!(r, is_enabled, key);
        return Ok(format!(r#"{{"value":{on}}}"#));
    }
    match rd.ty.as_deref().unwrap_or("") {
        "STRING" => typed(read!(r, get_string, key), |v| Ok(json_string(&v))),
        "INT" => typed(read!(r, get_int, key), |v| Ok(v.to_string())),
        "BOOLEAN" => typed(read!(r, get_bool, key), |v| Ok(v.to_string())),
        "DOUBLE" => typed(read!(r, get_float, key), |v| {
            canonical_double(v).ok_or_else(|| format!("non-finite double {v}"))
        }),
        "STRING_LIST" => typed(read!(r, get_string_list, key), |v| {
            let parts: Vec<String> = v.iter().map(|s| json_string(s)).collect();
            Ok(format!("[{}]", parts.join(",")))
        }),
        "DURATION" => typed(read!(r, get_duration, key), |v| {
            if v.subsec_nanos() % 1_000_000 != 0 {
                return Err(format!(
                    "duration {v:?} is not a whole number of milliseconds"
                ));
            }
            Ok(v.as_millis().to_string())
        }),
        "JSON" => typed(read!(r, get_json, key), |v| {
            canonical_json(&v).ok_or_else(|| format!("json value {v} has no canonical form"))
        }),
        other => Err(format!("unknown read {} {other}", rd.function)),
    }
}

/// A corpus context value: an integer token is an `i64`, a token with `.`,
/// `e` or `E` a double, `null` a present null, an array a list.
fn context_value(v: &Value) -> Result<ContextValue, String> {
    Ok(match v {
        Value::Null => ContextValue::Null,
        Value::Bool(b) => ContextValue::Bool(*b),
        Value::String(s) => ContextValue::String(s.clone()),
        Value::Number(n) => {
            let text = n.to_string();
            if text.contains(['.', 'e', 'E']) {
                ContextValue::Double(n.as_f64().ok_or_else(|| format!("number {n}"))?)
            } else {
                ContextValue::Int(
                    n.as_i64()
                        .ok_or_else(|| format!("integer {n} outside i64"))?,
                )
            }
        }
        Value::Array(items) => {
            ContextValue::List(items.iter().map(context_value).collect::<Result<_, _>>()?)
        }
        Value::Object(_) => return Err("object-valued context property".into()),
    })
}

/// One tier as a public `Contexts`. A named context that is `{}` is a named
/// context with no properties.
fn contexts(tier: &BTreeMap<String, serde_json::Map<String, Value>>) -> Result<Contexts, String> {
    let mut cs = Contexts::new();
    for (name, props) in tier {
        let props: Vec<(String, ContextValue)> = props
            .iter()
            .map(|(k, v)| Ok((k.clone(), context_value(v)?)))
            .collect::<Result<_, String>>()?;
        cs = cs.with(name.clone(), props);
    }
    Ok(cs)
}

/// One client per distinct global context.
struct Pool {
    workspace: std::path::PathBuf,
    environment: String,
    sink_url: String,
    env_vars: Arc<HashMap<String, String>>,
    clients: HashMap<String, Client>,
}

impl Pool {
    fn get(
        &mut self,
        global: Option<&BTreeMap<String, serde_json::Map<String, Value>>>,
    ) -> Result<&Client, String> {
        let key = match global {
            None => "<none>".to_owned(),
            Some(g) => serde_json::to_string(g).map_err(|e| e.to_string())?,
        };
        if !self.clients.contains_key(&key) {
            let env_vars = Arc::clone(&self.env_vars);
            let mut b = Client::builder()
                .datadir(&self.workspace)
                .environment(&self.environment)
                .sdk_key(SDK_KEY)
                .telemetry_url(&self.sink_url)
                .quonfig_user_context(false)
                .bootstrap_env(BootstrapEnv::from_map(HashMap::new()))
                .env_lookup(move |name| env_vars.get(name).cloned());
            if let Some(g) = global {
                b = b.global_context(contexts(g)?);
            }
            let client = b.build().map_err(|e| format!("build client: {e}"))?;
            self.clients.insert(key.clone(), client);
        }
        Ok(&self.clients[&key])
    }

    fn close(&self) {
        for c in self.clients.values() {
            c.close();
        }
    }
}

fn read_name(rd: &Read) -> String {
    if rd.function == "enabled" {
        "enabled".to_owned()
    } else {
        format!("get {}", rd.ty.as_deref().unwrap_or(""))
    }
}

/// The report of every differing read, grouped by read.
fn report(diffs: &[Diff], reads: usize) -> String {
    let mut by_read: BTreeMap<&str, Vec<&Diff>> = BTreeMap::new();
    for d in diffs {
        by_read.entry(&d.read).or_default().push(d);
    }
    let mut out = format!(
        "sdk-rust vs golden-v1 reference: {} of {reads} reads differ\n",
        diffs.len()
    );
    for (read, ds) in by_read {
        out.push_str(&format!("\n## {read} ({} reads)\n", ds.len()));
        for d in ds {
            out.push_str(&format!(
                "{} key={} got={} expected={}\n",
                d.id, d.key, d.got, d.want
            ));
        }
    }
    out
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

#[test]
fn golden_corpus_v1() -> Result<(), String> {
    let dir = itd_path(&["corpus", "golden-v1"])?;
    let dump_path = std::env::var_os("QUONFIG_GOLDEN_V1_DUMP").filter(|p| !p.is_empty());
    let report_path = std::env::var_os("QUONFIG_GOLDEN_V1_REPORT").filter(|p| !p.is_empty());

    let file = std::fs::File::open(dir.join("cases.jsonl.gz")).map_err(|e| e.to_string())?;
    let mut lines = BufReader::new(flate2::read::GzDecoder::new(file)).lines();
    let first = lines
        .next()
        .ok_or("empty corpus")?
        .map_err(|e| e.to_string())?;
    let hdr: Header = serde_json::from_str(&first).map_err(|e| format!("header: {e}"))?;
    if hdr.corpus != "golden-v1" {
        return Err(format!(
            "corpus header names {:?}, want golden-v1",
            hdr.corpus
        ));
    }
    for name in &hdr.unset_env_vars {
        if hdr.env_vars.contains_key(name) {
            return Err(format!("{name} is both set and unset in the header"));
        }
    }

    let sink = TelemetryStub::start();
    let mut pool = Pool {
        workspace: dir.join(&hdr.workspace),
        environment: hdr.environment.clone(),
        sink_url: sink.url().to_owned(),
        env_vars: Arc::new(hdr.env_vars.clone()),
        clients: HashMap::new(),
    };

    let mut dump = match &dump_path {
        Some(p) => Some(std::io::BufWriter::new(
            std::fs::File::create(p).map_err(|e| format!("create dump: {e}"))?,
        )),
        None => None,
    };
    let mut hash = Sha256::new();
    let mut diffs = Vec::new();
    let (mut total, mut reads) = (0usize, 0usize);

    let result = (|| -> Result<(), String> {
        for line in lines {
            let line = line.map_err(|e| e.to_string())?;
            let c: Case =
                serde_json::from_str(&line).map_err(|e| format!("case line {}: {e}", total + 2))?;
            if c.reads.len() != hdr.reads.len() {
                return Err(format!(
                    "{}: {} reads, header lists {}",
                    c.id,
                    c.reads.len(),
                    hdr.reads.len()
                ));
            }
            if let Some(tier) = c
                .contexts
                .keys()
                .find(|t| !matches!(t.as_str(), "global" | "block" | "local"))
            {
                return Err(format!("{}: unknown context tier {tier:?}", c.id));
            }
            let client = pool.get(c.contexts.get("global"))?;
            let block = c.contexts.get("block").map(contexts).transpose()?;
            let local = c.contexts.get("local").map(contexts).transpose()?;
            let reader = Reader::new(client, block, local);

            let mut out_line = c.id.clone();
            for (i, rd) in c.reads.iter().enumerate() {
                let h = &hdr.reads[i];
                if rd.function != h.function || rd.ty != h.ty {
                    return Err(format!(
                        "{}: read {i} is {}, header says {}",
                        c.id,
                        read_name(rd),
                        read_name(h)
                    ));
                }
                let got = do_read(&reader, &c.key, rd)
                    .map_err(|e| format!("{}: {}: {e}", c.id, read_name(rd)))?;
                reads += 1;
                let mut out = got.as_str();
                let want = match (&rd.expected, &rd.expected_one_of) {
                    (Some(e), None) => (e.get() != got).then(|| e.get().to_owned()),
                    (None, Some(set)) => {
                        if set.iter().any(|e| e.get() == got) {
                            out = "one_of";
                            None
                        } else {
                            let parts: Vec<&str> = set.iter().map(|e| e.get()).collect();
                            Some(format!("one of [{}]", parts.join(", ")))
                        }
                    }
                    _ => {
                        return Err(format!(
                            "{}: {}: needs exactly one of expected and expected_one_of",
                            c.id,
                            read_name(rd)
                        ));
                    }
                };
                if let Some(want) = want {
                    diffs.push(Diff {
                        id: c.id.clone(),
                        key: c.key.clone(),
                        read: read_name(rd),
                        got: got.clone(),
                        want,
                    });
                }
                out_line.push('\t');
                out_line.push_str(out);
            }
            out_line.push('\n');
            hash.update(out_line.as_bytes());
            if let Some(d) = dump.as_mut() {
                d.write_all(out_line.as_bytes())
                    .map_err(|e| format!("write dump: {e}"))?;
            }
            total += 1;
        }
        Ok(())
    })();
    // Closing flushes telemetry, even when the replay stopped early.
    pool.close();
    result?;
    if let Some(mut d) = dump {
        d.flush().map_err(|e| format!("flush dump: {e}"))?;
    }
    if total != hdr.cases {
        return Err(format!(
            "corpus header says {} cases, file has {total}",
            hdr.cases
        ));
    }
    if pool.clients.is_empty() {
        return Err("no client was built".into());
    }

    // No POST means the replay did not run with telemetry at default
    // settings.
    let posts = sink.post_count();
    if posts == 0 {
        return Err(
            "the telemetry sink received no POST: the replay did not run with telemetry at \
             default settings"
                .into(),
        );
    }

    let text = report(&diffs, reads);
    if let Some(p) = &report_path {
        std::fs::write(p, &text).map_err(|e| format!("write report: {e}"))?;
    }
    let got = hex(&hash.finalize());
    println!(
        "golden-v1: {total} cases, {reads} reads, {} clients, {posts} telemetry POSTs, {} differences, own hash {got}",
        pool.clients.len(),
        diffs.len()
    );

    let mut problems = Vec::new();
    if !diffs.is_empty() {
        let shown: String = text.lines().take(60).collect::<Vec<_>>().join("\n");
        problems.push(format!(
            "{} of {reads} reads differ from the expected outputs (set QUONFIG_GOLDEN_V1_REPORT \
             for the full list):\n{shown}",
            diffs.len()
        ));
    }
    if got != WANT_HASH {
        problems.push(format!(
            "golden-v1 output stream hash = {got}, want {WANT_HASH}\nSome output of this SDK \
             changed. Set QUONFIG_GOLDEN_V1_DUMP=/some/file on the old and the new commit and \
             diff the files to see which cases moved."
        ));
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems.join("\n\n"))
    }
}

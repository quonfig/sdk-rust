//! ITD cases that run the client in delivery mode: the init failure
//! policy (`get_or_raise.yaml`, ITD `generators/src/shared/init-failure.ts`)
//! and the delivery wire shape (`delivery_environment.yaml`), against local
//! stub delivery servers.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use quonfig::test_hooks::{BootstrapEnv, HttpStub, StubReply};
use quonfig::{BuildError, Client, OnInitFailure};
use serde_json::Value;

use crate::eval_cases::case_env_lookup;

/// Builds the case's delivery client, starting a stub server per stubbed
/// leg (kept alive in `stubs`). Returns the build result and how long
/// `build()` took.
pub(crate) fn build(
    case: &Value,
    stubs: &mut Vec<HttpStub>,
) -> Result<(Client, Duration), (BuildError, Duration)> {
    let over = &case["client_overrides"];
    let mut urls: Vec<String> = Vec::new();
    if let Some(env) = case.get("envelope") {
        // delivery_environment.yaml: one server answering the literal
        // envelope.
        let body = env.to_string();
        let stub = HttpStub::start(move |_| StubReply::json(body.clone()));
        urls.push(stub.url().to_owned());
        stubs.push(stub);
    }
    if let Some(list) = over["api_urls"].as_array() {
        urls.extend(list.iter().filter_map(Value::as_str).map(str::to_owned));
    }
    let body = over["api_body"].as_str().unwrap_or_default().to_owned();
    let legs: Vec<Value> = match &over["api_status"] {
        Value::Null => Vec::new(),
        Value::Array(a) => a.clone(),
        n => vec![n.clone(), n.clone()],
    };
    for leg in legs {
        match leg {
            Value::String(url) => urls.push(url),
            n => {
                let status = n.as_u64().unwrap_or(500) as u16;
                let body = body.clone();
                let stub = HttpStub::start(move |_| StubReply::status(status).body(body.clone()));
                urls.push(stub.url().to_owned());
                stubs.push(stub);
            }
        }
    }
    let mut b = Client::builder()
        .sdk_key(over["sdk_key"].as_str().unwrap_or("itd-test-sdk-key"))
        .api_urls(urls)
        // The cases are about the HTTP fetch (sdk-go's generated delivery
        // tests set WithSSE(false) too).
        .sse(false)
        .all_telemetry_disabled()
        .quonfig_user_context(false)
        .bootstrap_env(BootstrapEnv::from_map(HashMap::new()))
        .env_lookup(case_env_lookup);
    if let Some(ms) = over["init_timeout_ms"].as_u64() {
        b = b.init_timeout(Duration::from_millis(ms));
    }
    if let Some(env) = over["environment"].as_str() {
        b = b.environment(env);
    }
    #[allow(deprecated)]
    let policy = match over["on_init_failure"].as_str() {
        None | Some("fail") => OnInitFailure::Fail,
        Some("wait") => OnInitFailure::Wait,
        Some("continue") => OnInitFailure::Continue,
        Some("raise") => OnInitFailure::Raise,
        Some("return") => OnInitFailure::Return,
        Some(other) => panic!("unknown on_init_failure {other:?}"),
    };
    b = b.on_init_failure(policy);
    let start = Instant::now();
    let built = b.build();
    let took = start.elapsed();
    built.map(|c| (c, took)).map_err(|e| (e, took))
}

/// Checks a `function: init` case against the build result.
pub(crate) fn check_init(
    case: &Value,
    built: Result<(Client, Duration), (BuildError, Duration)>,
) -> Result<(), String> {
    let expected = &case["expected"];
    let (err, took) = match built {
        Ok(_) => return Err("build succeeded, want an init error".into()),
        Err(e) => e,
    };
    let ie = err
        .init_error()
        .ok_or_else(|| format!("build error {err:?} is not an init error"))?;
    match expected["error"].as_str() {
        Some("initialization_timeout") if ie.is_timeout() => {}
        Some("init_failed") if !ie.is_timeout() => {}
        other => {
            return Err(format!(
                "init error {ie} (reason {}), want {other:?}",
                ie.reason()
            ));
        }
    }
    if let Some(want) = expected["reason"].as_str() {
        if ie.reason().as_str() != want {
            return Err(format!("reason {}, want {want}", ie.reason()));
        }
    }
    if let Some(ms) = expected["raises_within_ms"].as_u64() {
        if took > Duration::from_millis(ms) {
            return Err(format!("init raised after {took:?}, want within {ms}ms"));
        }
    }
    // message_excludes: the message and its whole cause chain.
    let mut texts = vec![err.to_string()];
    let mut cur = std::error::Error::source(&err);
    while let Some(e) = cur {
        texts.push(e.to_string());
        cur = e.source();
    }
    for sub in expected["message_excludes"]
        .as_array()
        .into_iter()
        .flatten()
    {
        let sub = sub.as_str().unwrap_or_default();
        if let Some(t) = texts.iter().find(|t| t.contains(sub)) {
            return Err(format!("init error text {t:?} contains {sub:?}"));
        }
    }
    Ok(())
}

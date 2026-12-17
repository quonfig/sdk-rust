//! Datadir-mode client tests, ported from sdk-go `workspace_loader_test.go`
//! (the `NewClient` rows) and the build rules of plan sections 5.1 and 5.2.
//!
//! Where Go reads a value through a getter these tests do too. Secrets
//! decrypt from milestone 5, so a secret is read as its installed rule.

use std::collections::HashMap;
use std::sync::Arc;

use super::*;
use crate::config::{ConfigType, ValueData};
use crate::testlog;
use crate::workspace::tests::write_workspace;

const FLAG_PROD_STAGING: &str = r#"{
    "id":"cfg-1",
    "key":"flag",
    "type":"feature_flag",
    "valueType":"bool",
    "sendToClientSdk":false,
    "default":{"rules":[{"criteria":[{"operator":"ALWAYS_TRUE"}],"value":{"type":"bool","value":false}}]},
    "environments":[
        {"id":"Production","rules":[{"criteria":[{"operator":"ALWAYS_TRUE"}],"value":{"type":"bool","value":true}}]},
        {"id":"Staging","rules":[{"criteria":[{"operator":"ALWAYS_TRUE"}],"value":{"type":"bool","value":false}}]}
    ]
}"#;

/// A builder that sees an empty bootstrap environment, so the test does
/// not depend on the developer's shell.
fn builder() -> ClientBuilder {
    builder_with_env(&[])
}

fn builder_with_env(vars: &[(&str, &str)]) -> ClientBuilder {
    let map: HashMap<String, String> = vars
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    Client::builder().with_bootstrap_env(BootstrapEnv::Map(Arc::new(map)))
}

/// The value of `key`'s first rule in the selected environment, else its
/// first default rule.
fn first_rule_value(client: &Client, key: &str) -> Option<ValueData> {
    let snapshot = client.snapshot().expect("a datadir client has a snapshot");
    let cfg = snapshot.configs.get(key)?;
    cfg.first_rule_value()?.data.clone()
}

fn config_err(r: Result<Client, BuildError>) -> String {
    match r {
        Err(BuildError::Config(msg)) => msg,
        other => panic!("want BuildError::Config, got {other:?}"),
    }
}

fn datadir_err(r: Result<Client, BuildError>) -> String {
    match r {
        Err(BuildError::Datadir(msg)) => msg,
        other => panic!("want BuildError::Datadir, got {other:?}"),
    }
}

// --- workspace_loader_test.go (NewClient rows) ----------------------------

#[test]
fn datadir_loads_the_itd_workspace() {
    let dir = crate::testitd::itd_path(&["data", "integration-tests"]);
    let client = builder()
        .datadir(dir)
        .environment("Production")
        .build()
        .unwrap();
    assert_eq!(
        client.get_string("brand.new.string", None),
        Ok(Some("hello.world".to_owned()))
    );
    assert_eq!(client.get_bool("always.true", None), Ok(Some(true)));
    let snapshot = client.snapshot().unwrap();
    assert_eq!(&*snapshot.env_id, "Production");
    assert_eq!(&*snapshot.version, "local");
    assert_eq!(snapshot.generation, 0);
    // Every file under secrets/ is a secret.
    let secret = snapshot.configs.get("qf1.secret.json.special").unwrap();
    assert_eq!(secret.config_type, ConfigType::Secret);
}

#[test]
fn datadir_with_explicit_environment() {
    let dir = write_workspace(&[("feature-flags/flag.json", FLAG_PROD_STAGING)]);
    let client = builder()
        .datadir(dir.path())
        .environment("Production")
        .build()
        .unwrap();
    assert_eq!(client.get_bool("flag", None), Ok(Some(true)));
}

#[test]
fn datadir_requires_environment_when_workspace_is_ambiguous() {
    let dir = write_workspace(&[("feature-flags/flag.json", FLAG_PROD_STAGING)]);
    let msg = datadir_err(builder().datadir(dir.path()).build());
    assert!(msg.contains("environment("), "{msg}");
    assert!(msg.contains("QUONFIG_ENVIRONMENT"), "{msg}");
}

#[test]
fn datadir_rejects_empty_path() {
    let msg = config_err(builder().datadir("").environment("Production").build());
    assert!(msg.contains("datadir must not be empty"), "{msg}");
}

#[test]
fn datadir_skips_invalid_files_when_others_load_and_warns() {
    let dir = write_workspace(&[
        ("feature-flags/good.json", FLAG_PROD_STAGING),
        ("feature-flags/bad.json", r#"{"id":"#),
    ]);
    let (client, lines) = testlog::capture(|| {
        builder()
            .datadir(dir.path())
            .environment("Production")
            .build()
    });
    let client = client.unwrap();
    assert_eq!(client.get_bool("flag", None), Ok(Some(true)));
    let warns: Vec<_> = lines
        .iter()
        .filter(|l| l.level == log::Level::Warn && l.target == "quonfig")
        .collect();
    assert_eq!(warns.len(), 1, "{lines:?}");
    assert!(
        warns[0]
            .message
            .contains("quonfig: datadir load skipped unreadable config files"),
        "{}",
        warns[0].message
    );
    assert!(
        warns[0].message.contains("bad.json"),
        "{}",
        warns[0].message
    );
}

#[test]
fn datadir_fails_when_no_workspace_files_load() {
    let dir = write_workspace(&[("feature-flags/bad.json", r#"{"id":"#)]);
    let msg = datadir_err(
        builder()
            .datadir(dir.path())
            .environment("Production")
            .build(),
    );
    assert!(
        msg.contains("failed to load any workspace configs"),
        "{msg}"
    );
}

// --- Build rules (plan sections 5.1, 5.2) ---------------------------------

#[test]
fn datadir_install_counts_once_and_holds_generation_zero() {
    let dir = write_workspace(&[("feature-flags/flag.json", FLAG_PROD_STAGING)]);
    let client = builder()
        .datadir(dir.path())
        .environment("Staging")
        .build()
        .unwrap();
    assert_eq!(client.config_install_count(), 1);
    assert_eq!(client.held_generation(), 0);
    assert_eq!(client.get_bool("flag", None), Ok(Some(false)));
}

#[test]
fn environment_comes_from_quonfig_environment_when_not_set() {
    let dir = write_workspace(&[("feature-flags/flag.json", FLAG_PROD_STAGING)]);
    let client = builder_with_env(&[("QUONFIG_ENVIRONMENT", "Staging")])
        .datadir(dir.path())
        .build()
        .unwrap();
    assert_eq!(&*client.snapshot().unwrap().env_id, "Staging");
}

#[test]
fn explicit_environment_wins_over_quonfig_environment() {
    let dir = write_workspace(&[("feature-flags/flag.json", FLAG_PROD_STAGING)]);
    let client = builder_with_env(&[("QUONFIG_ENVIRONMENT", "Staging")])
        .datadir(dir.path())
        .environment("Production")
        .build()
        .unwrap();
    assert_eq!(&*client.snapshot().unwrap().env_id, "Production");
}

#[test]
fn empty_quonfig_environment_is_unset() {
    let dir = write_workspace(&[("feature-flags/flag.json", FLAG_PROD_STAGING)]);
    let msg = datadir_err(
        builder_with_env(&[("QUONFIG_ENVIRONMENT", "")])
            .datadir(dir.path())
            .build(),
    );
    assert!(msg.contains("environment required"), "{msg}");
}

#[test]
fn empty_environment_is_rejected() {
    let dir = write_workspace(&[("feature-flags/flag.json", FLAG_PROD_STAGING)]);
    let msg = config_err(builder().datadir(dir.path()).environment("").build());
    assert!(msg.contains("environment must not be empty"), "{msg}");
}

#[test]
fn empty_sdk_key_is_rejected() {
    let msg = config_err(builder().sdk_key("").build());
    assert!(msg.contains("SDK key must not be empty"), "{msg}");
}

/// D6 (c): no key and no datadir is a construction error naming both.
#[test]
fn no_key_and_no_datadir_is_a_config_error() {
    let msg = config_err(builder().build());
    assert!(msg.contains("sdk_key"), "{msg}");
    assert!(msg.contains("QUONFIG_BACKEND_SDK_KEY"), "{msg}");
    assert!(msg.contains("datadir"), "{msg}");
}

/// Plan 5.1: a config error returns before any I/O, so a broken dev-context
/// tokens file is never read (and never WARNs) for a builder that fails.
#[test]
fn config_errors_return_before_reading_the_tokens_file() {
    let home = crate::workspace::tests::TempDir::new();
    let name =
        crate::dev_context::token_filename(&crate::dev_context::api_urls_for_domain("quonfig.com"));
    std::fs::create_dir_all(home.path().join(".quonfig")).unwrap();
    std::fs::write(home.path().join(".quonfig").join(name), "not json").unwrap();
    let home_str = home.path().to_str().unwrap().to_owned();

    let (r, lines) = testlog::capture(|| {
        builder_with_env(&[("HOME", &home_str)])
            .quonfig_user_context(true)
            .build()
    });
    config_err(r);
    assert!(lines.is_empty(), "no-key-no-datadir logged: {lines:?}");

    let (r, lines) = testlog::capture(|| {
        builder_with_env(&[("HOME", &home_str)])
            .quonfig_user_context(true)
            .sdk_key("sdk-key")
            .api_urls(Vec::<String>::new())
            .build()
    });
    config_err(r);
    assert!(
        lines.is_empty(),
        "delivery-mode config error logged: {lines:?}"
    );
}

#[test]
fn datadir_with_an_sdk_key_still_loads_from_disk() {
    let dir = write_workspace(&[("feature-flags/flag.json", FLAG_PROD_STAGING)]);
    let client = builder_with_env(&[("QUONFIG_BACKEND_SDK_KEY", "qf_sk_test")])
        .datadir(dir.path())
        .environment("Production")
        .build()
        .unwrap();
    assert_eq!(client.get_bool("flag", None), Ok(Some(true)));
}

#[test]
fn a_secret_shadows_a_same_key_document() {
    let doc = |value: &str| {
        format!(
            r#"{{"key":"db.password","type":"config","valueType":"string","default":{{"rules":[{{"criteria":[{{"operator":"ALWAYS_TRUE"}}],"value":{{"type":"string","value":"{value}"}}}}]}}}}"#
        )
    };
    let dir = write_workspace(&[
        ("configs/db.password.json", &doc("plain")),
        ("secrets/db.password.json", &doc("qf1-cipher")),
    ]);
    let client = builder()
        .datadir(dir.path())
        .environment("P")
        .build()
        .unwrap();
    let snapshot = client.snapshot().unwrap();
    assert_eq!(snapshot.configs.len(), 1);
    assert_eq!(
        snapshot.configs["db.password"].config_type,
        ConfigType::Secret
    );
    assert_eq!(
        first_rule_value(&client, "db.password"),
        Some(ValueData::String("qf1-cipher".into()))
    );
}

#[test]
fn client_debug_never_prints_config_values() {
    let doc = r#"{"key":"k","type":"config","valueType":"string","default":{"rules":[{"value":{"type":"string","value":"hunter2-secret","confidential":true}}]}}"#;
    let dir = write_workspace(&[("configs/k.json", doc)]);
    let client = builder()
        .datadir(dir.path())
        .environment("P")
        .build()
        .unwrap();
    let debug = format!("{client:?}");
    assert!(!debug.contains("hunter2"), "{debug}");
    assert!(debug.contains("config_install_count"), "{debug}");
}

#[test]
fn builder_debug_never_prints_the_sdk_key() {
    let b = builder_with_env(&[
        ("QUONFIG_BACKEND_SDK_KEY", "env-key-hunter2"),
        ("QUONFIG_ENVIRONMENT", "staging"),
    ])
    .sdk_key("builder-key-hunter2")
    .environment("P");
    let debug = format!("{b:?}");
    assert!(!debug.contains("hunter2"), "{debug}");
    assert!(debug.contains("<redacted>"), "{debug}");
    assert!(debug.contains("QUONFIG_BACKEND_SDK_KEY"), "{debug}");
    // Pretty form too.
    let debug = format!("{b:#?}");
    assert!(!debug.contains("hunter2"), "{debug}");
    // No key set prints None.
    let debug = format!("{:?}", Client::builder());
    assert!(debug.contains("sdk_key: None"), "{debug}");
}

#[test]
fn clones_share_one_client() {
    let dir = write_workspace(&[("feature-flags/flag.json", FLAG_PROD_STAGING)]);
    let client = builder()
        .datadir(dir.path())
        .environment("Production")
        .build()
        .unwrap();
    let clone = client.clone();
    assert!(Arc::ptr_eq(
        &client.snapshot().unwrap(),
        &clone.snapshot().unwrap()
    ));
}

#[test]
fn client_and_builder_are_send_and_sync() {
    fn assert_send_sync<T: Send + Sync + 'static>() {}
    assert_send_sync::<Client>();
    assert_send_sync::<ClientBuilder>();
}

#[test]
fn install_never_lowers_a_held_generation() {
    let shared = Shared::new(crate::resolve::process_env_lookup());
    let env = |generation| ConfigEnvelope {
        configs: Vec::new(),
        meta: crate::config::Meta {
            version: "v".into(),
            generation,
            ..Default::default()
        },
    };
    shared.install(env(7));
    shared.install(env(0));
    shared.install(env(-1));
    let state = lock(&shared.install);
    assert_eq!(state.held_generation, 7);
    assert_eq!(state.installs, 3);
}

// --- env_lookup (plan section 5.1) -----------------------------------------

#[test]
fn env_lookup_defaults_to_the_process_environment() {
    let dir = crate::testitd::itd_path(&["data", "integration-tests"]);
    let client = builder()
        .datadir(dir)
        .environment("Production")
        .build()
        .unwrap();
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    assert_eq!((client.env_lookup())(var), std::env::var(var).ok());
}

/// ENV_VAR values read through the caller's lookup, never the bootstrap
/// seam, and the bootstrap variables never read through the lookup.
#[test]
fn env_lookup_reads_env_var_values_only() {
    let dir = crate::testitd::itd_path(&["data", "integration-tests"]);
    let asked = Arc::new(Mutex::new(Vec::<String>::new()));
    let log = Arc::clone(&asked);
    let client = builder_with_env(&[("QUONFIG_ENVIRONMENT", "Production")])
        .datadir(dir)
        .env_lookup(move |name| {
            lock(&log).push(name.to_owned());
            (name == "IS_A_NUMBER").then(|| "1234".to_owned())
        })
        .build()
        .unwrap();
    assert!(lock(&asked).is_empty(), "build read {:?}", lock(&asked));

    let snapshot = client.snapshot().unwrap();
    let cfg = &snapshot.configs["provided.a.number"];
    let m = cfg.evaluate_in(&[], &snapshot.configs).unwrap();
    let v =
        crate::resolve::resolve_value(m.value, &cfg.key, &cfg.value_type, &**client.env_lookup())
            .unwrap();
    assert_eq!(v.data, Some(ValueData::Int(1234)));
    assert_eq!(*lock(&asked), vec!["IS_A_NUMBER".to_owned()]);
}

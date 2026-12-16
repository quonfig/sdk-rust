//! Datadir mode: builds a config envelope from a workspace directory (plan
//! section 5.2), ported from `sdk-go/workspace_loader.go`.
//!
//! - Subdirectories are read in the order `configs`, `feature-flags`,
//!   `segments`, `log-levels`, then `secrets` last, so a secret shadows a
//!   same-key document (the store keeps the last config per key).
//! - Every file under `secrets/` is a secret, whatever its `type` says.
//! - Dotfiles and dot-directories are skipped; only `*.json` is read.
//!   `schemas/` is never read: those files are JSON Schema documents.
//! - A file that fails is skipped (reported in [`WorkspaceLoad::skipped`]);
//!   the load fails only when every file fails.
//! - A document with an empty key is not a config and is rejected.
//! - The environment is required and must exist, except that a named
//!   environment is accepted when the workspace lists none.
//!
//! The walk follows Go's `filepath.Walk`: entries in byte order of their
//! names, and symbolic links are not followed into directories.

use std::fmt;
use std::path::{Path, PathBuf};

use crate::config::{
    ConfigEnvelope, ConfigResponse, ConfigType, DecodeError, Environment, Meta, RuleSet, ValueType,
    effective_send_to_client_sdk,
};
use crate::jsonde::{Obj, null_default, obj, obj_vec, string_vec};

/// The subdirectories read, in order. `secrets` must stay last.
const WORKSPACE_SUBDIRECTORIES: &[&str] = &[
    "configs",
    "feature-flags",
    "segments",
    "log-levels",
    SECRETS_SUBDIRECTORY,
];

const SECRETS_SUBDIRECTORY: &str = "secrets";

/// One config document on disk (Go `workspaceConfig`).
#[derive(Clone, Debug, Default, serde::Deserialize)]
struct WorkspaceConfig {
    #[serde(default, deserialize_with = "null_default")]
    id: String,
    #[serde(default, deserialize_with = "null_default")]
    key: String,
    #[serde(rename = "type", default)]
    config_type: ConfigType,
    #[serde(rename = "valueType", default)]
    value_type: ValueType,
    #[serde(rename = "sendToClientSdk", default, deserialize_with = "null_default")]
    send_to_client_sdk: bool,
    #[serde(default, deserialize_with = "obj")]
    default: RuleSet,
    #[serde(default, deserialize_with = "obj_vec")]
    environments: Vec<Environment>,
}

/// A loaded workspace.
#[derive(Debug)]
pub(crate) struct WorkspaceLoad {
    pub(crate) envelope: ConfigEnvelope,
    /// Files left out, one message each (path and reason, never a value).
    pub(crate) skipped: Vec<String>,
}

/// Why a workspace did not load. The text names paths and reasons only.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WorkspaceError(String);

impl fmt::Display for WorkspaceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for WorkspaceError {}

/// Loads the workspace at `dir` for `environment` (Go
/// `loadWorkspaceEnvelope`).
pub(crate) fn load_workspace_envelope(
    dir: &Path,
    environment: Option<&str>,
) -> Result<WorkspaceLoad, WorkspaceError> {
    let (configs, skipped) = load_workspace_configs(dir)?;
    let environment = resolve_workspace_environment(dir, environment, &configs)?;

    let configs = configs
        .into_iter()
        .map(|cfg| {
            let environment = cfg.environments.into_iter().find(|e| e.id == environment);
            ConfigResponse {
                send_to_client_sdk: effective_send_to_client_sdk(
                    &cfg.config_type,
                    cfg.send_to_client_sdk,
                ),
                id: cfg.id,
                key: cfg.key,
                config_type: cfg.config_type,
                value_type: cfg.value_type,
                default: cfg.default,
                environment,
            }
        })
        .collect();

    Ok(WorkspaceLoad {
        envelope: ConfigEnvelope {
            configs,
            meta: Meta {
                version: "local".to_owned(),
                environment,
                workspace_id: workspace_id(dir),
                generation: 0,
            },
        },
        skipped,
    })
}

/// Go `filepath.Base(filepath.Clean(dir))`: `.` and `..` are resolved
/// lexically first, so `ws/sub/..` is `ws`, `x/..` is `.`, `/..` is `/` and
/// a leading `..` that cannot be resolved stays.
fn workspace_id(dir: &Path) -> String {
    use std::path::Component;
    let mut rooted = false;
    let mut parts: Vec<Component<'_>> = Vec::new();
    for c in dir.components() {
        match c {
            Component::Prefix(_) => parts.push(c),
            Component::RootDir => rooted = true,
            Component::CurDir => {}
            Component::ParentDir => match parts.last() {
                Some(Component::Normal(_)) => {
                    parts.pop();
                }
                // `..` at the root is the root.
                _ if rooted => {}
                _ => parts.push(c),
            },
            Component::Normal(_) => parts.push(c),
        }
    }
    match parts.last() {
        Some(Component::Normal(name)) => name.to_string_lossy().into_owned(),
        Some(Component::ParentDir) => "..".to_owned(),
        _ if rooted => std::path::MAIN_SEPARATOR.to_string(),
        _ => ".".to_owned(),
    }
}

/// Go `loadWorkspaceConfigs`: every config, in load order, and a message
/// for each file left out.
fn load_workspace_configs(
    dir: &Path,
) -> Result<(Vec<WorkspaceConfig>, Vec<String>), WorkspaceError> {
    let mut configs = Vec::new();
    let mut errs = Vec::new();

    for subdir in WORKSPACE_SUBDIRECTORIES {
        let path = dir.join(subdir);
        let meta = match std::fs::metadata(&path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(WorkspaceError(format!("stat {}: {e}", path.display())));
            }
        };
        if !meta.is_dir() {
            continue;
        }
        let is_secrets = *subdir == SECRETS_SUBDIRECTORY;
        walk(&path, &mut |file| match load_workspace_config_file(file) {
            Ok(mut cfg) => {
                if is_secrets {
                    cfg.config_type = ConfigType::Secret;
                }
                configs.push(cfg);
            }
            Err(reason) => errs.push(format!("parse {}: {reason}", file.display())),
        });
    }

    if configs.is_empty() && !errs.is_empty() {
        return Err(WorkspaceError(format!(
            "failed to load any workspace configs: {}",
            errs.join("; ")
        )));
    }
    Ok((configs, errs))
}

/// Go `filepath.Walk` with the loader's filter: calls `f` for every
/// `*.json` file that is not a dotfile and not under a dot-directory, in
/// byte order of names. Like Walk it uses `lstat`, so a symbolic link is
/// never descended into (a link to a file is still read). Entries that
/// cannot be read are skipped silently, as the Go walk callback does.
fn walk(path: &Path, f: &mut dyn FnMut(&Path)) {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return;
    };
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if meta.is_dir() {
        if name.starts_with('.') && name != "." {
            return;
        }
        let Ok(entries) = std::fs::read_dir(path) else {
            return;
        };
        let mut children: Vec<PathBuf> = entries.filter_map(Result::ok).map(|e| e.path()).collect();
        children.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
        for child in children {
            walk(&child, f);
        }
        return;
    }
    if name.starts_with('.') || path.extension().is_none_or(|e| e != "json") {
        return;
    }
    f(path);
}

/// Go `loadWorkspaceConfigFile`. The error is a reason with no value in it.
fn load_workspace_config_file(path: &Path) -> Result<WorkspaceConfig, String> {
    let data = std::fs::read(path).map_err(|e| format!("read file: {e}"))?;
    let Obj(cfg) = serde_json::from_slice::<Obj<WorkspaceConfig>>(&data)
        .map_err(|e| format!("unmarshal: {}", DecodeError::from_json(&e)))?;
    // A zero-valued key means this is not a Config (for example a JSON
    // Schema document). Reject it rather than store an empty-key stub.
    if cfg.key.is_empty() {
        return Err("config has empty key — file is not a Quonfig Config".to_owned());
    }
    Ok(cfg)
}

/// Go `resolveWorkspaceEnvironment`.
fn resolve_workspace_environment(
    dir: &Path,
    environment: Option<&str>,
    configs: &[WorkspaceConfig],
) -> Result<String, WorkspaceError> {
    let available = workspace_environment_names(dir, configs);
    if let Some(env) = environment.filter(|e| !e.is_empty()) {
        if available.is_empty() || available.iter().any(|a| a == env) {
            return Ok(env.to_owned());
        }
        return Err(WorkspaceError(format!(
            "environment {env:?} not found in workspace; available environments: {}",
            available.join(", ")
        )));
    }
    // No auto-selection: datadir mode always needs an explicit environment.
    const HOW: &str = "set the environment(..) builder option or the QUONFIG_ENVIRONMENT env var";
    if available.is_empty() {
        return Err(WorkspaceError(format!(
            "environment required for datadir mode; {HOW}"
        )));
    }
    Err(WorkspaceError(format!(
        "environment required for datadir mode (available: {}); {HOW}",
        available.join(", ")
    )))
}

/// Go `workspaceEnvironmentNames`: the `environments` list in
/// `quonfig.json` when it has one, else every config's environment ids,
/// trimmed and de-duplicated. Sorted either way.
fn workspace_environment_names(dir: &Path, configs: &[WorkspaceConfig]) -> Vec<String> {
    let listed = read_environment_names(&dir.join("quonfig.json"));
    if !listed.is_empty() {
        return listed;
    }
    let mut names: Vec<String> = Vec::new();
    for cfg in configs {
        for env in &cfg.environments {
            let name = env.id.trim();
            if !name.is_empty() && !names.iter().any(|n| n == name) {
                names.push(name.to_owned());
            }
        }
    }
    names.sort();
    names
}

/// Go `readEnvironmentNames`: empty when the file is missing or invalid.
fn read_environment_names(path: &Path) -> Vec<String> {
    #[derive(Default, serde::Deserialize)]
    struct QuonfigJson {
        #[serde(default, deserialize_with = "string_vec")]
        environments: Vec<String>,
    }
    let Ok(data) = std::fs::read(path) else {
        return Vec::new();
    };
    let Ok(Obj(doc)) = serde_json::from_slice::<Obj<QuonfigJson>>(&data) else {
        return Vec::new();
    };
    let mut names = doc.environments;
    names.sort();
    names
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::config::ValueData;
    use std::collections::HashMap;
    use std::fs;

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

    const FLAG_PROD: &str = r#"{
        "id":"cfg-1",
        "key":"flag",
        "type":"feature_flag",
        "valueType":"bool",
        "sendToClientSdk":false,
        "default":{"rules":[{"criteria":[{"operator":"ALWAYS_TRUE"}],"value":{"type":"bool","value":false}}]},
        "environments":[
            {"id":"Production","rules":[{"criteria":[{"operator":"ALWAYS_TRUE"}],"value":{"type":"bool","value":true}}]}
        ]
    }"#;

    /// A fresh temp dir, removed on drop. std has no tempdir and the plan
    /// adds no crate for it.
    pub(crate) struct TempDir(PathBuf);

    impl TempDir {
        pub(crate) fn new() -> Self {
            static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let p = std::env::temp_dir().join(format!(
                "quonfig-ws-{}-{n}-{}",
                std::process::id(),
                fastrand::u64(..)
            ));
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }

        pub(crate) fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Go `writeWorkspaceFiles`: an `environments.json` (which the loader
    /// does not read) plus the given files.
    pub(crate) fn write_workspace(files: &[(&str, &str)]) -> TempDir {
        let dir = TempDir::new();
        fs::write(
            dir.path().join("environments.json"),
            r#"{"prod":"Production","staging":"Staging"}"#,
        )
        .unwrap();
        for (path, contents) in files {
            let full = dir.path().join(path);
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            fs::write(full, contents).unwrap();
        }
        dir
    }

    fn by_key(load: &WorkspaceLoad) -> HashMap<&str, &ConfigResponse> {
        load.envelope
            .configs
            .iter()
            .map(|c| (c.key.as_str(), c))
            .collect()
    }

    fn first_env_value(c: &ConfigResponse) -> Option<ValueData> {
        c.environment.as_ref()?.rules.first()?.value.data.clone()
    }

    fn config(key: &str, config_type: &str, value: &str) -> String {
        format!(
            r#"{{"id":"{key}","key":"{key}","type":"{config_type}","valueType":"string","default":{{"rules":[{{"criteria":[{{"operator":"ALWAYS_TRUE"}}],"value":{{"type":"string","value":"{value}"}}}}]}}}}"#
        )
    }

    // --- workspace_loader_test.go ----------------------------------------

    #[test]
    fn explicit_environment_selects_its_rules() {
        let dir = write_workspace(&[("feature-flags/flag.json", FLAG_PROD_STAGING)]);
        let load = load_workspace_envelope(dir.path(), Some("Production")).unwrap();
        assert!(load.skipped.is_empty(), "{:?}", load.skipped);
        let flag = by_key(&load)["flag"];
        assert_eq!(flag.environment.as_ref().unwrap().id, "Production");
        assert_eq!(first_env_value(flag), Some(ValueData::Bool(true)));
        assert_eq!(load.envelope.meta.environment, "Production");
        assert_eq!(load.envelope.meta.version, "local");
        assert_eq!(load.envelope.meta.generation, 0);
        assert!(load.envelope.validate().is_ok());

        let staging = load_workspace_envelope(dir.path(), Some("Staging")).unwrap();
        assert_eq!(
            first_env_value(by_key(&staging)["flag"]),
            Some(ValueData::Bool(false))
        );
    }

    #[test]
    fn requires_environment_when_workspace_is_ambiguous() {
        let dir = write_workspace(&[("feature-flags/flag.json", FLAG_PROD_STAGING)]);
        let err = load_workspace_envelope(dir.path(), None).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("environment required for datadir mode"),
            "{msg}"
        );
        assert!(msg.contains("available: Production, Staging"), "{msg}");
        assert!(
            msg.contains("environment("),
            "names the builder option: {msg}"
        );
        assert!(msg.contains("QUONFIG_ENVIRONMENT"), "{msg}");
    }

    #[test]
    fn requires_environment_even_when_workspace_lists_none() {
        let dir = write_workspace(&[("configs/a.json", &config("a", "config", "x"))]);
        let msg = load_workspace_envelope(dir.path(), None)
            .unwrap_err()
            .to_string();
        assert!(
            msg.contains("environment required for datadir mode;"),
            "{msg}"
        );
        assert!(!msg.contains("available"), "{msg}");
    }

    #[test]
    fn skips_invalid_files_when_others_load() {
        let dir = write_workspace(&[
            ("feature-flags/good.json", FLAG_PROD),
            ("feature-flags/bad.json", r#"{"id":"#),
        ]);
        let load = load_workspace_envelope(dir.path(), Some("Production")).unwrap();
        assert_eq!(
            first_env_value(by_key(&load)["flag"]),
            Some(ValueData::Bool(true))
        );
        assert_eq!(load.skipped.len(), 1, "{:?}", load.skipped);
        assert!(load.skipped[0].contains("bad.json"), "{:?}", load.skipped);
    }

    #[test]
    fn forces_send_to_client_sdk_true_for_feature_flags() {
        let dir = write_workspace(&[
            (
                "feature-flags/flag-a.json",
                r#"{"id":"flag-a","key":"flag-a","type":"feature_flag","valueType":"bool",
                    "default":{"rules":[{"criteria":[{"operator":"ALWAYS_TRUE"}],"value":{"type":"bool","value":true}}]},
                    "environments":[{"id":"Production","rules":[{"criteria":[{"operator":"ALWAYS_TRUE"}],"value":{"type":"bool","value":true}}]}]}"#,
            ),
            (
                "feature-flags/flag-b.json",
                r#"{"id":"flag-b","key":"flag-b","type":"feature_flag","valueType":"bool","sendToClientSdk":false,
                    "default":{"rules":[{"criteria":[{"operator":"ALWAYS_TRUE"}],"value":{"type":"bool","value":true}}]},
                    "environments":[{"id":"Production","rules":[{"criteria":[{"operator":"ALWAYS_TRUE"}],"value":{"type":"bool","value":true}}]}]}"#,
            ),
            ("configs/cfg-a.json", &config("cfg-a", "config", "x")),
        ]);
        let load = load_workspace_envelope(dir.path(), Some("Production")).unwrap();
        assert!(load.skipped.is_empty(), "{:?}", load.skipped);
        let m = by_key(&load);
        assert!(m["flag-a"].send_to_client_sdk);
        assert!(m["flag-b"].send_to_client_sdk);
        assert!(!m["cfg-a"].send_to_client_sdk);
    }

    #[test]
    fn excludes_schemas_directory() {
        let dir = write_workspace(&[
            ("feature-flags/flag.json", FLAG_PROD),
            (
                "schemas/my-schema.json",
                r#"{"$schema":"https://json-schema.org/draft/2020-12/schema","$id":"my-schema","type":"object","properties":{"name":{"type":"string"}}}"#,
            ),
        ]);
        let load = load_workspace_envelope(dir.path(), Some("Production")).unwrap();
        assert!(load.skipped.is_empty(), "{:?}", load.skipped);
        assert_eq!(load.envelope.configs.len(), 1);
        assert_eq!(load.envelope.configs[0].key, "flag");
    }

    #[test]
    fn fails_when_no_workspace_files_load() {
        let dir = write_workspace(&[("feature-flags/bad.json", r#"{"id":"#)]);
        let msg = load_workspace_envelope(dir.path(), Some("Production"))
            .unwrap_err()
            .to_string();
        assert!(
            msg.contains("failed to load any workspace configs"),
            "{msg}"
        );
        assert!(msg.contains("bad.json"), "{msg}");
    }

    // --- Loader rules from workspace_loader.go (plan section 5.2) ---------

    #[test]
    fn secrets_load_last_and_shadow_a_same_key_document() {
        let dir = write_workspace(&[
            (
                "configs/db.password.json",
                &config("db.password", "config", "plain"),
            ),
            // The type on disk says config; secrets/ forces secret.
            (
                "secrets/db.password.json",
                &config("db.password", "config", "qf1-cipher"),
            ),
        ]);
        let load = load_workspace_envelope(dir.path(), Some("Production")).unwrap();
        let configs = &load.envelope.configs;
        let last = configs.iter().rfind(|c| c.key == "db.password").unwrap();
        assert_eq!(last.config_type, ConfigType::Secret);
        assert_eq!(
            last.default.rules[0].value.data,
            Some(ValueData::String("qf1-cipher".into()))
        );
        let first = configs.iter().find(|c| c.key == "db.password").unwrap();
        assert_eq!(first.config_type, ConfigType::Config);
    }

    #[test]
    fn subdirectories_load_in_order_and_files_in_name_order() {
        let dir = write_workspace(&[
            ("log-levels/l.json", &config("l", "log_level", "x")),
            ("segments/s.json", &config("s", "segment", "x")),
            ("feature-flags/b.json", &config("f-b", "feature_flag", "x")),
            ("feature-flags/a.json", &config("f-a", "feature_flag", "x")),
            (
                "feature-flags/sub/z.json",
                &config("f-sub", "feature_flag", "x"),
            ),
            ("configs/c.json", &config("c", "config", "x")),
            ("secrets/s.json", &config("sec", "secret", "x")),
        ]);
        let load = load_workspace_envelope(dir.path(), Some("Production")).unwrap();
        let keys: Vec<&str> = load
            .envelope
            .configs
            .iter()
            .map(|c| c.key.as_str())
            .collect();
        assert_eq!(keys, ["c", "f-a", "f-b", "f-sub", "s", "l", "sec"]);
    }

    #[test]
    fn skips_dotfiles_dot_directories_and_non_json() {
        let dir = write_workspace(&[
            ("configs/good.json", &config("good", "config", "x")),
            (
                "configs/.hidden.json",
                &config("hidden-file", "config", "x"),
            ),
            ("configs/.git/x.json", &config("hidden-dir", "config", "x")),
            ("configs/notes.txt", "not json"),
            ("configs/upper.JSON", &config("upper", "config", "x")),
            ("configs/README", "readme"),
        ]);
        let load = load_workspace_envelope(dir.path(), Some("Production")).unwrap();
        assert!(load.skipped.is_empty(), "{:?}", load.skipped);
        let keys: Vec<&str> = load
            .envelope
            .configs
            .iter()
            .map(|c| c.key.as_str())
            .collect();
        assert_eq!(keys, ["good"]);
    }

    #[test]
    fn empty_key_document_is_rejected() {
        let dir = write_workspace(&[
            ("configs/good.json", &config("good", "config", "x")),
            ("configs/nokey.json", r#"{"id":"x","type":"config"}"#),
        ]);
        let load = load_workspace_envelope(dir.path(), Some("Production")).unwrap();
        assert_eq!(load.envelope.configs.len(), 1);
        assert_eq!(load.skipped.len(), 1);
        assert!(load.skipped[0].contains("empty key"), "{:?}", load.skipped);
    }

    #[test]
    fn named_environment_must_exist_in_the_workspace() {
        let dir = write_workspace(&[("feature-flags/flag.json", FLAG_PROD_STAGING)]);
        let msg = load_workspace_envelope(dir.path(), Some("Dev"))
            .unwrap_err()
            .to_string();
        assert_eq!(
            msg,
            r#"environment "Dev" not found in workspace; available environments: Production, Staging"#
        );
    }

    #[test]
    fn named_environment_is_accepted_when_the_workspace_lists_none() {
        let dir = write_workspace(&[("configs/a.json", &config("a", "config", "x"))]);
        let load = load_workspace_envelope(dir.path(), Some("Anything")).unwrap();
        assert_eq!(load.envelope.meta.environment, "Anything");
        assert!(load.envelope.configs[0].environment.is_none());
    }

    #[test]
    fn quonfig_json_environments_take_precedence() {
        let dir = write_workspace(&[
            ("quonfig.json", r#"{"environments":["Staging","Dev"]}"#),
            ("feature-flags/flag.json", FLAG_PROD),
        ]);
        // Production appears only in the config's environments, which are
        // not consulted when quonfig.json lists environments.
        let msg = load_workspace_envelope(dir.path(), Some("Production"))
            .unwrap_err()
            .to_string();
        assert!(
            msg.contains("available environments: Dev, Staging"),
            "{msg}"
        );
        let load = load_workspace_envelope(dir.path(), Some("Dev")).unwrap();
        assert!(by_key(&load)["flag"].environment.is_none());
    }

    #[test]
    fn unreadable_quonfig_json_falls_back_to_config_environments() {
        let dir = write_workspace(&[
            ("quonfig.json", r#"{"environments":"Production"}"#),
            ("feature-flags/flag.json", FLAG_PROD_STAGING),
        ]);
        let msg = load_workspace_envelope(dir.path(), None)
            .unwrap_err()
            .to_string();
        assert!(msg.contains("available: Production, Staging"), "{msg}");
    }

    #[test]
    fn config_environment_names_are_trimmed_and_deduplicated() {
        let a = FLAG_PROD.replace(r#""id":"Production""#, r#""id":" Production ""#);
        let dir = write_workspace(&[
            ("feature-flags/a.json", &a),
            (
                "feature-flags/b.json",
                &FLAG_PROD.replace(r#""key":"flag""#, r#""key":"flag2""#),
            ),
        ]);
        let msg = load_workspace_envelope(dir.path(), None)
            .unwrap_err()
            .to_string();
        assert!(msg.contains("(available: Production)"), "{msg}");
    }

    #[test]
    fn workspace_id_is_the_directory_name() {
        let dir = write_workspace(&[("configs/a.json", &config("a", "config", "x"))]);
        let load = load_workspace_envelope(dir.path(), Some("P")).unwrap();
        assert_eq!(
            load.envelope.meta.workspace_id,
            dir.path().file_name().unwrap().to_string_lossy()
        );
        let with_slash = PathBuf::from(format!("{}/", dir.path().display()));
        let load = load_workspace_envelope(&with_slash, Some("P")).unwrap();
        assert_eq!(
            load.envelope.meta.workspace_id,
            dir.path().file_name().unwrap().to_string_lossy()
        );
    }

    #[test]
    fn workspace_id_cleans_the_path_like_go() {
        // Go filepath.Base(filepath.Clean(dir)).
        for (dir, want) in [
            ("ws", "ws"),
            ("ws/", "ws"),
            ("ws/sub/..", "ws"),
            ("./x/..", "."),
            ("../ws/..", ".."),
            ("a/./b/.", "b"),
            ("/a/..", "/"),
            ("/..", "/"),
            ("/", "/"),
            (".", "."),
            ("..", ".."),
            ("../..", ".."),
            ("a/b/../../c", "c"),
        ] {
            assert_eq!(workspace_id(Path::new(dir)), want, "{dir}");
        }
    }

    #[test]
    fn workspace_id_with_dotdot_is_the_real_directory_name() {
        let dir = write_workspace(&[("configs/a.json", &config("a", "config", "x"))]);
        let with_dotdot = dir.path().join("sub").join("..");
        let load = load_workspace_envelope(&with_dotdot, Some("P")).unwrap();
        assert_eq!(
            load.envelope.meta.workspace_id,
            dir.path().file_name().unwrap().to_string_lossy()
        );
    }

    #[test]
    fn a_missing_workspace_has_nothing_to_load() {
        // Go: every subdirectory is missing, no file fails, so the load
        // "succeeds" with no configs and then needs an environment.
        let dir = TempDir::new();
        let missing = dir.path().join("nope");
        let load = load_workspace_envelope(&missing, Some("P")).unwrap();
        assert!(load.envelope.configs.is_empty());
    }

    #[test]
    fn skipped_messages_never_quote_values() {
        let bad = r#"{"key":"k","type":"config","valueType":"bool","default":{"rules":[{"value":{"type":"bool","value":"hunter2-secret"}}]}}"#;
        let dir = write_workspace(&[
            ("configs/good.json", &config("good", "config", "x")),
            ("configs/bad.json", bad),
        ]);
        let load = load_workspace_envelope(dir.path(), Some("P")).unwrap();
        assert_eq!(load.skipped.len(), 1);
        assert!(!load.skipped[0].contains("hunter2"), "{:?}", load.skipped);
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_directories_are_not_followed() {
        let dir = write_workspace(&[("configs/good.json", &config("good", "config", "x"))]);
        let elsewhere = TempDir::new();
        fs::write(
            elsewhere.path().join("linked.json"),
            config("linked", "config", "x"),
        )
        .unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), dir.path().join("configs/sub")).unwrap();
        let load = load_workspace_envelope(dir.path(), Some("P")).unwrap();
        let keys: Vec<&str> = load
            .envelope
            .configs
            .iter()
            .map(|c| c.key.as_str())
            .collect();
        assert_eq!(keys, ["good"]);
    }

    /// The whole ITD datadir fixture loads with nothing skipped, so every
    /// shape it uses decodes.
    #[test]
    fn itd_integration_tests_workspace_loads_without_skips() {
        let dir = crate::testitd::itd_path(&["data", "integration-tests"]);
        let load = load_workspace_envelope(&dir, Some("Production")).unwrap();
        assert!(load.skipped.is_empty(), "{:#?}", load.skipped);
        let string = by_key(&load)["brand.new.string"];
        assert_eq!(string.value_type, ValueType::String);
        let total: usize = WORKSPACE_SUBDIRECTORIES
            .iter()
            .map(|s| crate::testitd::count_json_files(&dir.join(s)))
            .sum();
        assert_eq!(load.envelope.configs.len(), total);
    }
}

//! The client and its builder (plan sections 5.1, 5.2 and 5.7).
//!
//! Milestone 2 has datadir mode only, and no evaluation: `build()` loads and
//! installs the workspace. Delivery mode (an SDK key without a datadir)
//! arrives with the transport in milestone 8.

use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use arc_swap::ArcSwapOption;

use crate::config::{ConfigEnvelope, effective_send_to_client_sdk};
use crate::env::BootstrapEnv;
use crate::error::BuildError;
use crate::eval::Compiled;
use crate::resolve::{EnvLookup, process_env_lookup};
use crate::sync::lock;
use crate::workspace::load_workspace_envelope;

/// An installed config set, compiled for evaluation in its environment.
/// Readers load it without a lock (plan section 6.7).
#[derive(Debug)]
#[allow(dead_code)] // env_id and version are read from milestone 4
pub(crate) struct Snapshot {
    pub(crate) configs: HashMap<Box<str>, Arc<Compiled>>,
    pub(crate) env_id: Box<str>,
    pub(crate) version: Box<str>,
    pub(crate) generation: i64,
}

impl Snapshot {
    /// Go `runtimeStore.Update`: one config per key, the last one wins.
    /// Each config is compiled for the envelope's environment.
    fn from_envelope(envelope: ConfigEnvelope) -> Self {
        let env_id = envelope.meta.environment;
        let mut configs = HashMap::with_capacity(envelope.configs.len());
        for mut cfg in envelope.configs {
            cfg.send_to_client_sdk =
                effective_send_to_client_sdk(&cfg.config_type, cfg.send_to_client_sdk);
            let key = cfg.key.clone().into_boxed_str();
            configs.insert(key, Arc::new(Compiled::new(cfg, &env_id)));
        }
        Self {
            configs,
            env_id: env_id.into_boxed_str(),
            version: envelope.meta.version.into_boxed_str(),
            generation: envelope.meta.generation,
        }
    }
}

/// Install bookkeeping (Go's `heldGeneration` and `configInstalls`). The
/// generation guard of milestone 8 decides installs under this lock.
#[derive(Debug, Default)]
struct InstallState {
    held_generation: i64,
    installs: u64,
}

/// State shared by every handle to one client.
struct Shared {
    snapshot: ArcSwapOption<Snapshot>,
    install: Mutex<InstallState>,
    /// Reads ENV_VAR-provided values (and, from milestone 5, qf1 keysets).
    env_lookup: EnvLookup,
}

impl Shared {
    fn new(env_lookup: EnvLookup) -> Self {
        Self {
            snapshot: ArcSwapOption::empty(),
            install: Mutex::new(InstallState::default()),
            env_lookup,
        }
    }

    /// Go `installEnvelope`. The snapshot is built before taking the lock.
    fn install(&self, envelope: ConfigEnvelope) {
        let snapshot = Arc::new(Snapshot::from_envelope(envelope));
        let mut state = lock(&self.install);
        // An unversioned install (generation <= 0) carries no ordering
        // information, so it never lowers a held generation (qfg-9dxb.3).
        if snapshot.generation > 0 {
            state.held_generation = snapshot.generation;
        }
        state.installs += 1;
        self.snapshot.store(Some(snapshot));
    }
}

/// A Quonfig client. Cheap to clone; every clone shares one client.
#[derive(Clone)]
pub struct Client {
    shared: Arc<Shared>,
}

impl fmt::Debug for Client {
    // Never print the snapshot: config values may be confidential.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = lock(&self.shared.install);
        f.debug_struct("Client")
            .field("config_install_count", &state.installs)
            .field("held_generation", &state.held_generation)
            .finish_non_exhaustive()
    }
}

impl Client {
    /// Starts building a client.
    pub fn builder() -> ClientBuilder {
        ClientBuilder::default()
    }

    /// How many times a config set has been installed over the client's
    /// life, on every install path (Go `ConfigInstallCount`). A datadir
    /// client installs once, in `build()`.
    pub fn config_install_count(&self) -> u64 {
        lock(&self.shared.install).installs
    }

    /// The generation of the config set the client holds: 0 before the
    /// first install, for a datadir client, or when the server predates the
    /// generation watermark. An unversioned install never lowers it, so it
    /// is the highest generation installed so far (Go `HeldGeneration`).
    pub fn held_generation(&self) -> i64 {
        lock(&self.shared.install).held_generation
    }

    /// The installed snapshot, if any.
    #[cfg_attr(not(feature = "test-hooks"), allow(dead_code))] // read by the getters from milestone 4
    pub(crate) fn snapshot(&self) -> Option<Arc<Snapshot>> {
        self.shared.snapshot.load_full()
    }

    /// The lookup for ENV_VAR-provided values.
    #[cfg_attr(not(feature = "test-hooks"), allow(dead_code))] // read by the getters from milestone 4
    pub(crate) fn env_lookup(&self) -> &EnvLookup {
        &self.shared.env_lookup
    }
}

/// Builds a [`Client`]. See [`Client::builder`].
#[derive(Default)]
pub struct ClientBuilder {
    sdk_key: Option<String>,
    datadir: Option<PathBuf>,
    environment: Option<String>,
    env_lookup: Option<EnvLookup>,
    bootstrap_env: BootstrapEnv,
}

/// Prints the settings without the SDK key, so a logged or `dbg!`-ed
/// builder never leaks it.
impl std::fmt::Debug for ClientBuilder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClientBuilder")
            .field("sdk_key", &self.sdk_key.as_ref().map(|_| "<redacted>"))
            .field("datadir", &self.datadir)
            .field("environment", &self.environment)
            .field("env_lookup", &self.env_lookup.as_ref().map(|_| "<fn>"))
            .field("bootstrap_env", &self.bootstrap_env)
            .finish()
    }
}

impl ClientBuilder {
    /// The backend SDK key. When not set, `QUONFIG_BACKEND_SDK_KEY` is used.
    /// An empty key is rejected by [`build`](Self::build).
    pub fn sdk_key(mut self, key: impl Into<String>) -> Self {
        self.sdk_key = Some(key.into());
        self
    }

    /// Loads configs from a local Quonfig workspace directory instead of
    /// the delivery service. `QUONFIG_DIR` is not read. An empty path is
    /// rejected by [`build`](Self::build).
    pub fn datadir(mut self, path: impl Into<PathBuf>) -> Self {
        self.datadir = Some(path.into());
        self
    }

    /// The environment to load in datadir mode. When not set,
    /// `QUONFIG_ENVIRONMENT` is used. Datadir mode requires one.
    pub fn environment(mut self, environment: impl Into<String>) -> Self {
        self.environment = Some(environment.into());
        self
    }

    /// How the client reads the environment variables that ENV_VAR-provided
    /// config values name (and qf1 keysets). Defaults to the process
    /// environment (`std::env::var`). It is never used for the SDK's own
    /// `QUONFIG_*` bootstrap variables. Return `None` for an unset variable.
    pub fn env_lookup(
        mut self,
        lookup: impl Fn(&str) -> Option<String> + Send + Sync + 'static,
    ) -> Self {
        self.env_lookup = Some(Arc::new(lookup));
        self
    }

    /// Reads bootstrap variables from a map instead of the process
    /// environment. Test seam (plan section 5.1); not covered by semver.
    #[cfg(feature = "test-hooks")]
    #[doc(hidden)]
    pub fn bootstrap_env(self, env: crate::test_hooks::BootstrapEnv) -> Self {
        self.with_bootstrap_env(env.0)
    }

    #[cfg(any(test, feature = "test-hooks"))]
    pub(crate) fn with_bootstrap_env(mut self, env: BootstrapEnv) -> Self {
        self.bootstrap_env = env;
        self
    }

    /// Builds the client.
    ///
    /// With a datadir, loads and installs the workspace before returning.
    ///
    /// # Errors
    ///
    /// [`BuildError::Config`] for invalid settings, or for neither an SDK key
    /// nor a datadir; [`BuildError::Datadir`] when the workspace does not
    /// load.
    pub fn build(self) -> Result<Client, BuildError> {
        // Per-option validation, before any I/O (sdk-go options.go).
        if self.sdk_key.as_deref() == Some("") {
            return Err(BuildError::Config("SDK key must not be empty".into()));
        }
        if self
            .datadir
            .as_ref()
            .is_some_and(|d| d.as_os_str().is_empty())
        {
            return Err(BuildError::Config("datadir must not be empty".into()));
        }
        if self.environment.as_deref() == Some("") {
            return Err(BuildError::Config("environment must not be empty".into()));
        }

        // Env overrides fill only what the caller did not set, and an empty
        // variable counts as unset (sdk-go quonfig.go:178-183).
        let env = &self.bootstrap_env;
        let from_env = |name: &str| env.get(name).filter(|v| !v.is_empty());
        let environment = self.environment.or_else(|| from_env("QUONFIG_ENVIRONMENT"));
        let sdk_key = self.sdk_key.or_else(|| from_env("QUONFIG_BACKEND_SDK_KEY"));

        let shared = Shared::new(self.env_lookup.unwrap_or_else(process_env_lookup));

        if let Some(datadir) = self.datadir {
            let load = load_workspace_envelope(&datadir, environment.as_deref())
                .map_err(|e| BuildError::Datadir(e.to_string()))?;
            if !load.skipped.is_empty() {
                log::warn!(
                    target: "quonfig",
                    "quonfig: datadir load skipped unreadable config files datadir={:?} err={:?}",
                    datadir.display().to_string(),
                    load.skipped.join("; ")
                );
            }
            shared.install(load.envelope);
            return Ok(Client {
                shared: Arc::new(shared),
            });
        }

        if sdk_key.is_none() {
            // D6 (c): a construction error, as Node, Ruby, Java and .NET do.
            return Err(BuildError::Config(
                "no SDK key and no datadir: set sdk_key(..) or QUONFIG_BACKEND_SDK_KEY to load \
                 from Quonfig, or datadir(..) to load a local workspace"
                    .into(),
            ));
        }
        // TODO(milestone 8): delivery mode (hedged fetch, init policy).
        Err(BuildError::Config(
            "delivery mode (an SDK key without a datadir) is not implemented yet".into(),
        ))
    }
}

#[cfg(test)]
mod tests;

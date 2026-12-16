//! The client and its builder (plan sections 5.1, 5.2, 5.6 and 5.7).
//!
//! Datadir mode only so far: `build()` loads and installs the workspace.
//! Delivery mode (an SDK key without a datadir) arrives with the transport
//! in milestone 8.
//!
//! Ownership (plan section 5.7): a [`Client`] is a cheap handle onto an
//! `Arc<Handle>`; the handle owns the SDK threads and holds an
//! `Arc<Shared>` with everything evaluation and the install paths read.
//! Background work holds `Arc<Shared>` only, never the handle, so dropping
//! the last `Client` shuts the client down.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::thread::JoinHandle;
use std::time::Duration;

use arc_swap::ArcSwapOption;

use crate::callbacks::{Callbacks, ConfigUpdateFn};
use crate::config::{ConfigEnvelope, effective_send_to_client_sdk};
use crate::context::Contexts;
use crate::env::BootstrapEnv;
use crate::error::BuildError;
use crate::eval::Compiled;
use crate::qf1::Reader;
use crate::resolve::{EnvLookup, process_env_lookup};
use crate::runtime::{RuntimeOptions, SdkRuntime, on_sdk_thread};
use crate::sync::lock;
use crate::telemetry::worker::{Command, Reply, Worker};
use crate::telemetry::{ContextTelemetryMode, Options as TelemetryOptions, Recorder};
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

/// State shared by every handle to one client and by its install paths.
pub(crate) struct Shared {
    pub(crate) snapshot: ArcSwapOption<Snapshot>,
    install: Mutex<InstallState>,
    /// Reads ENV_VAR-provided values.
    pub(crate) env_lookup: EnvLookup,
    /// Decrypts qf1 secrets, reading keysets through `env_lookup`. It
    /// outlives installs, so its keyset cache does too.
    pub(crate) secrets: Reader,
    /// Whether getters may answer from the snapshot (Go `transport == nil
    /// || initialized`). A datadir client is ready from `build()`.
    pub(crate) ready: AtomicBool,
    /// The oldest context tier: the dev context with the global context
    /// merged over it. Empty when neither is set.
    pub(crate) base_context: Contexts,
    /// The config key `should_log_path` reads.
    pub(crate) logger_key: Option<String>,
    /// Keys whose failed read has been logged (Go `readFailureWarned`).
    pub(crate) read_failure_warned: Mutex<HashSet<Box<str>>>,
    /// Keys whose missing hash property has been logged (Go
    /// `hashPropertyWarned`).
    pub(crate) hash_property_warned: Mutex<HashSet<Box<str>>>,
    /// The `on_config_update` delivery queue, when a callback is set.
    pub(crate) callbacks: Option<Callbacks>,
    /// The getters' side of telemetry, when telemetry is on.
    pub(crate) telemetry: Option<Arc<Recorder>>,
}

impl Shared {
    pub(crate) fn new(env_lookup: EnvLookup) -> Self {
        Self {
            snapshot: ArcSwapOption::empty(),
            install: Mutex::new(InstallState::default()),
            secrets: Reader::new(Arc::clone(&env_lookup)),
            env_lookup,
            ready: AtomicBool::new(false),
            base_context: Contexts::new(),
            logger_key: None,
            read_failure_warned: Mutex::new(HashSet::new()),
            hash_property_warned: Mutex::new(HashSet::new()),
            callbacks: None,
            telemetry: None,
        }
    }

    /// Go `installEnvelope`. The snapshot is built before taking the lock.
    /// The caller delivers `on_config_update` afterwards, with no lock held
    /// ([`Self::deliver_config_updates`]).
    pub(crate) fn install(&self, envelope: ConfigEnvelope) {
        let snapshot = Arc::new(Snapshot::from_envelope(envelope));
        let mut state = lock(&self.install);
        // An unversioned install (generation <= 0) carries no ordering
        // information, so it never lowers a held generation (qfg-9dxb.3).
        if snapshot.generation > 0 {
            state.held_generation = snapshot.generation;
        }
        state.installs += 1;
        self.snapshot.store(Some(snapshot));
        self.ready.store(true, Ordering::Release);
    }

    /// Queues `on_config_update` for one install. With `wait`, returns once
    /// it has run (plan D9 (a)), except on an SDK thread, where waiting
    /// could deadlock.
    pub(crate) fn deliver_config_updates(&self, wait: bool) {
        if let Some(cb) = &self.callbacks {
            cb.deliver(wait);
        }
    }

    /// Logs once per key that a read returned no value (Go
    /// `warnReadFailure`).
    pub(crate) fn warn_read_failure(&self, key: &str, reason: &str) {
        if first_time(&self.read_failure_warned, key) {
            log::warn!(
                target: "quonfig",
                "quonfig: read of {key:?} returned no value; the caller's default applies: {reason}"
            );
        }
    }

    /// Logs once per key that a weighted rollout hashed a missing property
    /// (Go `warnHashPropertyMissing`).
    pub(crate) fn warn_hash_property_missing(&self, key: &str, prop: &str) {
        if first_time(&self.hash_property_warned, key) {
            log::warn!(
                target: "quonfig",
                "quonfig: weighted rollout for {key:?} hashes on {prop:?} which is missing from context; hashing an empty value instead"
            );
        }
    }
}

/// Records `key` in `set`; true the first time. Allocates only then, so a
/// repeat on the read path stays allocation-free.
fn first_time(set: &Mutex<HashSet<Box<str>>>, key: &str) -> bool {
    let mut set = lock(set);
    if set.contains(key) {
        return false;
    }
    set.insert(key.into())
}

/// Owns the SDK threads of one client. Dropping the last [`Client`] drops
/// it, which shuts the client down without blocking.
pub(crate) struct Handle {
    pub(crate) shared: Arc<Shared>,
    callback_thread: Mutex<Option<JoinHandle<()>>>,
    closed: AtomicBool,
    telemetry: Option<TelemetryTask>,
}

/// The telemetry task and the SDK runtime it runs on.
pub(crate) struct TelemetryTask {
    commands: tokio::sync::mpsc::UnboundedSender<Command>,
    runtime: Mutex<Option<SdkRuntime>>,
    /// The answer to a close() asked for from an SDK thread, which could
    /// not wait for it. A later close() from the application waits here
    /// before it stops the runtime, so the final send is not cancelled.
    pending_close: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    #[cfg(feature = "test-hooks")]
    pub(crate) diagnostics: crate::test_hooks::Diagnostics,
}

/// How long a blocking `close()` or `flush()` waits, in real time, for the
/// telemetry task's answer. The task bounds its own send to 5s on the SDK
/// clock; this only guards against a stalled runtime.
const TELEMETRY_REPLY_BOUND: Duration = Duration::from_secs(10);

impl TelemetryTask {
    /// Starts the runtime and the telemetry task. The tick schedule starts
    /// before this returns.
    fn start(
        opts: TelemetryOptions,
        recorder: Arc<Recorder>,
        rx: std::sync::mpsc::Receiver<crate::telemetry::Item>,
        runtime: RuntimeOptions,
    ) -> Result<Self, String> {
        #[cfg(feature = "test-hooks")]
        if opts.fail_http_client {
            return Err("No CA certificates were loaded from the system".into());
        }
        let http = crate::http::telemetry_client(opts.connect_timeout)?;
        let rt = SdkRuntime::start(runtime).map_err(|e| e.to_string())?;
        let (commands, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        #[cfg(feature = "test-hooks")]
        let diagnostics = crate::test_hooks::Diagnostics::new(&rt)
            .with_telemetry(commands.clone(), Arc::clone(&recorder));
        let worker = Worker::new(recorder, rx, opts, http);
        rt.handle().spawn(worker.run(cmd_rx, started_tx));
        started_rx
            .recv()
            .map_err(|_| "the telemetry task did not start".to_owned())?;
        Ok(Self {
            commands,
            #[cfg(feature = "test-hooks")]
            diagnostics,
            runtime: Mutex::new(Some(rt)),
            pending_close: Mutex::new(None),
        })
    }

    /// The final send, then the runtime stops (P8). Blocking unless called
    /// on an SDK thread, which only asks for the final send.
    fn close(&self) {
        let (tx, rx) = std::sync::mpsc::channel();
        let sent = self.commands.send(Command::Close(Reply::Sync(tx))).is_ok();
        if on_sdk_thread() {
            // The runtime stops at a later close() or when the last handle
            // drops; keep the answer for that close() to wait on.
            if sent {
                *lock(&self.pending_close) = Some(rx);
            }
            return;
        }
        if sent {
            let _ = rx.recv_timeout(TELEMETRY_REPLY_BOUND);
        }
        let rt = lock(&self.runtime).take();
        drop(rt); // joins the runtime thread
    }

    /// A close() from the application after an SDK thread asked for one:
    /// let that final send finish (bounded), then stop the runtime.
    fn finish_close(&self) {
        let pending = lock(&self.pending_close).take();
        if let Some(rx) = pending {
            let _ = rx.recv_timeout(TELEMETRY_REPLY_BOUND);
        }
        drop(lock(&self.runtime).take());
    }

    async fn close_async(&self) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        if self.commands.send(Command::Close(Reply::Async(tx))).is_ok() {
            let _ = rx.await;
        }
        if let Some(mut rt) = lock(&self.runtime).take() {
            rt.detach();
        }
    }

    fn flush(&self) {
        let (tx, rx) = std::sync::mpsc::channel();
        if self.commands.send(Command::Flush(Reply::Sync(tx))).is_ok() && !on_sdk_thread() {
            let _ = rx.recv_timeout(TELEMETRY_REPLY_BOUND);
        }
    }

    async fn flush_async(&self) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        if self.commands.send(Command::Flush(Reply::Async(tx))).is_ok() {
            let _ = rx.await;
        }
    }
}

impl Handle {
    /// Stops the client. Idempotent. Joins the callback thread after it
    /// has run every queued delivery, unless called from an SDK thread
    /// (from inside a callback), which only signals. A close() from the
    /// application still joins after a callback has already closed.
    fn close(&self) {
        let first = !self.closed.swap(true, Ordering::AcqRel);
        if first {
            if let Some(cb) = &self.shared.callbacks {
                cb.stop();
            }
        }
        if let Some(t) = &self.telemetry {
            if first {
                t.close();
            } else if !on_sdk_thread() {
                // An earlier close from a callback only asked; let its
                // final send finish, then stop the runtime.
                t.finish_close();
            }
        }
        if on_sdk_thread() {
            return;
        }
        // Take the handle before joining so the lock is not held across
        // the join; a concurrent close() then finds None and returns.
        let thread = lock(&self.callback_thread).take();
        if let Some(t) = thread {
            let _ = t.join();
        }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        // Signal only: the callback thread exits once its queue drains.
        if let Some(cb) = &self.shared.callbacks {
            cb.stop();
        }
        // Signal only: dropping the runtime cancels the telemetry task
        // without a final send (call close() for that).
        if let Some(t) = &self.telemetry {
            if let Some(mut rt) = lock(&t.runtime).take() {
                rt.detach();
            }
        }
    }
}

/// A Quonfig client. Cheap to clone; every clone shares one client, and
/// the client shuts down when the last clone is dropped.
///
/// Inside an [`on_config_update`](ClientBuilder::on_config_update) callback,
/// capture a [`WeakClient`] ([`Client::downgrade`]), not a `Client`: a
/// strong handle held by the client's own callback keeps it alive forever.
#[derive(Clone)]
pub struct Client {
    handle: Arc<Handle>,
}

impl fmt::Debug for Client {
    // Never print the snapshot: config values may be confidential.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = lock(&self.shared().install);
        f.debug_struct("Client")
            .field("config_install_count", &state.installs)
            .field("held_generation", &state.held_generation)
            .finish_non_exhaustive()
    }
}

/// A handle that does not keep the client alive. See [`Client::downgrade`].
#[derive(Clone, Debug, Default)]
pub struct WeakClient {
    handle: Weak<Handle>,
}

impl fmt::Debug for Handle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Handle").finish_non_exhaustive()
    }
}

impl WeakClient {
    /// The client, if it is still alive.
    pub fn upgrade(&self) -> Option<Client> {
        self.handle.upgrade().map(|handle| Client { handle })
    }
}

impl Client {
    /// Starts building a client.
    pub fn builder() -> ClientBuilder {
        ClientBuilder::default()
    }

    pub(crate) fn shared(&self) -> &Shared {
        &self.handle.shared
    }

    /// A handle that does not keep the client alive, for use inside its
    /// own `on_config_update` callback.
    pub fn downgrade(&self) -> WeakClient {
        WeakClient {
            handle: Arc::downgrade(&self.handle),
        }
    }

    /// Whether the client holds config. A datadir client is ready once
    /// `build()` returns.
    pub fn is_ready(&self) -> bool {
        self.shared().ready.load(Ordering::Acquire)
    }

    /// Shuts the client down: stops its background threads after any
    /// queued `on_config_update` delivery has run. Idempotent, and safe to
    /// call from inside `on_config_update`. Getters keep answering from the
    /// config the client holds.
    ///
    /// With telemetry on, `close()` first sends the current telemetry
    /// window in one POST bounded by 5 seconds; batches kept from earlier
    /// failed sends are abandoned.
    pub fn close(&self) {
        self.handle.close();
    }

    /// [`close`](Self::close) without blocking the caller's thread: the
    /// final telemetry send runs on the SDK thread, and the returned future
    /// completes when it has finished (at most 5 seconds). Works on any
    /// executor.
    pub async fn close_async(&self) {
        let h = &self.handle;
        let first = !h.closed.swap(true, Ordering::AcqRel);
        if first {
            if let Some(cb) = &h.shared.callbacks {
                cb.stop();
            }
            if let Some(t) = &h.telemetry {
                t.close_async().await;
            }
        }
    }

    /// Sends the telemetry collected so far now, instead of at the next
    /// sync interval, and blocks until that send has finished (bounded by
    /// 5 seconds). Never fails; a no-op when telemetry is off or the client
    /// is closed. On an SDK thread (inside `on_config_update`) it only asks
    /// for the send. The send follows the usual retry rules, so a failed
    /// batch is kept and sent again later.
    pub fn flush(&self) {
        if let Some(t) = &self.handle.telemetry {
            t.flush();
        }
    }

    /// [`flush`](Self::flush) without blocking the caller's thread. Works
    /// on any executor.
    pub async fn flush_async(&self) {
        if let Some(t) = &self.handle.telemetry {
            t.flush_async().await;
        }
    }

    /// Test-only view of the client's SDK runtime and telemetry, when
    /// telemetry is on.
    #[cfg(feature = "test-hooks")]
    #[doc(hidden)]
    pub fn diagnostics(&self) -> Option<crate::test_hooks::Diagnostics> {
        self.handle
            .telemetry
            .as_ref()
            .map(|t| t.diagnostics.clone())
    }

    /// How many times a config set has been installed over the client's
    /// life, on every install path (Go `ConfigInstallCount`). A datadir
    /// client installs once, in `build()`.
    pub fn config_install_count(&self) -> u64 {
        lock(&self.shared().install).installs
    }

    /// The generation of the config set the client holds: 0 before the
    /// first install, for a datadir client, or when the server predates the
    /// generation watermark. An unversioned install never lowers it, so it
    /// is the highest generation installed so far (Go `HeldGeneration`).
    pub fn held_generation(&self) -> i64 {
        lock(&self.shared().install).held_generation
    }

    /// The installed snapshot, if any.
    #[cfg(test)]
    pub(crate) fn snapshot(&self) -> Option<Arc<Snapshot>> {
        self.shared().snapshot.load_full()
    }

    /// The lookup for ENV_VAR-provided values.
    #[cfg(test)]
    pub(crate) fn env_lookup(&self) -> &EnvLookup {
        &self.shared().env_lookup
    }

    /// A client over `shared` with no threads, for tests that need a state
    /// `build()` cannot make (a client that is not ready yet).
    #[cfg(test)]
    pub(crate) fn from_shared(shared: Shared) -> Self {
        Self {
            handle: Arc::new(Handle {
                shared: Arc::new(shared),
                callback_thread: Mutex::new(None),
                closed: AtomicBool::new(false),
                telemetry: None,
            }),
        }
    }

    /// Installs `envelope` and delivers `on_config_update` the way a
    /// `refresh()` does: waits for the delivery unless on an SDK thread.
    /// The stand-in install path for tests until delivery mode lands.
    #[cfg(test)]
    pub(crate) fn install_and_deliver(&self, envelope: ConfigEnvelope) {
        self.shared().install(envelope);
        self.shared().deliver_config_updates(true);
    }
}

/// Builds a [`Client`]. See [`Client::builder`].
#[derive(Default)]
pub struct ClientBuilder {
    sdk_key: Option<String>,
    datadir: Option<PathBuf>,
    environment: Option<String>,
    env_lookup: Option<EnvLookup>,
    global_context: Option<Contexts>,
    quonfig_user_context: Option<bool>,
    logger_key: Option<String>,
    on_config_update: Option<ConfigUpdateFn>,
    bootstrap_env: BootstrapEnv,
    telemetry: TelemetrySettings,
}

/// The telemetry setters' values; `None` means the default.
#[derive(Default)]
struct TelemetrySettings {
    url: Option<String>,
    collect_evaluation_summaries: Option<bool>,
    context_mode: Option<ContextTelemetryMode>,
    sync_interval: Option<Duration>,
    all_disabled: bool,
    max_evaluation_summaries: Option<usize>,
    max_context_shape_fields: Option<usize>,
    max_example_contexts: Option<usize>,
    max_example_contexts_seen: Option<usize>,
    max_retained_batches: Option<usize>,
    max_retained_bytes: Option<usize>,
    max_retained_age: Option<Duration>,
    #[cfg(feature = "test-hooks")]
    hooks: TelemetryTestHooks,
}

/// Test seams for telemetry (plan section 5.1); not covered by semver.
#[cfg(feature = "test-hooks")]
#[derive(Default)]
pub(crate) struct TelemetryTestHooks {
    pub(crate) paused_clock: bool,
    pub(crate) timeout: Option<Duration>,
    pub(crate) log: Option<crate::telemetry::transport::LogSink>,
    pub(crate) disable_context_dedupe: bool,
    pub(crate) example_now: Option<crate::telemetry::aggregators::Now>,
    /// Fail building the telemetry HTTP client, as a host without CA
    /// roots does.
    pub(crate) fail_http_client: bool,
}

impl TelemetrySettings {
    /// Checks the values and fills in the defaults (Go `options.go`).
    fn resolve(
        self,
        sdk_key: &str,
        domain: Option<String>,
    ) -> Result<(TelemetryOptions, RuntimeOptions), BuildError> {
        if self.url.as_deref() == Some("") {
            return Err(BuildError::Config("telemetry URL must not be empty".into()));
        }
        if self.sync_interval.is_some_and(|d| d.is_zero()) {
            return Err(BuildError::Config(
                "telemetry sync interval must be greater than zero".into(),
            ));
        }
        let caps = [
            (
                "telemetry_max_evaluation_summaries",
                self.max_evaluation_summaries,
            ),
            (
                "telemetry_max_context_shape_fields",
                self.max_context_shape_fields,
            ),
            ("telemetry_max_example_contexts", self.max_example_contexts),
            (
                "telemetry_max_example_contexts_seen",
                self.max_example_contexts_seen,
            ),
            ("telemetry_max_retained_batches", self.max_retained_batches),
            ("telemetry_max_retained_bytes", self.max_retained_bytes),
        ];
        if let Some((name, _)) = caps.iter().find(|(_, v)| *v == Some(0)) {
            return Err(BuildError::Config(format!(
                "{name} must be greater than zero"
            )));
        }
        if self.max_retained_age.is_some_and(|d| d.is_zero()) {
            return Err(BuildError::Config(
                "telemetry_max_retained_age must be greater than zero".into(),
            ));
        }
        // Explicit URL, then QUONFIG_DOMAIN, then quonfig.com.
        let url = self.url.unwrap_or_else(|| {
            format!(
                "https://telemetry.{}",
                domain.as_deref().unwrap_or("quonfig.com")
            )
        });
        let mut o = TelemetryOptions::new(sdk_key.to_owned(), url);
        if let Some(v) = self.collect_evaluation_summaries {
            o.collect_evaluation_summaries = v;
        }
        if let Some(v) = self.context_mode {
            o.context_mode = v;
        }
        if self.all_disabled {
            o.collect_evaluation_summaries = false;
            o.context_mode = ContextTelemetryMode::None;
        }
        o.sync_interval = self.sync_interval.unwrap_or(o.sync_interval);
        o.max_evaluation_summaries = self
            .max_evaluation_summaries
            .unwrap_or(o.max_evaluation_summaries);
        o.max_context_shape_fields = self
            .max_context_shape_fields
            .unwrap_or(o.max_context_shape_fields);
        o.max_example_contexts = self.max_example_contexts.unwrap_or(o.max_example_contexts);
        o.max_example_contexts_seen = self
            .max_example_contexts_seen
            .unwrap_or(o.max_example_contexts_seen);
        o.max_retained_batches = self.max_retained_batches.unwrap_or(o.max_retained_batches);
        o.max_retained_bytes = self.max_retained_bytes.unwrap_or(o.max_retained_bytes);
        o.max_retained_age = self.max_retained_age.unwrap_or(o.max_retained_age);
        #[allow(unused_mut)]
        let mut rt = RuntimeOptions::default();
        #[cfg(feature = "test-hooks")]
        {
            let h = self.hooks;
            rt.paused_clock = h.paused_clock;
            if let Some(t) = h.timeout {
                o.timeout = t;
            }
            o.log.capture = h.log;
            o.dedupe = !h.disable_context_dedupe;
            if let Some(now) = h.example_now {
                o.example_now = now;
            }
            o.fail_http_client = h.fail_http_client;
        }
        Ok((o, rt))
    }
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
            .field("global_context", &self.global_context)
            .field("quonfig_user_context", &self.quonfig_user_context)
            .field("logger_key", &self.logger_key)
            .field(
                "on_config_update",
                &self.on_config_update.as_ref().map(|_| "<fn>"),
            )
            .field("bootstrap_env", &self.bootstrap_env)
            .field("telemetry_url", &self.telemetry.url)
            .finish_non_exhaustive()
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

    /// A context every evaluation sees, under any bound or per-call context
    /// (a newer tier replaces whole named contexts).
    pub fn global_context(mut self, ctx: Contexts) -> Self {
        self.global_context = Some(ctx);
        self
    }

    /// Whether to add `quonfig-user.email` from the `qfg login` tokens
    /// file (`~/.quonfig/tokens.json`) under the global context. On by
    /// default; when not set, `QUONFIG_DEV_CONTEXT=false` turns it off. A
    /// production server has no tokens file, so rules keyed on
    /// `quonfig-user` only fire on a developer's machine.
    pub fn quonfig_user_context(mut self, enabled: bool) -> Self {
        self.quonfig_user_context = Some(enabled);
        self
    }

    /// The log-level config key [`Client::should_log_path`] reads.
    pub fn logger_key(mut self, key: impl Into<String>) -> Self {
        self.logger_key = Some(key.into());
        self
    }

    /// Called after every config install, on any path, on the SDK's
    /// `quonfig-callbacks` thread. Deliveries run one at a time in install
    /// order, with no SDK lock held, so the callback may call getters or
    /// [`Client::close`]. A panic is caught and logged; later deliveries go
    /// on. With a datadir, `build()` returns after the first delivery has
    /// run.
    ///
    /// To use the client inside the callback, capture a [`WeakClient`]
    /// ([`Client::downgrade`]); a captured `Client` keeps the client alive
    /// forever.
    pub fn on_config_update(mut self, f: impl Fn() + Send + Sync + 'static) -> Self {
        self.on_config_update = Some(Arc::new(f));
        self
    }

    /// The telemetry service's base URL; POSTs go to
    /// `<url>/api/v1/telemetry/`. Defaults to `https://telemetry.<domain>`,
    /// with the domain from `QUONFIG_DOMAIN`, else `quonfig.com`. An empty
    /// URL is rejected by [`build`](Self::build).
    pub fn telemetry_url(mut self, url: impl Into<String>) -> Self {
        self.telemetry.url = Some(url.into());
        self
    }

    /// Whether to send evaluation summaries: per config, rule and value,
    /// how often it was served. On by default.
    pub fn collect_evaluation_summaries(mut self, enabled: bool) -> Self {
        self.telemetry.collect_evaluation_summaries = Some(enabled);
        self
    }

    /// What context data telemetry sends. Defaults to
    /// [`ContextTelemetryMode::PeriodicExample`].
    pub fn context_telemetry_mode(mut self, mode: ContextTelemetryMode) -> Self {
        self.telemetry.context_mode = Some(mode);
        self
    }

    /// How often telemetry is sent. Defaults to 60 seconds; zero is
    /// rejected by [`build`](Self::build).
    pub fn telemetry_sync_interval(mut self, interval: Duration) -> Self {
        self.telemetry.sync_interval = Some(interval);
        self
    }

    /// Turns off all telemetry: no evaluation summaries, no context data,
    /// no telemetry requests.
    pub fn all_telemetry_disabled(mut self) -> Self {
        self.telemetry.all_disabled = true;
        self
    }

    /// The most distinct evaluation summaries (config, rule, variant and
    /// value) kept per sync interval; new ones past it are dropped until
    /// the next send. Default 10,000.
    pub fn telemetry_max_evaluation_summaries(mut self, max: usize) -> Self {
        self.telemetry.max_evaluation_summaries = Some(max);
        self
    }

    /// The most distinct (context name, field) pairs kept per sync
    /// interval. Default 10,000.
    pub fn telemetry_max_context_shape_fields(mut self, max: usize) -> Self {
        self.telemetry.max_context_shape_fields = Some(max);
        self
    }

    /// The most example contexts kept per sync interval. Default 10,000.
    pub fn telemetry_max_example_contexts(mut self, max: usize) -> Self {
        self.telemetry.max_example_contexts = Some(max);
        self
    }

    /// The most distinct contexts remembered for the once-an-hour example
    /// limit. Default 100,000.
    pub fn telemetry_max_example_contexts_seen(mut self, max: usize) -> Self {
        self.telemetry.max_example_contexts_seen = Some(max);
        self
    }

    // Not in plan 5.1 / D17 yet (pending sign-off): a test seam, not
    // covered by semver, until it is approved as a public option.
    #[cfg(feature = "test-hooks")]
    #[doc(hidden)]
    /// The most failed telemetry batches kept for a later resend. Default 5.
    pub fn telemetry_max_retained_batches(mut self, max: usize) -> Self {
        self.telemetry.max_retained_batches = Some(max);
        self
    }

    // Not in plan 5.1 / D17 yet (pending sign-off): a test seam, not
    // covered by semver, until it is approved as a public option.
    #[cfg(feature = "test-hooks")]
    #[doc(hidden)]
    /// The most bytes of failed telemetry batches kept for a later resend.
    /// Default 2 MiB.
    pub fn telemetry_max_retained_bytes(mut self, max: usize) -> Self {
        self.telemetry.max_retained_bytes = Some(max);
        self
    }

    // Not in plan 5.1 / D17 yet (pending sign-off): a test seam, not
    // covered by semver, until it is approved as a public option.
    #[cfg(feature = "test-hooks")]
    #[doc(hidden)]
    /// How long a failed telemetry batch is kept for resend before it is
    /// dropped. Default 5 minutes.
    pub fn telemetry_max_retained_age(mut self, max: Duration) -> Self {
        self.telemetry.max_retained_age = Some(max);
        self
    }

    /// Telemetry test seams. Not covered by semver.
    #[cfg(feature = "test-hooks")]
    #[doc(hidden)]
    pub fn telemetry_test_hooks(mut self, hooks: crate::test_hooks::TelemetryHooks) -> Self {
        self.telemetry.hooks = hooks.0;
        self
    }

    #[cfg(all(test, feature = "test-hooks"))]
    pub(crate) fn with_telemetry_hooks(mut self, hooks: TelemetryTestHooks) -> Self {
        self.telemetry.hooks = hooks;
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
        if self.logger_key.as_deref() == Some("") {
            return Err(BuildError::Config("logger_key must not be empty".into()));
        }

        // Env overrides fill only what the caller did not set, and an empty
        // variable counts as unset (sdk-go quonfig.go:178-183).
        let env = &self.bootstrap_env;
        let from_env = |name: &str| env.get(name).filter(|v| !v.is_empty());
        let environment = self.environment.or_else(|| from_env("QUONFIG_ENVIRONMENT"));
        let sdk_key = self.sdk_key.or_else(|| from_env("QUONFIG_BACKEND_SDK_KEY"));

        // Both checks come before the dev-context read: no I/O for a
        // builder that fails (plan 5.1).
        if self.datadir.is_none() && sdk_key.is_none() {
            // D6 (c): a construction error, as Node, Ruby, Java and .NET do.
            return Err(BuildError::Config(
                "no SDK key and no datadir: set sdk_key(..) or QUONFIG_BACKEND_SDK_KEY to load \
                 from Quonfig, or datadir(..) to load a local workspace"
                    .into(),
            ));
        }
        let Some(datadir) = self.datadir else {
            // TODO(milestone 8): delivery mode (hedged fetch, init policy).
            return Err(BuildError::Config(
                "delivery mode (an SDK key without a datadir) is not implemented yet".into(),
            ));
        };

        let domain = from_env("QUONFIG_DOMAIN");
        let telemetry = match &sdk_key {
            Some(key) => {
                let (opts, rt) = self.telemetry.resolve(key, domain.clone())?;
                opts.collects().then_some((opts, rt))
            }
            None => {
                self.telemetry.resolve("", domain.clone())?;
                None
            }
        };

        let mut shared = Shared::new(self.env_lookup.unwrap_or_else(process_env_lookup));
        shared.logger_key = self.logger_key;
        // The oldest tiers: dev context, then the global context over it.
        let dev = if crate::dev_context::enabled(self.quonfig_user_context, env) {
            let domain = domain.unwrap_or_else(|| "quonfig.com".to_owned());
            crate::dev_context::load(&crate::dev_context::api_urls_for_domain(&domain), env)
        } else {
            None
        };
        shared.base_context = match (dev, self.global_context) {
            (Some(dev), Some(global)) => dev.merge(&global),
            (Some(c), None) | (None, Some(c)) => c,
            (None, None) => Contexts::new(),
        };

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

        let mut task = None;
        if let Some((opts, rt)) = telemetry {
            let (recorder, rx) = Recorder::new(&opts);
            let recorder = Arc::new(recorder);
            // Telemetry never fails the client (Go): a host without CA
            // roots, say, loses telemetry, not flag evaluation.
            match TelemetryTask::start(opts, Arc::clone(&recorder), rx, rt) {
                Ok(t) => {
                    shared.telemetry = Some(recorder);
                    task = Some(t);
                }
                Err(e) => log::warn!(
                    target: "quonfig",
                    "quonfig: telemetry disabled: could not start it ({e}). Flag evaluation is unaffected."
                ),
            }
        }
        let mut callback_thread = None;
        if let Some(f) = self.on_config_update {
            let (callbacks, thread) = Callbacks::start(f).map_err(|e| {
                BuildError::Config(format!("could not start the callback thread: {e}"))
            })?;
            shared.callbacks = Some(callbacks);
            callback_thread = Some(thread);
        }
        let client = Client {
            handle: Arc::new(Handle {
                shared: Arc::new(shared),
                callback_thread: Mutex::new(callback_thread),
                closed: AtomicBool::new(false),
                telemetry: task,
            }),
        };
        // Go: installEnvelope, then deliverConfigUpdates, then return.
        client.shared().install(load.envelope);
        client.shared().deliver_config_updates(true);
        Ok(client)
    }
}

#[cfg(test)]
mod lifecycle_tests;
#[cfg(test)]
mod tests;

//! The client and its builder (plan sections 5.1, 5.2, 5.6 and 5.7).
//!
//! Datadir mode: `build()` loads and installs the workspace. Delivery mode
//! (an SDK key without a datadir): `build()` runs the init policy, then the
//! background workers start: SSE and the supervised fallback poller.
//!
//! Ownership (plan section 5.7): a [`Client`] is a cheap handle onto an
//! `Arc<Handle>`; the handle owns the SDK threads and holds an
//! `Arc<Shared>` with everything evaluation and the install paths read.
//! Background work holds `Arc<Shared>` only, never the handle, so dropping
//! the last `Client` shuts the client down.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime};

use arc_swap::ArcSwapOption;

use crate::callbacks::{Callbacks, ConfigUpdateFn};
use crate::config::{ConfigEnvelope, effective_send_to_client_sdk};
use crate::context::Contexts;
use crate::delivery::Transport;
use crate::delivery::cycle::fetch_cycle;
use crate::delivery::poller::{FallbackPoller, PollerConfig};
use crate::delivery::sse::{SseConfig, SseHandle, SseMetrics};
use crate::delivery::supervisor::{Supervisor, SupervisorConfig, Worker as SupervisedWorker};
use crate::env::BootstrapEnv;
use crate::error::{BuildError, FetchError, WaitError};
use crate::eval::Compiled;
use crate::options::{ConnectionState, OnInitFailure, ResolvedFrom};
use crate::qf1::Reader;
use crate::ready::{ReadyLatch, Wake};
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

/// Install bookkeeping (Go `heldGeneration`, `configInstalls`,
/// `resolvedFromIndex`, `heldVersion` and `lastRefresh`). The generation
/// guard decides installs under this lock (Go `refreshMu`).
#[derive(Debug, Default)]
struct InstallState {
    held_generation: i64,
    installs: u64,
    /// The leg that produced the held config; `None` before the first HTTP
    /// install and for datadir installs.
    resolved_from: Option<usize>,
    held_version: String,
    last_refresh: Option<SystemTime>,
}

/// What the generation guard did with an incoming envelope.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InstallOutcome {
    Installed,
    /// Dropped. `strictly_older`: a positive generation below the held one,
    /// the only drop counted as `guardRejected` (qfg-rr5b).
    NotInstalled {
        strictly_older: bool,
    },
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
    /// The same readiness, for waiters, plus close and the init decision.
    pub(crate) ready_latch: ReadyLatch,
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
    /// [`ConnectionState`], as its `to_u8` code. The SSE worker's edges set
    /// it (Go: the supervisor's state).
    connection_state: AtomicU8,
    /// The stream connected to a leg other than the primary. SSE is pinned
    /// to the primary, so this stays false (Go `sseStreamIndex > 0`).
    sse_on_secondary: AtomicBool,
    /// The running SSE worker, once init started it.
    sse: Mutex<Option<SseHandle>>,
    /// Layer 1 counters; they outlive one worker.
    pub(crate) sse_metrics: Arc<SseMetrics>,
    /// The SSE worker's config, kept to start a fresh worker when the
    /// client leaves auth-failed. Its callbacks hold `Weak<Shared>`.
    sse_template: Mutex<Option<SseConfig>>,
    /// The Layer 2 fallback poller, once the background workers started.
    poller: Mutex<Option<Arc<FallbackPoller>>>,
    /// The supervisor of the Layer 2 workers, once started.
    supervisor: Mutex<Option<Supervisor>>,
}

/// What the background workers need (Go `startBackgroundWorkers`).
pub(crate) struct BackgroundConfig {
    pub(crate) transport: Arc<Transport>,
    /// The SSE worker's config; `None` with `sse(false)`.
    pub(crate) sse: Option<SseConfig>,
    /// The poller's interval and threshold; `None` when it is off.
    pub(crate) poll: Option<(Duration, Duration)>,
    pub(crate) log: crate::telemetry::transport::Logger,
    pub(crate) wait: crate::wait::WaitHook,
}

impl Shared {
    pub(crate) fn new(env_lookup: EnvLookup) -> Self {
        Self {
            snapshot: ArcSwapOption::empty(),
            install: Mutex::new(InstallState::default()),
            secrets: Reader::new(Arc::clone(&env_lookup)),
            env_lookup,
            ready: AtomicBool::new(false),
            ready_latch: ReadyLatch::default(),
            base_context: Contexts::new(),
            logger_key: None,
            read_failure_warned: Mutex::new(HashSet::new()),
            hash_property_warned: Mutex::new(HashSet::new()),
            callbacks: None,
            telemetry: None,
            connection_state: AtomicU8::new(ConnectionState::Initializing.to_u8()),
            sse_on_secondary: AtomicBool::new(false),
            sse: Mutex::new(None),
            sse_metrics: Arc::default(),
            sse_template: Mutex::new(None),
            poller: Mutex::new(None),
            supervisor: Mutex::new(None),
        }
    }

    /// The SSE install path (Go `handleSSEEnvelope`): through the guard,
    /// with no HTTP leg. A guard no-op still proves the stream live, so it
    /// stamps liveness; only a strictly older message counts as
    /// `guardRejected` (api-delivery resends the current envelope on every
    /// connect).
    pub(crate) fn install_sse(&self, envelope: ConfigEnvelope) {
        match self.install_guarded(envelope, None) {
            InstallOutcome::Installed => self.deliver_config_updates(false),
            InstallOutcome::NotInstalled { strictly_older } => {
                if strictly_older {
                    if let Some(t) = &self.telemetry {
                        t.failover.guard_rejected();
                    }
                }
                self.record_successful_refresh();
            }
        }
    }

    /// The SDK's own bookkeeping for an SSE edge, run inline on the worker
    /// (Go `internalStateChange` + `handleSSEStateChange`).
    pub(crate) fn sse_state_changed(&self, connected: bool) {
        let poller = lock(&self.poller).clone();
        if let Some(p) = &poller {
            p.set_sse_connected(connected);
        }
        if connected {
            self.set_state(ConnectionState::Connected);
            return;
        }
        // The poller's engage edge owns falling_back; no flicker to
        // disconnected while it is engaged.
        if poller.is_some_and(|p| p.active()) {
            return;
        }
        self.set_state(ConnectionState::Disconnected);
    }

    fn set_state(&self, state: ConnectionState) {
        self.connection_state
            .store(state.to_u8(), Ordering::Release);
    }

    /// Starts the fallback poller under its supervisor, then SSE (Go
    /// `startBackgroundWorkers`). Runs on the SDK runtime after the first
    /// install or the `Continue` decision. A closed client starts nothing.
    pub(crate) fn start_background(self: &Arc<Self>, bg: BackgroundConfig) {
        let no_stream = bg.sse.is_none();
        let mut workers = Vec::new();
        if let Some((interval, threshold)) = bg.poll {
            let mut pc = PollerConfig::new(interval, threshold);
            pc.no_stream = no_stream;
            pc.log = bg.log.clone();
            pc.wait = bg.wait.clone();
            // The callbacks hold Weak<Shared>: the poller lives in Shared.
            let (weak, transport) = (Arc::downgrade(self), Arc::clone(&bg.transport));
            pc.fetch = Some(Arc::new(move || {
                let (weak, transport) = (Weak::clone(&weak), Arc::clone(&transport));
                Box::pin(async move {
                    match weak.upgrade() {
                        Some(sh) => fetch_cycle(&sh, &transport, None).await.1,
                        None => Ok(()),
                    }
                })
            }));
            let (weak, log) = (Arc::downgrade(self), bg.log.clone());
            let threshold_used = if threshold.is_zero() {
                crate::delivery::poller::DEFAULT_THRESHOLD
            } else {
                threshold
            };
            pc.on_engage = Some(Arc::new(move || {
                if let Some(sh) = weak.upgrade() {
                    sh.set_state(ConnectionState::FallingBack);
                }
                let iv = crate::delivery::init::go_duration(interval);
                if no_stream {
                    log.log(
                        log::Level::Info,
                        format!(
                            "quonfig: Layer 2 fallback poller engaged (no SSE stream) interval={iv}"
                        ),
                    );
                } else {
                    log.log(log::Level::Warn, format!(
                        "quonfig: Layer 2 fallback poller engaged (SSE not connected past threshold) interval={iv} threshold={}",
                        crate::delivery::init::go_duration(threshold_used)
                    ));
                }
            }));
            let (weak, log) = (Arc::downgrade(self), bg.log.clone());
            pc.on_disengage = Some(Arc::new(move || {
                if let Some(sh) = weak.upgrade() {
                    sh.set_state(ConnectionState::Connected);
                }
                log.log(
                    log::Level::Info,
                    "quonfig: Layer 2 fallback poller disengaged (SSE recovered)".into(),
                );
            }));
            let weak = Arc::downgrade(self);
            pc.on_auth_failed = Some(Arc::new(move |entered| {
                if let Some(sh) = weak.upgrade() {
                    sh.auth_failed_changed(entered, no_stream);
                }
            }));
            let poller = Arc::new(FallbackPoller::new(pc));
            *lock(&self.poller) = Some(Arc::clone(&poller));
            workers.push(SupervisedWorker {
                layer: 2,
                run: Arc::new(move |stop| Box::pin(Arc::clone(&poller).run(stop))),
            });
        }
        let sup = Supervisor::new(
            SupervisorConfig {
                log: bg.log.clone(),
                wait: bg.wait.clone(),
                ..SupervisorConfig::default()
            },
            workers,
        );
        {
            // Checked under the slot's lock, which close takes after
            // marking the client closed, so a supervisor is never left
            // running.
            let mut slot = lock(&self.supervisor);
            if self.ready_latch.is_closed() {
                return;
            }
            sup.start(&tokio::runtime::Handle::current());
            *slot = Some(sup);
        }
        if let Some(sse) = bg.sse {
            *lock(&self.sse_template) = Some(sse.clone());
            self.start_sse(sse);
        }
    }

    /// The transport side of the auth-failure rule (Go
    /// `handleAuthFailed`, R3, R4, R6): on entry SSE stops and the state is
    /// disconnected, never falling_back; on exit SSE restarts as a new
    /// stream from its base backoff, or in polling mode the state goes back
    /// to falling_back.
    fn auth_failed_changed(&self, entered: bool, no_stream: bool) {
        if entered {
            self.stop_sse();
            self.set_state(ConnectionState::Disconnected);
            return;
        }
        if no_stream {
            self.set_state(ConnectionState::FallingBack);
            return;
        }
        self.set_state(ConnectionState::Disconnected);
        let template = lock(&self.sse_template).clone();
        if let Some(sse) = template {
            self.start_sse(sse);
        }
    }

    /// Signals the supervisor to stop its workers, if it runs.
    fn stop_supervisor(&self) {
        if let Some(s) = lock(&self.supervisor).take() {
            s.signal_stop();
        }
    }

    /// The close path's stop of the background workers (Go `Close`):
    /// takes the SSE worker and the supervisor out of their slots and
    /// returns a future, to run on the SDK runtime, that stops SSE (up to
    /// 5s) and then the supervisor (up to 5s). Waiting means an in-flight
    /// fetch cycle has finished its install before close returns.
    fn take_workers_for_close(&self) -> impl std::future::Future<Output = ()> + Send + 'static {
        let sse = lock(&self.sse).take();
        let sup = lock(&self.supervisor).take();
        // Signal both now, so they wind down together.
        if let Some(h) = &sse {
            h.stop();
        }
        if let Some(s) = &sup {
            s.signal_stop();
        }
        async move {
            if let Some(h) = sse {
                h.stop_and_wait().await;
            }
            if let Some(s) = sup {
                s.stop().await;
            }
        }
    }

    /// Installs `sup` as the client's supervisor (chaos probe tests).
    #[cfg(all(test, feature = "test-hooks"))]
    pub(crate) fn set_supervisor(&self, sup: Supervisor) {
        *lock(&self.supervisor) = Some(sup);
    }

    /// Runs `f` on the client's supervisor, if any (chaos probe tests).
    #[cfg(all(test, feature = "test-hooks"))]
    pub(crate) fn with_supervisor(&self, f: impl FnOnce(&Supervisor)) {
        if let Some(s) = lock(&self.supervisor).as_ref() {
            f(s);
        }
    }

    /// `worker_restart_total{layer}` of the supervisor (layer 2).
    #[cfg(any(test, feature = "test-hooks"))]
    pub(crate) fn supervisor_restarts(&self, layer: u8) -> u64 {
        lock(&self.supervisor)
            .as_ref()
            .map_or(0, |s| s.restart_total(layer))
    }

    /// Starts the SSE worker on the current runtime, unless the client is
    /// closed. Checked under the slot's lock, which close takes after
    /// marking the client closed, so a worker is never left running.
    pub(crate) fn start_sse(&self, cfg: crate::delivery::sse::SseConfig) {
        let mut slot = lock(&self.sse);
        if self.ready_latch.is_closed() {
            return;
        }
        *slot = Some(crate::delivery::sse::start(
            cfg,
            &tokio::runtime::Handle::current(),
        ));
    }

    /// Whether the fallback poller is engaged.
    pub(crate) fn fallback_poller_active(&self) -> bool {
        lock(&self.poller).as_ref().is_some_and(|p| p.active())
    }

    /// Stops the SSE worker, if one runs.
    fn stop_sse(&self) {
        if let Some(h) = lock(&self.sse).take() {
            h.stop();
        }
    }

    /// Go `installEnvelope` with no guard, for datadir installs (a local
    /// source of truth at generation 0). The snapshot is built before
    /// taking the lock. The caller delivers `on_config_update` afterwards,
    /// with no lock held ([`Self::deliver_config_updates`]).
    pub(crate) fn install(&self, envelope: ConfigEnvelope) {
        let snapshot = Arc::new(Snapshot::from_envelope(envelope));
        let mut state = lock(&self.install);
        self.install_locked(&mut state, snapshot, None);
    }

    /// The network install paths (Go `shouldInstall` + `installEnvelope`):
    /// the guard decision and the swap happen together under the install
    /// lock. `source` is the HTTP leg, `None` for SSE.
    pub(crate) fn install_guarded(
        &self,
        envelope: ConfigEnvelope,
        source: Option<usize>,
    ) -> InstallOutcome {
        let snapshot = Arc::new(Snapshot::from_envelope(envelope));
        let mut state = lock(&self.install);
        let incoming = snapshot.generation;
        let install = if state.installs == 0 {
            true
        } else if incoming <= 0 {
            // qfg-9dxb.9: an unversioned payload installs only while no
            // real generation is held.
            state.held_generation == 0
        } else {
            incoming > state.held_generation
        };
        if install {
            self.install_locked(&mut state, snapshot, source);
            InstallOutcome::Installed
        } else {
            InstallOutcome::NotInstalled {
                strictly_older: incoming > 0 && incoming < state.held_generation,
            }
        }
    }

    fn install_locked(
        &self,
        state: &mut InstallState,
        snapshot: Arc<Snapshot>,
        source: Option<usize>,
    ) {
        // An unversioned install (generation <= 0) carries no ordering
        // information, so it never lowers a held generation (qfg-9dxb.3).
        if snapshot.generation > 0 {
            state.held_generation = snapshot.generation;
        }
        state.installs += 1;
        if source.is_some() {
            state.resolved_from = source;
        }
        state.held_version = snapshot.version.to_string();
        state.last_refresh = Some(SystemTime::now());
        self.snapshot.store(Some(snapshot));
        self.ready.store(true, Ordering::Release);
        self.ready_latch.set_ready();
    }

    /// Stamps a successful fetch that installed nothing: a 304 or a 200 the
    /// guard dropped (Go `recordSuccessfulRefresh`).
    pub(crate) fn record_successful_refresh(&self) {
        lock(&self.install).last_refresh = Some(SystemTime::now());
    }

    /// The leg and version of the held config, for the init recovered line.
    pub(crate) fn resolved_and_version(&self) -> (Option<usize>, String) {
        let s = lock(&self.install);
        (s.resolved_from, s.held_version.clone())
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
    tasks: Option<Tasks>,
}

/// The SDK runtime and what runs on it: the telemetry task and, in
/// delivery mode, the transport.
pub(crate) struct Tasks {
    runtime: Mutex<Option<SdkRuntime>>,
    rt: tokio::runtime::Handle,
    telemetry: Option<tokio::sync::mpsc::UnboundedSender<Command>>,
    transport: Option<Arc<Transport>>,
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

/// How long a blocking `close()` waits, in real time, for the background
/// workers to stop. SSE and the supervisor each bound their own wait to 5s
/// on the SDK clock; this only guards against a stalled runtime.
const WORKER_STOP_BOUND: Duration = Duration::from_secs(15);

impl Tasks {
    /// Starts the SDK runtime.
    fn start(runtime: RuntimeOptions) -> Result<Self, String> {
        let rt = SdkRuntime::start(runtime).map_err(|e| e.to_string())?;
        Ok(Self {
            rt: rt.handle().clone(),
            #[cfg(feature = "test-hooks")]
            diagnostics: crate::test_hooks::Diagnostics::new(&rt),
            runtime: Mutex::new(Some(rt)),
            telemetry: None,
            transport: None,
            pending_close: Mutex::new(None),
        })
    }

    /// Starts the telemetry task. The tick schedule starts before this
    /// returns.
    fn start_telemetry(
        &mut self,
        opts: TelemetryOptions,
        recorder: Arc<Recorder>,
        rx: std::sync::mpsc::Receiver<crate::telemetry::Item>,
    ) -> Result<(), String> {
        #[cfg(feature = "test-hooks")]
        if opts.fail_http_client {
            return Err("No CA certificates were loaded from the system".into());
        }
        let http = crate::http::telemetry_client(opts.connect_timeout)?;
        let (commands, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        #[cfg(feature = "test-hooks")]
        {
            self.diagnostics = self
                .diagnostics
                .clone()
                .with_telemetry(commands.clone(), Arc::clone(&recorder));
        }
        let worker = Worker::new(recorder, rx, opts, http);
        self.rt.spawn(worker.run(cmd_rx, started_tx));
        started_rx
            .recv()
            .map_err(|_| "the telemetry task did not start".to_owned())?;
        self.telemetry = Some(commands);
        Ok(())
    }

    /// Runs the close path's worker stop on the SDK runtime and blocks
    /// until it has finished (bounded).
    fn stop_workers(&self, stop: impl std::future::Future<Output = ()> + Send + 'static) {
        let (tx, rx) = std::sync::mpsc::channel();
        self.rt.spawn(async move {
            stop.await;
            let _ = tx.send(());
        });
        let _ = rx.recv_timeout(WORKER_STOP_BOUND);
    }

    /// [`Self::stop_workers`] without blocking the caller's thread. The
    /// wait runs on the SDK runtime, so this works on any executor.
    async fn stop_workers_async(
        &self,
        stop: impl std::future::Future<Output = ()> + Send + 'static,
    ) {
        let _ = self.rt.spawn(stop).await;
    }

    /// The final telemetry send, then the runtime stops (P8). Blocking
    /// unless called on an SDK thread, which only asks for the final send.
    fn close(&self) {
        let reply = self.telemetry.as_ref().and_then(|c| {
            let (tx, rx) = std::sync::mpsc::channel();
            c.send(Command::Close(Reply::Sync(tx))).ok().map(|()| rx)
        });
        if on_sdk_thread() {
            // The runtime stops at a later close() or when the last handle
            // drops; keep the answer for that close() to wait on.
            if let Some(rx) = reply {
                *lock(&self.pending_close) = Some(rx);
            }
            return;
        }
        if let Some(rx) = reply {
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
        if let Some(c) = &self.telemetry {
            let (tx, rx) = tokio::sync::oneshot::channel();
            if c.send(Command::Close(Reply::Async(tx))).is_ok() {
                let _ = rx.await;
            }
        }
        self.detach();
    }

    /// Signals the runtime to stop without waiting for it.
    fn detach(&self) {
        if let Some(mut rt) = lock(&self.runtime).take() {
            rt.detach();
        }
    }

    fn flush(&self) {
        if let Some(c) = &self.telemetry {
            let (tx, rx) = std::sync::mpsc::channel();
            if c.send(Command::Flush(Reply::Sync(tx))).is_ok() && !on_sdk_thread() {
                let _ = rx.recv_timeout(TELEMETRY_REPLY_BOUND);
            }
        }
    }

    async fn flush_async(&self) {
        if let Some(c) = &self.telemetry {
            let (tx, rx) = tokio::sync::oneshot::channel();
            if c.send(Command::Flush(Reply::Async(tx))).is_ok() {
                let _ = rx.await;
            }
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
            self.shared.ready_latch.close();
            match &self.tasks {
                // Go `Close`: SSE and the supervisor are stopped and waited
                // for (bounded) before the final telemetry send.
                Some(t) if !on_sdk_thread() => {
                    t.stop_workers(self.shared.take_workers_for_close());
                }
                // On an SDK thread waiting could deadlock: signal only.
                _ => {
                    self.shared.stop_sse();
                    self.shared.stop_supervisor();
                }
            }
            if let Some(cb) = &self.shared.callbacks {
                cb.stop();
            }
        }
        if let Some(t) = &self.tasks {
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
        self.shared.ready_latch.close();
        self.shared.stop_sse();
        self.shared.stop_supervisor();
        // Signal only: the callback thread exits once its queue drains.
        if let Some(cb) = &self.shared.callbacks {
            cb.stop();
        }
        // Signal only: dropping the runtime cancels the telemetry task
        // (without a final send; call close() for that) and delivery.
        if let Some(t) = &self.tasks {
            t.detach();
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

    /// Whether the client holds config: true once any config has been
    /// installed. A datadir client is ready once `build()` returns; under
    /// [`OnInitFailure::Continue`](crate::OnInitFailure::Continue) it is
    /// false until the background retry heals. Wire readiness probes to it.
    pub fn is_ready(&self) -> bool {
        self.shared().ready.load(Ordering::Acquire)
    }

    /// Blocks until the client holds config (see [`is_ready`](Self::is_ready)),
    /// `timeout` runs out, or the client is closed. `None` waits without a
    /// bound. Inside `on_config_update` it never blocks: `Ok` when ready,
    /// else `Err(WaitError::Timeout)` at once.
    ///
    /// # Errors
    ///
    /// [`WaitError::Timeout`] when the timeout ran out first,
    /// [`WaitError::Closed`] when the client was closed without config.
    pub fn wait_for_ready(&self, timeout: Option<Duration>) -> Result<(), WaitError> {
        let latch = &self.shared().ready_latch;
        if latch.is_ready() {
            return Ok(());
        }
        if on_sdk_thread() {
            return Err(if latch.is_closed() {
                WaitError::Closed
            } else {
                WaitError::Timeout
            });
        }
        match latch.wait_ready(timeout) {
            Wake::Ready => Ok(()),
            Wake::TimedOut => Err(WaitError::Timeout),
            _ => Err(WaitError::Closed),
        }
    }

    /// [`wait_for_ready`](Self::wait_for_ready) without blocking the
    /// caller's thread. The timeout runs on the SDK thread, so this works
    /// on any executor.
    ///
    /// # Errors
    ///
    /// As [`wait_for_ready`](Self::wait_for_ready).
    pub async fn wait_for_ready_async(&self, timeout: Option<Duration>) -> Result<(), WaitError> {
        let latch = &self.shared().ready_latch;
        if latch.is_ready() {
            return Ok(());
        }
        let Some(t) = &self.handle.tasks else {
            return Err(WaitError::Closed);
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        let shared = Arc::clone(&self.handle.shared);
        t.rt.spawn(async move {
            let wait = shared.ready_latch.wait_ready_async();
            let w = match timeout {
                Some(d) => tokio::time::timeout(d, wait)
                    .await
                    .unwrap_or(Wake::TimedOut),
                None => wait.await,
            };
            let _ = tx.send(w);
        });
        match rx.await {
            Ok(Wake::Ready) => Ok(()),
            Ok(Wake::TimedOut) => Err(WaitError::Timeout),
            // The runtime stopped: the client was closed.
            _ => Err(WaitError::Closed),
        }
    }

    /// Fetches config now, from the primary and (when it is slow or fails)
    /// the secondary, and installs anything newer than what the client
    /// holds. Returns once the fetch and any `on_config_update` delivery it
    /// caused have finished (inside `on_config_update`, without waiting for
    /// the delivery). A no-op for a datadir client.
    ///
    /// # Errors
    ///
    /// [`FetchError`] when every delivery leg failed, or the client is
    /// closed.
    pub fn refresh(&self) -> Result<(), FetchError> {
        let Some((t, transport)) = self
            .handle
            .tasks
            .as_ref()
            .and_then(|t| t.transport.clone().map(|tr| (t, tr)))
        else {
            return Ok(());
        };
        let shared = Arc::clone(&self.handle.shared);
        let (tx, rx) = std::sync::mpsc::channel();
        t.rt.spawn(async move {
            let (out, res) = fetch_cycle(&shared, &transport, None).await;
            let _ = tx.send((out.installs, res));
        });
        // A stopped runtime drops the task, and with it the sender.
        let (installs, res) = rx.recv().map_err(|_| FetchError::closed())?;
        if installs > 0 {
            if let Some(cb) = &self.shared().callbacks {
                cb.barrier();
            }
        }
        res
    }

    /// When the client last confirmed its config source was reachable and
    /// its config current: any install, a 304, or a 200 the ordering guard
    /// dropped. Errors never advance it. `None` before the first one. Not a
    /// liveness probe of the client itself (Go `LastSuccessfulRefresh`).
    pub fn last_successful_refresh(&self) -> Option<SystemTime> {
        lock(&self.shared().install).last_refresh
    }

    /// The client's connection to the delivery service (Go
    /// `ConnectionState`): [`ConnectionState::Initializing`] until the
    /// config stream first connects, and for a client with no stream (a
    /// datadir client, or `sse(false)`); then
    /// [`ConnectionState::Connected`] while the stream is live and
    /// [`ConnectionState::Disconnected`] between reconnects. A stream
    /// counts as connected at its first valid event, not at its response
    /// headers.
    pub fn connection_state(&self) -> ConnectionState {
        ConnectionState::from_u8(self.shared().connection_state.load(Ordering::Acquire))
    }

    /// Whether the config stream ever connected to a leg other than the
    /// primary. Always false: the stream is pinned to the primary and
    /// failover is an HTTP-only property. It exists so monitoring and the
    /// chaos suite can assert that (Go `SSEFailedOverToSecondary`).
    pub fn sse_failed_over_to_secondary(&self) -> bool {
        self.shared().sse_on_secondary.load(Ordering::Acquire)
    }

    /// Which delivery leg served the config the client holds; `None`
    /// before the first HTTP install and for a datadir client (Go
    /// `ResolvedFrom`).
    pub fn resolved_from(&self) -> Option<ResolvedFrom> {
        lock(&self.shared().install)
            .resolved_from
            .map(ResolvedFrom::from_index)
    }

    /// Shuts the client down: stops its background threads after any
    /// queued `on_config_update` delivery has run. Idempotent, and safe to
    /// call from inside `on_config_update`. Getters keep answering from the
    /// config the client holds.
    ///
    /// It first stops the SSE stream and the fallback poller and waits for
    /// each to exit (at most 5 seconds each), so a config fetch in flight
    /// has finished before `close()` returns.
    ///
    /// With telemetry on, `close()` then sends the current telemetry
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
            h.shared.ready_latch.close();
            let stop = h.shared.take_workers_for_close();
            match &h.tasks {
                Some(t) => t.stop_workers_async(stop).await,
                None => drop(stop),
            }
            if let Some(cb) = &h.shared.callbacks {
                cb.stop();
            }
            if let Some(t) = &h.tasks {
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
        if let Some(t) = &self.handle.tasks {
            t.flush();
        }
    }

    /// [`flush`](Self::flush) without blocking the caller's thread. Works
    /// on any executor.
    pub async fn flush_async(&self) {
        if let Some(t) = &self.handle.tasks {
            t.flush_async().await;
        }
    }

    /// Test-only view of the client's SDK runtime and telemetry, when it
    /// has a runtime (delivery mode, or telemetry on).
    #[cfg(feature = "test-hooks")]
    #[doc(hidden)]
    pub fn diagnostics(&self) -> Option<crate::test_hooks::Diagnostics> {
        self.handle.tasks.as_ref().map(|t| t.diagnostics.clone())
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

    /// Whether the fallback poller is engaged: the stream has been down past
    /// the 120s window (or there is no stream) and the client polls instead.
    /// False when fallback polling is off or has not engaged (Go
    /// `FallbackPollerActive`).
    pub fn fallback_poller_active(&self) -> bool {
        self.shared().fallback_poller_active()
    }

    /// Whether the client's SDK threads are still running (the chaos
    /// `processStillAlive()` probe).
    #[cfg(all(test, feature = "test-hooks"))]
    pub(crate) fn sdk_threads_alive(&self) -> bool {
        let h = &self.handle;
        let runtime = h.tasks.as_ref().is_none_or(|t| {
            lock(&t.runtime)
                .as_ref()
                .is_some_and(crate::runtime::SdkRuntime::thread_alive)
        });
        let callbacks = lock(&h.callback_thread)
            .as_ref()
            .is_none_or(|t| !t.is_finished());
        runtime && callbacks && !h.closed.load(Ordering::Acquire)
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
                tasks: None,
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
    api_urls: Option<Vec<String>>,
    init_timeout: Option<Duration>,
    on_init_failure: OnInitFailure,
    hedge_delay: Option<Duration>,
    hedge_abort: Option<Duration>,
    sse: Option<bool>,
    /// `fallback_poll(enabled, interval)`; `None` means on at 60s.
    fallback_poll: Option<(bool, Duration)>,
    #[cfg(any(test, feature = "test-hooks"))]
    pub(crate) delivery_hooks: DeliveryTestHooks,
}

/// The default `init_timeout`.
const DEFAULT_INIT_TIMEOUT: Duration = Duration::from_secs(10);

/// Test seams for delivery (plan section 5.1); not covered by semver.
#[cfg(any(test, feature = "test-hooks"))]
#[derive(Default)]
pub(crate) struct DeliveryTestHooks {
    pub(crate) log: Option<crate::telemetry::transport::LogSink>,
    pub(crate) cadence: Option<crate::delivery::init::Cadence>,
    /// Used verbatim, plus the SSE path, instead of `stream.<host>` (Go
    /// `testStreamURLOverride`): a local server has no `stream.` name.
    pub(crate) stream_url: Option<String>,
    pub(crate) wait: crate::wait::WaitHook,
    pub(crate) sse_read_timeout: Option<Duration>,
    pub(crate) sse_observer: Option<crate::delivery::sse::StateSink>,
    /// Replaces the 120s SSE-down window before the fallback poller
    /// engages (Go `testFallbackPollThreshold`).
    pub(crate) fallback_threshold: Option<Duration>,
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

    /// The delivery service's base URLs, primary first then secondary.
    /// Defaults to `https://primary.<domain>` and
    /// `https://secondary.<domain>`, with the domain from `QUONFIG_DOMAIN`,
    /// else `quonfig.com`. Only the first two are used; one URL turns
    /// failover off (logged as a WARN). An empty list or URL is rejected by
    /// [`build`](Self::build).
    pub fn api_urls(mut self, urls: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.api_urls = Some(urls.into_iter().map(Into::into).collect());
        self
    }

    /// How long delivery-mode [`build`](Self::build) tries to fetch the
    /// first config before [`on_init_failure`](Self::on_init_failure)
    /// decides. Default 10 seconds. `Duration::ZERO` makes exactly one
    /// attempt and then decides.
    pub fn init_timeout(mut self, timeout: Duration) -> Self {
        self.init_timeout = Some(timeout);
        self
    }

    /// What delivery-mode [`build`](Self::build) does without a config at
    /// the init timeout. Default [`OnInitFailure::Fail`].
    pub fn on_init_failure(mut self, policy: OnInitFailure) -> Self {
        self.on_init_failure = policy;
        self
    }

    /// How long a config fetch waits for the primary before also asking
    /// the secondary (without cancelling the primary). Default 2 seconds;
    /// zero means the default.
    pub fn config_fetch_hedge_delay(mut self, delay: Duration) -> Self {
        self.hedge_delay = Some(delay);
        self
    }

    /// The hard deadline of each config-fetch leg. Default 6 seconds; zero
    /// means the default. Keep it below the init timeout, or a slow but
    /// newer primary cannot replace a stale secondary during init (logged
    /// as a WARN).
    pub fn config_fetch_hedge_abort(mut self, abort: Duration) -> Self {
        self.hedge_abort = Some(abort);
        self
    }

    /// Whether to keep a streaming (SSE) connection to the delivery service
    /// for live config updates. Default true. The stream starts once the
    /// first config is installed (or `OnInitFailure::Continue` returned an
    /// empty client), connects to `stream.` plus the primary API host, and
    /// reconnects with backoff (500ms doubling to 30s) whenever it drops.
    pub fn sse(mut self, enabled: bool) -> Self {
        self.sse = Some(enabled);
        self
    }

    /// The fallback poller (Layer 2). While the stream is connected it is
    /// idle; once the stream has been down for 120 seconds (or at once with
    /// [`sse(false)`](Self::sse)) it fetches config every `interval` until
    /// the stream recovers. Default: enabled, every 60 seconds. Pass
    /// `fallback_poll(false, Duration::ZERO)` to turn it off, at the cost of
    /// stale config during a stream outage.
    ///
    /// [`build`](Self::build) returns [`BuildError::Config`] for
    /// `enabled` with a zero `interval`.
    pub fn fallback_poll(mut self, enabled: bool, interval: Duration) -> Self {
        self.fallback_poll = Some((enabled, interval));
        self
    }

    /// Delivery test seams. Not covered by semver.
    #[cfg(feature = "test-hooks")]
    #[doc(hidden)]
    pub fn delivery_test_hooks(mut self, hooks: crate::test_hooks::DeliveryHooks) -> Self {
        self.delivery_hooks = hooks.0;
        self
    }

    /// Builds the client.
    ///
    /// With a datadir, loads and installs the workspace before returning.
    /// Otherwise fetches config from the delivery service, retrying until
    /// it has one or [`init_timeout`](Self::init_timeout) runs out, and
    /// returns as soon as the first config is installed (before that
    /// install's `on_config_update` runs).
    ///
    /// # Errors
    ///
    /// [`BuildError::Config`] for invalid settings, or for neither an SDK key
    /// nor a datadir; [`BuildError::Datadir`] when the workspace does not
    /// load; [`BuildError::Init`] when delivery init failed under
    /// [`OnInitFailure::Fail`].
    pub fn build(self) -> Result<Client, BuildError> {
        match self.start()? {
            Started::Ready(c) => Ok(c),
            Started::Init(p) => {
                let wake = p.client.shared().ready_latch.wait_build();
                p.finish(wake)
            }
        }
    }

    /// [`build`](Self::build) without blocking the caller's thread while
    /// delivery init runs: the wait runs on the SDK thread, so this works
    /// on any executor. Dropping the future before it completes shuts the
    /// half-built client down. A datadir load still runs inline.
    ///
    /// # Errors
    ///
    /// As [`build`](Self::build).
    pub async fn build_async(self) -> Result<Client, BuildError> {
        match self.start()? {
            Started::Ready(c) => Ok(c),
            Started::Init(p) => {
                let (tx, rx) = tokio::sync::oneshot::channel();
                let shared = Arc::clone(&p.client.handle.shared);
                if let Some(t) = &p.client.handle.tasks {
                    t.rt.spawn(async move {
                        let _ = tx.send(shared.ready_latch.wait_build_async().await);
                    });
                }
                let wake = rx.await.unwrap_or(Wake::Closed);
                p.finish_async(wake).await
            }
        }
    }

    /// Validates, then builds a datadir client or starts delivery init.
    /// The SDK threads exist before this returns, so a dropped
    /// `build_async` future shuts them down through the client's handle.
    fn start(self) -> Result<Started, BuildError> {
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
        if matches!(self.fallback_poll, Some((true, d)) if d.is_zero()) {
            return Err(BuildError::Config(
                "fallback poll interval must be positive when enabled".into(),
            ));
        }
        if let Some(urls) = &self.api_urls {
            if urls.is_empty() || urls.iter().any(String::is_empty) {
                return Err(BuildError::Config(
                    "api_urls must hold at least one URL and no empty ones".into(),
                ));
            }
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

        let domain = from_env("QUONFIG_DOMAIN");
        let explicit_urls = self.api_urls.is_some();
        let api_urls = self.api_urls.unwrap_or_else(|| {
            crate::dev_context::api_urls_for_domain(domain.as_deref().unwrap_or("quonfig.com"))
        });
        #[allow(unused_mut)]
        let mut delivery_log = crate::telemetry::transport::Logger::default();
        #[cfg(any(test, feature = "test-hooks"))]
        {
            delivery_log.capture.clone_from(&self.delivery_hooks.log);
        }
        if let Some(w) = self.on_init_failure.deprecation_warning() {
            delivery_log.log(log::Level::Warn, w);
        }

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
        let rt_opts = telemetry
            .as_ref()
            .map(|(_, rt)| rt.clone())
            .unwrap_or_default();

        let mut shared = Shared::new(self.env_lookup.unwrap_or_else(process_env_lookup));
        shared.logger_key = self.logger_key;
        // The oldest tiers: dev context, then the global context over it.
        let dev = if crate::dev_context::enabled(self.quonfig_user_context, env) {
            crate::dev_context::load(&api_urls, env)
        } else {
            None
        };
        shared.base_context = match (dev, self.global_context) {
            (Some(dev), Some(global)) => dev.merge(&global),
            (Some(c), None) | (None, Some(c)) => c,
            (None, None) => Contexts::new(),
        };

        let mut datadir_load = None;
        if let Some(datadir) = &self.datadir {
            let load = load_workspace_envelope(datadir, environment.as_deref())
                .map_err(|e| BuildError::Datadir(e.to_string()))?;
            if !load.skipped.is_empty() {
                log::warn!(
                    target: "quonfig",
                    "quonfig: datadir load skipped unreadable config files datadir={:?} err={:?}",
                    datadir.display().to_string(),
                    load.skipped.join("; ")
                );
            }
            datadir_load = Some(load.envelope);
        }
        let delivery = datadir_load.is_none();

        let mut tasks = None;
        if telemetry.is_some() || delivery {
            tasks = Some(Tasks::start(rt_opts).map_err(|e| {
                BuildError::Config(format!("could not start the SDK runtime: {e}"))
            })?);
        }
        if let (Some((opts, _)), Some(t)) = (telemetry, tasks.as_mut()) {
            let (recorder, rx) = Recorder::new(&opts);
            let recorder = Arc::new(recorder);
            // Telemetry never fails the client (Go): a host without CA
            // roots, say, loses telemetry, not flag evaluation.
            match t.start_telemetry(opts, Arc::clone(&recorder), rx) {
                Ok(()) => shared.telemetry = Some(recorder),
                Err(e) => {
                    log::warn!(
                        target: "quonfig",
                        "quonfig: telemetry disabled: could not start it ({e}). Flag evaluation is unaffected."
                    );
                    // A datadir client needs the runtime only for telemetry.
                    if !delivery {
                        tasks = None;
                    }
                }
            }
        }

        let mut init = None;
        let mut sse = None;
        let mut poll = None;
        if let (true, Some(t), Some(key)) = (delivery, tasks.as_mut(), sdk_key.as_deref()) {
            // In delivery mode the SDK key picks the environment.
            if let Some(e) = &environment {
                delivery_log.log(log::Level::Warn, format!(
                    "quonfig: environment {e:?} was set but the client is in delivery (SDK-key) mode; the active environment is determined by the SDK key, so this setting is ignored (it applies only when loading from a local data dir)"
                ));
            }
            if explicit_urls && api_urls.len() < 2 {
                delivery_log.log(log::Level::Warn,
                    "quonfig: explicit apiUrls disables automatic failover to the secondary; pass both primary and secondary URLs to keep it".into());
            }
            let delay = self
                .hedge_delay
                .filter(|d| !d.is_zero())
                .unwrap_or(crate::delivery::DEFAULT_HEDGE_DELAY);
            let abort = self
                .hedge_abort
                .filter(|d| !d.is_zero())
                .unwrap_or(crate::delivery::DEFAULT_HEDGE_ABORT);
            let timeout = self.init_timeout.unwrap_or(DEFAULT_INIT_TIMEOUT);
            if !timeout.is_zero() && timeout <= abort {
                delivery_log.log(log::Level::Warn, format!(
                    "quonfig: InitTimeout <= config-fetch hedge abort; init-path heal-forward may be clipped init_timeout={} hedge_abort={}",
                    crate::delivery::init::go_duration(timeout),
                    crate::delivery::init::go_duration(abort)
                ));
            }
            let http = crate::http::config_client()
                .map_err(|e| BuildError::Config(format!("could not build the HTTP client: {e}")))?;
            let transport = Arc::new(Transport::new(
                http,
                &api_urls,
                key,
                delay,
                abort,
                delivery_log.clone(),
            ));
            t.transport = Some(Arc::clone(&transport));
            #[allow(unused_mut)]
            let mut cadence = crate::delivery::init::Cadence::default();
            #[cfg(any(test, feature = "test-hooks"))]
            if let Some(c) = self.delivery_hooks.cadence {
                cadence = c;
            }
            init = Some((
                transport,
                crate::delivery::init::InitConfig {
                    mode: self.on_init_failure.mode(),
                    timeout,
                    cadence,
                    log: delivery_log.clone(),
                    background: crate::delivery::init::Background::default(),
                },
            ));
            let (poll_enabled, poll_interval) = self
                .fallback_poll
                .unwrap_or((true, crate::delivery::poller::DEFAULT_INTERVAL));
            let sse_enabled = self.sse.unwrap_or(true);
            delivery_log.log(
                log::Level::Info,
                polling_mode_line(sse_enabled, poll_enabled, poll_interval),
            );
            if poll_enabled && !poll_interval.is_zero() {
                #[allow(unused_mut)]
                let mut threshold = crate::delivery::poller::DEFAULT_THRESHOLD;
                #[cfg(any(test, feature = "test-hooks"))]
                if let Some(t) = self.delivery_hooks.fallback_threshold {
                    threshold = t;
                }
                poll = Some((poll_interval, threshold));
            }
            if sse_enabled {
                #[allow(unused_mut)]
                let mut url = crate::delivery::sse::stream_url_for(&api_urls[0]);
                #[cfg(any(test, feature = "test-hooks"))]
                if let Some(u) = &self.delivery_hooks.stream_url {
                    url = crate::delivery::sse::stream_url_override(u);
                }
                let http = crate::http::sse_client().map_err(|e| {
                    BuildError::Config(format!("could not build the SSE HTTP client: {e}"))
                })?;
                sse = Some((url, key.to_owned(), http, delivery_log.clone()));
            }
        }

        let mut callback_thread = None;
        if let Some(f) = self.on_config_update {
            let (callbacks, thread) = Callbacks::start(f, delivery_log.clone()).map_err(|e| {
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
                tasks,
            }),
        };
        if let Some(envelope) = datadir_load {
            // Go: installEnvelope, then deliverConfigUpdates, then return.
            client.shared().install(envelope);
            client.shared().deliver_config_updates(true);
            return Ok(Started::Ready(client));
        }
        let (transport, mut cfg) = init.expect("delivery mode has a transport");
        let shared = Arc::clone(&client.handle.shared);
        let sse = sse.map(|(url, key, http, log)| {
            // Weak: the config is kept in Shared to restart SSE after
            // auth-failed.
            let (w1, w2) = (Arc::downgrade(&shared), Arc::downgrade(&shared));
            let mut sc = SseConfig::new(
                url,
                key,
                http,
                Arc::new(move |env| {
                    if let Some(sh) = w1.upgrade() {
                        sh.install_sse(env);
                    }
                }),
            );
            sc.on_state = Some(Arc::new(move |v| {
                if let Some(sh) = w2.upgrade() {
                    sh.sse_state_changed(v);
                }
            }));
            sc.log = log;
            sc.metrics = Arc::clone(&shared.sse_metrics);
            #[cfg(any(test, feature = "test-hooks"))]
            {
                let h = &self.delivery_hooks;
                sc.wait = h.wait.clone();
                if let Some(d) = h.sse_read_timeout {
                    sc.read_timeout = d;
                }
                sc.observer.clone_from(&h.sse_observer);
            }
            sc
        });
        #[cfg(any(test, feature = "test-hooks"))]
        let wait = self.delivery_hooks.wait.clone();
        #[cfg(not(any(test, feature = "test-hooks")))]
        let wait = crate::wait::WaitHook::default();
        let bg = BackgroundConfig {
            transport: Arc::clone(&transport),
            sse,
            poll,
            log: cfg.log.clone(),
            wait,
        };
        let sh = Arc::clone(&shared);
        cfg.background = crate::delivery::init::Background::new(move || sh.start_background(bg));
        if let Some(t) = &client.handle.tasks {
            t.rt.spawn(crate::delivery::init::run(shared, transport, cfg));
        }
        Ok(Started::Init(PendingInit { client }))
    }
}

/// The startup line naming the background refresh mode (Go
/// `logPollingMode`). The threshold is the default even under the test
/// seam, as in Go.
fn polling_mode_line(sse: bool, poll: bool, interval: Duration) -> String {
    let mode = match (sse, poll) {
        (true, true) => "sse-with-fallback-poll",
        (true, false) => "sse-only",
        (false, true) => "fallback-poll-only",
        (false, false) => "no-background-refresh",
    };
    let mut line = format!(
        "quonfig: polling configuration mode={mode} sse_enabled={sse} fallback_poll_enabled={poll}"
    );
    if poll {
        line.push_str(&format!(
            " fallback_poll_interval={} fallback_poll_threshold={}",
            crate::delivery::init::go_duration(interval),
            crate::delivery::init::go_duration(crate::delivery::poller::DEFAULT_THRESHOLD)
        ));
    }
    line
}

/// What [`ClientBuilder::start`] produced.
enum Started {
    Ready(Client),
    Init(PendingInit),
}

/// A delivery client whose init is running. Dropping it (a dropped
/// `build_async` future) drops the only handle, which stops the SDK
/// threads.
struct PendingInit {
    client: Client,
}

impl PendingInit {
    /// The client, or the error plus the half-built client to close.
    fn decide(self, wake: Wake) -> Result<Client, (Client, BuildError)> {
        match wake {
            Wake::Ready | Wake::Decided(Ok(())) => Ok(self.client),
            Wake::Decided(Err(e)) => Err((self.client, BuildError::Init(e))),
            Wake::Closed | Wake::TimedOut => Err((
                self.client,
                BuildError::Config("the SDK runtime stopped during init".into()),
            )),
        }
    }

    /// `build()`: a failed init closes the client on the caller's thread.
    fn finish(self, wake: Wake) -> Result<Client, BuildError> {
        self.decide(wake).map_err(|(client, e)| {
            client.close();
            e
        })
    }

    /// `build_async()`: the close's final telemetry send runs on the SDK
    /// thread, so the caller's executor is never parked (plan section 2).
    async fn finish_async(self, wake: Wake) -> Result<Client, BuildError> {
        match self.decide(wake) {
            Ok(c) => Ok(c),
            Err((client, e)) => {
                client.close_async().await;
                Err(e)
            }
        }
    }
}

#[cfg(test)]
mod lifecycle_tests;
#[cfg(test)]
mod tests;

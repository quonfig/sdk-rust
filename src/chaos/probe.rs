//! The chaos probe: the test-time observation surface the scenarios name
//! (ITD chaos/README.md), ported from sdk-go `chaosProbe`.
//!
//! The probe is a thin reader over the SDK: every state and metric it
//! reports comes from the client's public accessors or its internal
//! counters (the SSE worker's counters, the supervisor's restart counter,
//! the callback thread's error counter), never from the probe's own
//! bookkeeping (qfg-6vno.1). What it records itself is what the runner did
//! (the init call's state, `on_config_update` events after init returned)
//! and the SDK's own log lines, for `sdkLog`.

use std::sync::{Arc, Mutex, Weak};

use regex::Regex;

use crate::Client;
use crate::client::DeliveryTestHooks;
use crate::sync::lock;
use crate::telemetry::transport::LogSink;

/// The leaf failure for a `client.<getter>` evaluated while the runner
/// holds no client object (Timeline rule 5). No probe answers with a
/// default when there is no client to ask.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct NoClient;

impl std::fmt::Display for NoClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("no client object yet (init call has not returned)")
    }
}

/// The runner's state at one tick: whether it holds a client object, and
/// its own record of the init call (`client.initState()`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct RunnerState {
    pub(crate) has_client: bool,
    pub(crate) init_state: String,
}

#[derive(Debug, Default)]
struct State {
    client: Option<Client>,
    /// Backs `client.initState()`: `pending` while the init call has not
    /// returned, then `returned` or `raised`. It records what the init
    /// call did; it is not an SDK metric.
    init_status: String,
    /// Gates `ready_events`: `readyEventCount()` counts the SDK's
    /// `on_config_update` deliveries after the init call returned.
    init_returned: bool,
    ready_events: u64,
}

/// The probe. Share it as `Arc<Probe>` between the runner, the tick loop
/// and the `on_config_update` hook.
#[derive(Debug, Default)]
pub(crate) struct Probe {
    state: Mutex<State>,
    logs: LogSink,
}

impl Probe {
    pub(crate) fn new() -> Arc<Self> {
        Arc::default()
    }

    /// The delivery test hooks every chaos rig passes so the probe sees the
    /// SDK's log lines: init, delivery, SSE, fallback poller, supervisor and
    /// `on_config_update` lines all go through the client's delivery logger
    /// (Go passes `WithLogger`). Lines logged straight to the `log` facade
    /// (a getter's once-per-key read WARN, build-time WARNs) are not seen;
    /// no scenario asserts on them.
    pub(crate) fn delivery_hooks(&self) -> DeliveryTestHooks {
        DeliveryTestHooks {
            log: Some(Arc::clone(&self.logs)),
            ..DeliveryTestHooks::default()
        }
    }

    /// The `on_config_update` callback the runner installs: one SDK-fired
    /// update event, counted only once the init call has returned.
    ///
    /// It holds the probe weakly: the probe holds the client, so a strong
    /// probe inside the client's own callback would be a cycle that keeps
    /// the client and its threads alive after a scenario drops its handles
    /// (for example when it panics before `close()`).
    pub(crate) fn config_update_hook(self: &Arc<Self>) -> impl Fn() + Send + Sync + 'static {
        let p: Weak<Self> = Arc::downgrade(self);
        move || {
            if let Some(p) = p.upgrade() {
                p.record_ready_event();
            }
        }
    }

    pub(crate) fn set_init_state(&self, s: &str) {
        let mut st = lock(&self.state);
        s.clone_into(&mut st.init_status);
        if s == "returned" || s == "raised" {
            st.init_returned = true;
        }
    }

    pub(crate) fn init_state(&self) -> String {
        lock(&self.state).init_status.clone()
    }

    pub(crate) fn record_ready_event(&self) {
        let mut st = lock(&self.state);
        if st.init_returned {
            st.ready_events += 1;
        }
    }

    pub(crate) fn ready_event_count(&self) -> u64 {
        lock(&self.state).ready_events
    }

    pub(crate) fn set_client(&self, c: Option<Client>) {
        lock(&self.state).client = c;
    }

    /// Records a returned init call: binds the client and sets initState
    /// to `returned` under one lock, so [`Self::runner_state`] never sees a
    /// client object while init is still `pending` (a tick between two
    /// separate steps would make case 7 of 00-boot-both-down-then-restore
    /// applicable and fail it).
    pub(crate) fn bind_returned_client(&self, c: Client) {
        let mut st = lock(&self.state);
        st.client = Some(c);
        "returned".clone_into(&mut st.init_status);
        st.init_returned = true;
    }

    /// Whether the runner holds a client object, and its record of the
    /// init call, read under one lock.
    pub(crate) fn runner_state(&self) -> RunnerState {
        let st = lock(&self.state);
        RunnerState {
            has_client: st.client.is_some(),
            init_state: st.init_status.clone(),
        }
    }

    /// The client object the runner holds.
    pub(crate) fn client(&self) -> Result<Client, NoClient> {
        lock(&self.state).client.clone().ok_or(NoClient)
    }

    /// The SDK's public string getter with a caller default: the live
    /// value, or `default` when the SDK has no value for the key.
    pub(crate) fn get_string(&self, key: &str, default: &str) -> Result<String, NoClient> {
        Ok(self.client()?.get_string_or(key, None, default))
    }

    /// `connectionState()`, in the supervisor contract's vocabulary
    /// (`ConnectionState::as_str` is exactly its four values).
    pub(crate) fn connection_state(&self) -> Result<&'static str, NoClient> {
        Ok(self.client()?.connection_state().as_str())
    }

    /// The probe's value for an SDK-side metric; `Ok(None)` for a metric
    /// (or label) the probe does not implement, so the evaluator fails the
    /// expectation loudly instead of comparing against a silent 0. `label`
    /// is `layer`, `callback` or empty.
    ///
    /// Sources: Layer 1 restarts are the SSE worker's reconnects after an
    /// abnormal end plus any supervisor restart of layer 1; connect
    /// attempts are the SSE worker's; Layer 2 restarts are the supervisor's
    /// restarts of the fallback poller; callback errors are the callback
    /// thread's caught `on_config_update` panics (sdk-rust has no other
    /// user callback, so any other callback name counts 0).
    pub(crate) fn sdk_metric(
        &self,
        name: &str,
        label: &str,
        value: &str,
    ) -> Result<Option<f64>, NoClient> {
        let c = self.client()?;
        let layer1 =
            || crate::test_hooks::worker_restart_total(&c, 1) + c.shared().supervisor_restarts(1);
        let layer2 = || crate::test_hooks::worker_restart_total(&c, 2);
        let n = match (name, label) {
            ("quonfig_sdk_worker_restart_total", "layer") => match value {
                "1" => layer1(),
                "2" => layer2(),
                _ => return Ok(None),
            },
            ("quonfig_sdk_worker_restart_total", "") => layer1() + layer2(),
            ("quonfig_sse_connect_attempts_total", "") => {
                crate::test_hooks::sse_counts(&c).connect_attempts
            }
            ("quonfig_sdk_callback_errors_total", "callback" | "") => {
                if label.is_empty() || value == "on_config_update" {
                    crate::test_hooks::config_update_counts(&c).1
                } else {
                    0
                }
            }
            _ => return Ok(None),
        };
        #[allow(clippy::cast_precision_loss)]
        Ok(Some(n as f64))
    }

    pub(crate) fn fallback_poller_active(&self) -> Result<bool, NoClient> {
        Ok(self.client()?.fallback_poller_active())
    }

    /// `lastSuccessfulRefresh()` in Unix ms; 0 before the first one.
    pub(crate) fn last_successful_refresh_ms(&self) -> Result<i64, NoClient> {
        Ok(self
            .client()?
            .last_successful_refresh()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX)))
    }

    /// `processStillAlive()`: the client's SDK threads (the runtime thread
    /// and the callback thread) are still running. Go answers true by
    /// construction because an unrecovered goroutine panic aborts the
    /// whole test binary; in Rust a panic ends only the thread it hit, and
    /// the process lives on, so the probe asks the threads themselves.
    ///
    /// Unlike every other `client.<getter>`, it does not fail with no
    /// client object: Go's takes no client and is always true, and with no
    /// client there are no SDK threads, so none has died.
    pub(crate) fn process_still_alive(&self) -> bool {
        self.client().map_or(true, |c| c.sdk_threads_alive())
    }

    pub(crate) fn ready(&self) -> Result<bool, NoClient> {
        Ok(self.client()?.is_ready())
    }

    /// `primary`, `secondary`, or empty before the first HTTP install.
    pub(crate) fn resolved_from(&self) -> Result<&'static str, NoClient> {
        Ok(self
            .client()?
            .resolved_from()
            .map_or("", crate::ResolvedFrom::as_str))
    }

    pub(crate) fn held_generation(&self) -> Result<i64, NoClient> {
        Ok(self.client()?.held_generation())
    }

    pub(crate) fn config_install_count(&self) -> Result<i64, NoClient> {
        Ok(i64::try_from(self.client()?.config_install_count()).unwrap_or(i64::MAX))
    }

    pub(crate) fn sse_failed_over_to_secondary(&self) -> Result<bool, NoClient> {
        Ok(self.client()?.sse_failed_over_to_secondary())
    }

    /// How many captured SDK log lines at exactly `level` match `re`.
    pub(crate) fn sdk_log_matches(&self, level: log::Level, re: &Regex) -> usize {
        lock(&self.logs)
            .iter()
            .filter(|(l, msg)| *l == level && re.is_match(msg))
            .count()
    }

    /// Every captured SDK log line, for a failing scenario's report.
    pub(crate) fn log_lines(&self) -> Vec<(log::Level, String)> {
        lock(&self.logs).clone()
    }

    /// The end-of-scenario state line. Log output only, never an
    /// expectation result; says so when there is no client object.
    pub(crate) fn summary(&self) -> String {
        let c = match self.client() {
            Ok(c) => c,
            Err(e) => return format!("client=none ({e})"),
        };
        let layer1 = self
            .sdk_metric("quonfig_sdk_worker_restart_total", "layer", "1")
            .ok()
            .flatten()
            .unwrap_or_default();
        format!(
            "state={} ready={} resolvedFrom={:?} heldGeneration={} installs={} sseFailedOverToSecondary={} sdkMetric.layer1={layer1} fallback={} lastRefreshMs={}",
            c.connection_state(),
            c.is_ready(),
            self.resolved_from().unwrap_or_default(),
            c.held_generation(),
            c.config_install_count(),
            c.sse_failed_over_to_secondary(),
            c.fallback_poller_active(),
            self.last_successful_refresh_ms().unwrap_or_default()
        )
    }
}

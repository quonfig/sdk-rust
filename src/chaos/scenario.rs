//! Chaos scenario YAML (ITD `chaos/schema/scenario.schema.json`), ported
//! from sdk-go `chaos_helpers_test.go`.
//!
//! Every object rejects keys it does not know, naming them, as the schema's
//! `additionalProperties: false` does. Go enforces that only on expectations
//! and `not_applicable` (ITD chaos/README.md, Timeline rule 4); doing it at
//! every level means a harness pinned to an older ITD than the scenarios
//! fails loudly wherever a new field appears.

use std::collections::BTreeMap;

use serde::Deserialize;

/// One scenario file.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Scenario {
    pub(crate) function: String,
    pub(crate) tests: Vec<ScenarioRun>,
}

/// One test in a scenario file.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ScenarioRun {
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) description: String,
    #[serde(default)]
    pub(crate) setup: Setup,
    #[serde(default)]
    pub(crate) chaos: Vec<Event>,
    pub(crate) expectations: Vec<Expectation>,
}

/// A test's `setup` block.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Setup {
    #[serde(default)]
    pub(crate) sdk: String,
    #[serde(default)]
    pub(crate) topology: String,
    #[serde(default)]
    pub(crate) upstreams: Vec<Upstream>,
    #[serde(default)]
    pub(crate) sse_endpoint: String,
    #[serde(default)]
    pub(crate) http_endpoint: String,
    pub(crate) wall_clock_seconds: Option<u64>,
    #[serde(default)]
    pub(crate) user_callback: String,
    #[serde(default)]
    pub(crate) expected_state_on_start: String,
    /// `fail`, `wait` or `continue` (00-boot-both-down-then-restore).
    #[serde(default)]
    pub(crate) on_init_failure: String,
    pub(crate) init_timeout_ms: Option<u64>,
    #[serde(default)]
    pub(crate) catch_init_failure: bool,
}

/// One leg of the ordering rig, pinned to a generation.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Upstream {
    pub(crate) role: String,
    pub(crate) generation: i64,
}

/// One `chaos` step: exactly one of `inject`, `clear` or `process`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Event {
    #[serde(default)]
    pub(crate) at_ms: u64,
    pub(crate) inject: Option<Inject>,
    pub(crate) clear: Option<String>,
    pub(crate) process: Option<Process>,
}

/// An `inject` block: one convenience alias, or a low-level toxic.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Inject {
    #[serde(default)]
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) proxy: String,
    pub(crate) toxic: Option<Toxic>,

    pub(crate) sse_silent_stall_after_ms: Option<u64>,
    pub(crate) sse_latency_ms: Option<u64>,
    pub(crate) sse_bandwidth_kbps: Option<u64>,
    pub(crate) sse_down_ms: Option<u64>,
    pub(crate) http_down_ms: Option<u64>,
    pub(crate) both_down_ms: Option<u64>,
    pub(crate) sse_half_open_after_bytes: Option<u64>,
    pub(crate) sse_http_status: Option<u16>,
    pub(crate) http_status: Option<u16>,

    // Failover-rig aliases: fault the primary HTTP leg for N ms, then
    // restore it.
    pub(crate) primary_refused_ms: Option<u64>,
    pub(crate) primary_hang_ms: Option<u64>,
    pub(crate) primary_latency_ms: Option<u64>,
}

/// A low-level toxiproxy toxic.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Toxic {
    #[serde(rename = "type")]
    pub(crate) kind: String,
    #[serde(default)]
    pub(crate) stream: String,
    pub(crate) toxicity: Option<f64>,
    #[serde(default)]
    pub(crate) attributes: BTreeMap<String, serde_json::Value>,
}

/// An out-of-band `process` action.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Process {
    pub(crate) action: String,
    pub(crate) count: Option<u32>,
    pub(crate) interval_ms: Option<u64>,
}

/// One time-bounded assertion.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Expectation {
    pub(crate) within_ms: u64,
    #[serde(default)]
    pub(crate) must_hold_for_ms: u64,
    #[serde(default)]
    pub(crate) after_ms: u64,
    pub(crate) assert: String,
    /// A runner state in which the expectation cannot be evaluated
    /// (Timeline rule 5); `None` when absent.
    pub(crate) not_applicable: Option<NotApplicable>,
}

/// The only `not_applicable.when` value today: the runner holds no client
/// object while `initState()` is `'pending'`.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum NaWhen {
    NoClientObjectWhileInitPending,
}

impl NaWhen {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::NoClientObjectWhileInitPending => "no_client_object_while_init_pending",
        }
    }
}

/// An expectation's `not_applicable` object: both keys required, nothing
/// else allowed, `reason` not blank.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields, try_from = "RawNotApplicable")]
pub(crate) struct NotApplicable {
    pub(crate) when: NaWhen,
    pub(crate) reason: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawNotApplicable {
    when: NaWhen,
    reason: String,
}

impl TryFrom<RawNotApplicable> for NotApplicable {
    type Error = String;

    fn try_from(raw: RawNotApplicable) -> Result<Self, String> {
        if raw.reason.trim().is_empty() {
            return Err("not_applicable needs a non-empty reason".to_owned());
        }
        Ok(Self {
            when: raw.when,
            reason: raw.reason,
        })
    }
}

/// Parses one scenario file.
pub(crate) fn parse_scenario(yaml: &str) -> Result<Scenario, String> {
    serde_norway::from_str(yaml).map_err(|e| e.to_string())
}

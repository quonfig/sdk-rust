//! Checks, before a scenario starts, that the rig can perform every chaos
//! event in it (sdk-go `validateChaosEvents`,
//! `validateFailoverChaosEvents`).
//!
//! An event the rig cannot perform must never turn into a silent no-op:
//! the expectations would then run against an undisturbed client and pass.

use std::collections::HashSet;

use super::scenario::{Event, Inject};

/// Why a scenario carrying an HTTP-status inject is SKIPPED: toxiproxy is
/// TCP-only and cannot answer with an HTTP status.
pub(crate) const HTTP_STATUS_SKIP_REASON: &str = "sse_http_status/http_status need the HTTP-aware fault proxy (scenarios-http-proxy/); toxiproxy is TCP-only";

/// The process actions the single-upstream rig performs.
const PROCESS_ACTIONS: &[&str] = &["kill_sse_proxy"];

/// Validates the single-upstream rig's events. `Err` for an event shape
/// the rig does not know (the scenario fails), including an inject with
/// more than one fault key; `Ok(Some(reason))` for a known shape this
/// TCP-only rig deliberately cannot apply (an inject whose only fault key
/// is `sse_http_status` or `http_status`: the scenario is SKIPPED, never
/// PASS); `Ok(None)` when every event can run.
pub(crate) fn validate_events(events: &[Event]) -> Result<Option<String>, String> {
    let mut skip = None;
    let mut injected = HashSet::new();
    for (i, ev) in events.iter().enumerate() {
        match (&ev.inject, &ev.clear, &ev.process) {
            (Some(inj), None, None) => {
                let keys = fault_keys(inj);
                if matches!(keys.as_slice(), ["sse_http_status"] | ["http_status"]) {
                    skip.get_or_insert_with(|| HTTP_STATUS_SKIP_REASON.to_owned());
                } else if !single_rig_alias(inj) {
                    return Err(format!(
                        "chaos[{i}]: inject shape {inj:?} is not supported by this rig"
                    ));
                }
                if !inj.name.is_empty() {
                    injected.insert(inj.name.clone());
                }
            }
            (None, Some(name), None) => {
                if !injected.contains(name) {
                    return Err(format!(
                        "chaos[{i}]: clear {name:?} names no earlier inject"
                    ));
                }
            }
            (None, None, Some(p)) => {
                if !PROCESS_ACTIONS.contains(&p.action.as_str()) {
                    return Err(format!(
                        "chaos[{i}]: process action {:?} is not supported by this rig",
                        p.action
                    ));
                }
            }
            (None, None, None) => {
                return Err(format!("chaos[{i}]: event has no inject, clear or process"));
            }
            _ => {
                return Err(format!(
                    "chaos[{i}]: event has more than one of inject, clear and process"
                ));
            }
        }
    }
    Ok(skip)
}

/// The fault keys set on an inject (every key but `name`).
fn fault_keys(inj: &Inject) -> Vec<&'static str> {
    let opts = [
        (
            "sse_silent_stall_after_ms",
            inj.sse_silent_stall_after_ms.is_some(),
        ),
        ("sse_latency_ms", inj.sse_latency_ms.is_some()),
        ("sse_bandwidth_kbps", inj.sse_bandwidth_kbps.is_some()),
        ("sse_down_ms", inj.sse_down_ms.is_some()),
        ("http_down_ms", inj.http_down_ms.is_some()),
        ("both_down_ms", inj.both_down_ms.is_some()),
        (
            "sse_half_open_after_bytes",
            inj.sse_half_open_after_bytes.is_some(),
        ),
        ("sse_http_status", inj.sse_http_status.is_some()),
        ("http_status", inj.http_status.is_some()),
        ("primary_refused_ms", inj.primary_refused_ms.is_some()),
        ("primary_hang_ms", inj.primary_hang_ms.is_some()),
        ("primary_latency_ms", inj.primary_latency_ms.is_some()),
        ("proxy", !inj.proxy.is_empty()),
        ("toxic", inj.toxic.is_some()),
    ];
    opts.iter()
        .filter(|(_, set)| *set)
        .map(|(k, _)| *k)
        .collect()
}

/// Exactly one of the aliases the single-upstream rig applies through
/// toxiproxy, or a low-level toxic on a named proxy.
fn single_rig_alias(inj: &Inject) -> bool {
    matches!(
        fault_keys(inj).as_slice(),
        ["sse_silent_stall_after_ms"
            | "sse_latency_ms"
            | "sse_bandwidth_kbps"
            | "sse_down_ms"
            | "both_down_ms"
            | "sse_half_open_after_bytes"]
            | ["proxy", "toxic"]
    )
}

/// Validates the failover rig's events: it applies only its self-restoring
/// inject aliases, with no clear or process handling.
pub(crate) fn validate_failover_events(events: &[Event]) -> Result<(), String> {
    for (i, ev) in events.iter().enumerate() {
        let ok = match (&ev.inject, &ev.clear, &ev.process) {
            (Some(inj), None, None) => matches!(
                fault_keys(inj).as_slice(),
                ["sse_down_ms" | "primary_refused_ms" | "primary_hang_ms" | "primary_latency_ms"]
            ),
            _ => false,
        };
        if !ok {
            return Err(format!(
                "chaos[{i}]: the failover rig handles only inject events (primary_refused_ms, primary_hang_ms, primary_latency_ms, sse_down_ms); got {ev:?}"
            ));
        }
    }
    Ok(())
}

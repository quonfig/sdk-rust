//! One hedged fetch cycle and its installs through the generation guard
//! (Go `fetchCycle`, `quonfig.go:1229-1346`).

use std::sync::Arc;

use tokio::time::Instant;

use super::{LegOk, Transport, host_of, is_auth_class};
use crate::client::{InstallOutcome, Shared};
use crate::error::FetchError;

/// One fired leg, kept for the init loop's log lines and its
/// every-leg-rejected-the-key check (Go `legOutcome`).
#[derive(Clone, Debug)]
pub(crate) struct LegOutcome {
    pub(crate) index: usize,
    pub(crate) status: u16,
    /// `None` for a leg that answered 200 or 304.
    pub(crate) err: Option<super::LegError>,
}

/// What one cycle did (Go `cycleOutcome`).
#[derive(Debug, Default)]
pub(crate) struct CycleOutcome {
    pub(crate) installed: bool,
    /// How many installs it made, for the `refresh()` delivery barrier.
    pub(crate) installs: u32,
    pub(crate) legs: Vec<LegOutcome>,
}

/// Fetches through the hedge and installs every result in arrival order
/// through the guard, so the highest generation wins and a late newer leg
/// heals forward. Never cancels a leg. Returns an error only when every
/// fired leg failed.
pub(crate) async fn fetch_cycle(
    shared: &Arc<Shared>,
    transport: &Arc<Transport>,
    deadline: Option<Instant>,
) -> (CycleOutcome, Result<(), FetchError>) {
    let mut out = CycleOutcome::default();
    let mut rx = transport.fetch_hedged(deadline);
    let (mut fired, mut failures, mut primary_status) = (0, 0, 0);
    let mut last_err = None;
    while let Some(lr) = rx.recv().await {
        fired += 1;
        if lr.index == 0 {
            primary_status = lr.status;
        }
        out.legs.push(LegOutcome {
            index: lr.index,
            status: lr.status,
            err: lr.outcome.as_ref().err().cloned(),
        });
        let ok = match lr.outcome {
            Err(e) => {
                failures += 1;
                last_err = Some((e, lr.status));
                continue;
            }
            Ok(ok) => ok,
        };
        let LegOk::Envelope {
            envelope,
            prev_etag,
            stored_etag,
        } = ok
        else {
            // 304: the leg confirmed the held config is current.
            shared.record_successful_refresh();
            continue;
        };
        let generation = envelope.meta.generation;
        let index = lr.index;
        // The snapshot build is CPU work: off the runtime thread.
        let sh = Arc::clone(shared);
        let outcome =
            tokio::task::spawn_blocking(move || sh.install_guarded(envelope, Some(index)))
                .await
                .unwrap_or(InstallOutcome::NotInstalled {
                    strictly_older: false,
                });
        match outcome {
            InstallOutcome::Installed => {
                shared.deliver_config_updates(false);
                if let Some(t) = &shared.telemetry {
                    t.failover.resolved_from(index);
                }
                out.installed = true;
                out.installs += 1;
            }
            InstallOutcome::NotInstalled { strictly_older } => {
                // A dropped gen<=0 or strictly older payload must not keep
                // its ETag, or a repaired same-sha response 304s forever
                // (contract Test 11). A same-generation 200 keeps it.
                if strictly_older || generation <= 0 {
                    transport.rollback_etag(index, &prev_etag, &stored_etag);
                }
                if strictly_older {
                    if let Some(t) = &shared.telemetry {
                        t.failover.guard_rejected();
                    }
                }
                // The fetch succeeded; only the install was a no-op.
                shared.record_successful_refresh();
            }
        }
    }
    if fired > 1 {
        if let Some(t) = &shared.telemetry {
            t.failover.hedge_fired();
        }
    }
    if out.installed || fired == 0 || failures < fired {
        return (out, Ok(()));
    }
    let (e, status) = last_err.expect("every fired leg failed");
    // Auth-failure rule R2: no leg returned 200/304 and the primary
    // answered auth-class. Only the fallback poller acts on it.
    let err = if is_auth_class(primary_status) {
        FetchError::auth_rejected(e.message, primary_status, host_of(&transport.base_urls[0]))
    } else {
        FetchError::new(e.message, (status != 0).then_some(status))
    };
    (out, Err(err))
}

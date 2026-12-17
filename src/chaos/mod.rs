//! The cross-SDK chaos harness core (plan section 8, milestone 10a), ported
//! from sdk-go's `chaos_*_test.go`.
//!
//! - [`scenario`]: the strict scenario YAML loader (ITD
//!   `chaos/schema/scenario.schema.json`, Timeline rule 4).
//! - [`expr`]: the assertion vocabulary (ITD chaos/README.md).
//! - [`step`]: the per-tick expectation step (Timeline rules 1-5) and the
//!   run report.
//! - [`probe`]: what the expressions read from a live client.
//! - [`events`]: which chaos events the rigs can perform.
//! - `toxiproxy`: the toxiproxy admin client and inject translation.
//! - `runner`: the single-upstream rig (milestone 10b), an `#[ignore]`d
//!   test run by `scripts/run-chaos.sh` against toxiproxy and api-delivery.
//! - `failover`: the failover and ordering rigs (milestone 10c), `#[ignore]`d
//!   tests run by `scripts/run-failover-chaos.sh`; they spawn their own
//!   api-delivery upstreams.
//!
//! Compiled only for `cargo test` with the hidden `test-hooks` feature (no
//! custom `--cfg`), so `cargo clippy --all-targets --all-features` lints it
//! on every PR. Everything but the `#[ignore]`d runner runs without
//! toxiproxy or api-delivery.

pub(crate) mod events;
pub(crate) mod expr;
#[cfg(test)]
mod failover;
pub(crate) mod probe;
#[cfg(test)]
mod runner;
// Some setup fields (sdk, topology, http_endpoint) are only decoded, so
// the loader rejects unknown keys; no rig reads them.
#[allow(dead_code)]
pub(crate) mod scenario;
pub(crate) mod step;
#[cfg(test)]
mod toxiproxy;

#[cfg(test)]
mod failover_tests;
#[cfg(test)]
mod probe_tests;
#[cfg(test)]
mod runner_tests;
#[cfg(test)]
mod tests;

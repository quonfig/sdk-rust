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
//!
//! Compiled only for `cargo test` with the hidden `test-hooks` feature (no
//! custom `--cfg`), so `cargo clippy --all-targets --all-features` lints it
//! on every PR. The scenario runners that drive toxiproxy and api-delivery
//! come with milestones 10b (single upstream) and 10c (failover, ordering);
//! everything here runs without either.

pub(crate) mod events;
pub(crate) mod expr;
pub(crate) mod probe;
// The setup and chaos fields are read by the scenario runners (10b, 10c);
// here they are only decoded, so the loader rejects unknown keys.
#[allow(dead_code)]
pub(crate) mod scenario;
pub(crate) mod step;

#[cfg(test)]
mod probe_tests;
#[cfg(test)]
mod tests;

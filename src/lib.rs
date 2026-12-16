//! Quonfig SDK for Rust: feature flags, live config and dynamic log levels.
//!
//! This crate is under construction. So far a [`Client`] can load a local
//! workspace (datadir mode) and evaluate it through the typed getters;
//! delivery, secrets and telemetry come in later milestones of the Quonfig
//! project plan `plans/2026-12-15-sdk-rust.md`.

// Internal building blocks for the client. Some are wired up by later
// milestones, so they have no caller yet outside their own tests.
mod bound;
mod callbacks;
mod client;
#[allow(dead_code)]
mod config;
mod context;
mod details;
mod dev_context;
#[allow(dead_code)]
mod duration;
#[allow(dead_code)]
mod env;
mod error;
#[allow(dead_code)]
mod eval;
#[allow(dead_code)]
mod getters;
#[allow(dead_code)]
mod gofmt;
#[allow(dead_code)]
mod goparse;
#[allow(dead_code)]
mod jsonde;
#[allow(dead_code)]
mod resolve;
#[allow(dead_code)]
mod runtime;
#[allow(dead_code)]
mod sync;
#[allow(dead_code)]
mod wait;
#[allow(dead_code)]
mod workspace;

pub use bound::BoundClient;
pub use client::{Client, ClientBuilder, WeakClient};
pub use context::{ContextValue, Contexts};
pub use details::{
    ErrorCode, EvalError, EvaluationDetails, LogLevel, ParseLogLevelError, Reason, Value, ValueType,
};
pub use error::BuildError;

#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub mod test_hooks;
#[cfg(test)]
mod testitd;
#[cfg(test)]
mod testlog;

// The approved runtime dependencies (plan section 4, D1) are pinned in
// milestone 1, ahead of the milestones that first use them. Remove each line
// when its crate gains a real use.
use aes_gcm as _;
use base64 as _;
use hkdf as _;
use md5 as _;
use reqwest as _;
use sha2 as _;
use x25519_dalek as _;

/// The value of the `X-Quonfig-SDK-Version` header on every request
/// (plan section 6.2).
#[allow(dead_code)]
pub(crate) const SDK_VERSION_HEADER: &str = concat!("rust-", env!("CARGO_PKG_VERSION"));

#[cfg(test)]
mod tests {
    #[test]
    fn sdk_version_header_names_rust_and_the_crate_version() {
        let header = super::SDK_VERSION_HEADER;
        assert_eq!(
            header.strip_prefix("rust-"),
            Some(env!("CARGO_PKG_VERSION"))
        );
    }
}

//! Quonfig SDK for Rust: feature flags, live config and dynamic log levels.
//!
//! Build one [`Client`] per process with [`Client::builder`], then read
//! configs through the typed getters: the `_or` form (such as
//! [`Client::get_int_or`]) returns the caller's default when there is no
//! value, and the `Result` form (such as [`Client::get_int`]) says why.
//! Getters are synchronous and never wait on the network; delivery (hedged
//! HTTP fetch, an SSE stream and a fallback poller) and telemetry run on an
//! SDK-owned background thread.
//!
//! ```no_run
//! use quonfig::{Client, Contexts};
//!
//! # fn main() -> Result<(), quonfig::BuildError> {
//! let client = Client::builder().build()?; // key from QUONFIG_BACKEND_SDK_KEY
//! let ctx = Contexts::new().with("user", [("key", "u-123")]);
//! if client.is_enabled("new-checkout", Some(&ctx)) {
//!     // ...
//! }
//! let limit = client.get_int_or("api.rate-limit", Some(&ctx), 100);
//! # let _ = limit;
//! client.close();
//! # Ok(())
//! # }
//! ```
//!
//! The README covers init failure, contexts, secrets, telemetry, shutdown,
//! logging and panics.

// Internal building blocks for the client. Some are wired up by later
// milestones, so they have no caller yet outside their own tests.
mod bound;
mod callbacks;
#[cfg(all(test, feature = "test-hooks"))]
mod chaos;
mod client;
#[allow(dead_code)]
mod config;
mod context;
mod delivery;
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
mod http;
#[allow(dead_code)]
mod jsonde;
mod options;
mod qf1;
mod ready;
#[allow(dead_code)]
mod resolve;
#[allow(dead_code)]
mod runtime;
#[allow(dead_code)]
mod sync;
mod telemetry;
#[cfg(any(test, feature = "test-hooks"))]
#[cfg_attr(not(feature = "test-hooks"), allow(dead_code))]
mod test_stub;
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
pub use error::{BuildError, FetchError, InitError, InitErrorReason, WaitError};
pub use options::{ConnectionState, OnInitFailure, ResolvedFrom};
pub use qf1::Qf1ErrorClass;
pub use telemetry::ContextTelemetryMode;

#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub mod test_hooks;
// Every Rust snippet in the README compiles as a doctest (tests/readme.rs
// checks none is fenced out).
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;

#[cfg(test)]
mod testitd;
#[cfg(test)]
mod testlog;

/// The value of the `X-Quonfig-SDK-Version` header on every request
/// (plan section 6.2).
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

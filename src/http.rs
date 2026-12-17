//! The SDK's HTTP clients (plan section 3): rustls with the `ring` provider
//! and the OS trust store, configured explicitly so feature unification in
//! the customer's tree cannot change the TLS backend.

use std::sync::Arc;
use std::time::Duration;

use rustls_platform_verifier::BuilderVerifierExt as _;

/// The rustls client config every SDK client starts from.
fn tls_config() -> Result<rustls::ClientConfig, String> {
    // ring is the approved provider (plan section 4). rustls 0.23.48
    // deprecated its constructor for lacking post-quantum key exchange; the
    // replacement provider is aws-lc-rs, which the plan rules out.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    Ok(rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_platform_verifier()
        .map_err(|e| e.to_string())?
        .with_no_client_auth())
}

/// The telemetry client: the P1 connect + TLS deadline, and idle
/// connections closed after 30s, well under Fly's 60s idle close, so a 60s
/// tick never races a reused socket (sdk-go `newDefaultHTTPClient`).
pub(crate) fn telemetry_client(connect_timeout: Duration) -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .tls_backend_preconfigured(tls_config()?)
        .connect_timeout(connect_timeout)
        .pool_idle_timeout(Duration::from_secs(30))
        .pool_max_idle_per_host(2)
        .build()
        .map_err(|e| e.to_string())
}

/// The rustls config of the SSE client: ALPN offers only `http/1.1`. An
/// h2-preferring edge (Fly's) would otherwise pick h2 and every connect
/// would fail (qfg-hpqj), and an h2 stream can stall without a visible
/// error (sdk-go `sse_client.go`).
pub(crate) fn sse_tls_config() -> Result<rustls::ClientConfig, String> {
    let mut c = tls_config()?;
    c.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(c)
}

/// The SSE client: HTTP/1.1 only. The header timeout and the idle watchdog
/// run on the SDK runtime's clock, so no client-level timeout is set.
pub(crate) fn sse_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .tls_backend_preconfigured(sse_tls_config()?)
        .http1_only()
        .pool_max_idle_per_host(0)
        .build()
        .map_err(|e| e.to_string())
}

/// The config-fetch client. Every leg is bounded by the hedge abort on the
/// SDK runtime's clock, so no client-level timeout is set.
pub(crate) fn config_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .tls_backend_preconfigured(tls_config()?)
        .pool_idle_timeout(Duration::from_secs(30))
        .build()
        .map_err(|e| e.to_string())
}

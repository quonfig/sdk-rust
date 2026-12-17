//! Public error types (plan section 5.2, D20).

use std::fmt;
use std::time::Duration;

/// Why [`crate::ClientBuilder::build`] did not return a client.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum BuildError {
    /// The builder settings are invalid or incomplete. Returned before any
    /// I/O, for example for an empty SDK key, or for neither an SDK key nor a
    /// datadir.
    #[error("quonfig: invalid configuration: {0}")]
    Config(String),
    /// Datadir mode could not load the workspace: no config file in it
    /// loaded, or the environment is missing or not in the workspace. The
    /// text names paths and reasons, never a config value.
    #[error("quonfig: datadir load failed: {0}")]
    Datadir(String),
    /// Delivery mode found no config by the end of the init timeout, or
    /// every delivery leg rejected the SDK key, under
    /// [`OnInitFailure::Fail`](crate::OnInitFailure::Fail). Displays as
    /// the [`InitError`]; [`source`](std::error::Error::source) returns it
    /// (plan D20).
    #[error("{0}")]
    Init(#[from] InitError),
}

impl BuildError {
    /// The init failure, when this is [`BuildError::Init`].
    pub fn init_error(&self) -> Option<&InitError> {
        match self {
            Self::Init(e) => Some(e),
            _ => None,
        }
    }
}

/// Why init gave up under [`OnInitFailure::Fail`](crate::OnInitFailure::Fail)
/// (Go `InitErrorReason`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum InitErrorReason {
    /// The last attempt was still waiting on delivery when the init timeout
    /// ran out (the legs hang), or no attempt ran.
    Timeout,
    /// Every attempt failed (connection refused, DNS, 5xx, ...) until the
    /// init timeout ran out.
    Unavailable,
    /// Every delivery leg rejected the SDK key (401, 403, 404 or 410).
    /// Returned at once, without waiting out the init timeout.
    Unauthorized,
}

impl InitErrorReason {
    /// `timeout`, `unavailable` or `unauthorized`, as in every Quonfig SDK.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Timeout => "timeout",
            Self::Unavailable => "unavailable",
            Self::Unauthorized => "unauthorized",
        }
    }
}

impl fmt::Display for InitErrorReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Delivery-mode init failed (Go `InitError`). Names hosts and statuses,
/// never URL userinfo, the SDK key or a response body.
#[derive(Debug)]
#[non_exhaustive]
pub struct InitError {
    reason: InitErrorReason,
    elapsed: Duration,
    attempts: u32,
    cause: Option<FetchError>,
    /// `primary=<host>: <err>; secondary=<host>: <err>`.
    legs: String,
}

impl InitError {
    pub(crate) fn new(
        reason: InitErrorReason,
        elapsed: Duration,
        attempts: u32,
        cause: Option<FetchError>,
        legs: String,
    ) -> Self {
        Self {
            reason,
            elapsed,
            attempts,
            cause,
            legs,
        }
    }

    /// Why init gave up.
    pub fn reason(&self) -> InitErrorReason {
        self.reason
    }

    /// How long init tried before giving up.
    pub fn elapsed(&self) -> Duration {
        self.elapsed
    }

    /// How many hedged fetch attempts it made.
    pub fn attempts(&self) -> u32 {
        self.attempts
    }

    /// Whether the reason is [`InitErrorReason::Timeout`] (Go
    /// `errors.Is(err, ErrInitializationTimeout)`).
    pub fn is_timeout(&self) -> bool {
        self.reason == InitErrorReason::Timeout
    }
}

impl fmt::Display for InitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let secs = self.elapsed.as_secs_f64();
        match self.reason {
            InitErrorReason::Unauthorized => {
                f.write_str("quonfig: init failed: SDK key rejected by every delivery leg")?;
            }
            InitErrorReason::Timeout => write!(
                f,
                "initialization_timeout: quonfig: init failed: no config after {secs:.1}s"
            )?,
            InitErrorReason::Unavailable => write!(
                f,
                "quonfig: init failed: no config after {secs:.1}s (delivery unavailable)"
            )?,
        }
        if !self.legs.is_empty() {
            write!(f, ". {}", self.legs)?;
        }
        Ok(())
    }
}

impl std::error::Error for InitError {
    /// The last delivery error.
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.cause
            .as_ref()
            .map(|e| e as &(dyn std::error::Error + 'static))
    }
}

/// A config fetch failed on every leg ([`crate::Client::refresh`], and the
/// cause of an [`InitError`]). Carries hosts and statuses only.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct FetchError {
    message: String,
    status: Option<u16>,
    auth_rejected: bool,
    /// The primary's `host[:port]` for an auth rejection.
    host: Option<String>,
}

impl FetchError {
    pub(crate) fn new(message: String, status: Option<u16>) -> Self {
        Self {
            message,
            status,
            auth_rejected: false,
            host: None,
        }
    }

    /// No leg answered 200 or 304 and the primary answered 401, 403, 404 or
    /// 410 (Go `authRejectedError`).
    pub(crate) fn auth_rejected(message: String, status: u16, host: String) -> Self {
        Self {
            message,
            status: Some(status),
            auth_rejected: true,
            host: Some(host),
        }
    }

    /// The primary's host of an auth rejection, for the auth-failed ERROR.
    pub(crate) fn auth_host(&self) -> Option<&str> {
        self.host.as_deref()
    }

    pub(crate) fn closed() -> Self {
        Self::new("quonfig: client closed".into(), None)
    }

    /// The HTTP status of the leg the message describes, when one answered.
    pub fn status(&self) -> Option<u16> {
        self.status
    }

    /// Whether the primary rejected the SDK key and no leg served config.
    pub fn is_auth_rejected(&self) -> bool {
        self.auth_rejected
    }
}

impl fmt::Display for FetchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for FetchError {}

/// Why [`crate::Client::wait_for_ready`] returned without a config.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum WaitError {
    /// The timeout ran out first.
    #[error("quonfig: timed out waiting for config")]
    Timeout,
    /// The client was closed before it had config.
    #[error("quonfig: client closed")]
    Closed,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Plan section 5: every public error is `Error + Send + Sync + 'static`.
    #[test]
    fn errors_are_send_sync_static() {
        fn assert_error<E: std::error::Error + Send + Sync + 'static>() {}
        assert_error::<BuildError>();
        assert_error::<InitError>();
        assert_error::<FetchError>();
        assert_error::<WaitError>();
    }

    /// D20: `BuildError::Init` displays as its `InitError` and exposes it
    /// through `init_error()` and `source()`.
    #[test]
    fn build_error_init_is_transparent() {
        use std::error::Error as _;
        let cause = FetchError::new("unexpected status 503 from http://h".into(), Some(503));
        let ie = InitError::new(
            InitErrorReason::Unavailable,
            Duration::from_millis(600),
            2,
            Some(cause),
            "primary=h: HTTP 503".into(),
        );
        let text = ie.to_string();
        let be = BuildError::from(ie);
        assert_eq!(be.to_string(), text);
        assert_eq!(
            text,
            "quonfig: init failed: no config after 0.6s (delivery unavailable). primary=h: HTTP 503"
        );
        let inner = be.init_error().expect("init error");
        assert_eq!(inner.reason(), InitErrorReason::Unavailable);
        assert_eq!(inner.attempts(), 2);
        assert!(!inner.is_timeout());
        let src = be.source().expect("source is the InitError");
        assert!(src.is::<InitError>());
        assert_eq!(
            src.source().map(ToString::to_string).as_deref(),
            Some("unexpected status 503 from http://h")
        );
        assert!(BuildError::Config("x".into()).init_error().is_none());
    }

    #[test]
    fn timeout_text_keeps_the_initialization_timeout_prefix() {
        let ie = InitError::new(
            InitErrorReason::Timeout,
            Duration::from_millis(200),
            1,
            None,
            String::new(),
        );
        assert!(ie.is_timeout());
        assert_eq!(
            ie.to_string(),
            "initialization_timeout: quonfig: init failed: no config after 0.2s"
        );
    }
}

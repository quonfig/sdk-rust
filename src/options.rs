//! Public option and diagnostic enums for delivery mode (plan sections 5.1,
//! 5.2 and 5.7).

use std::sync::atomic::{AtomicBool, Ordering};

use crate::delivery::init::Mode;

/// What [`crate::ClientBuilder::build`] does when delivery mode has no
/// config by the end of the init timeout (Go `OnInitFailure`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum OnInitFailure {
    /// Return [`crate::BuildError::Init`]; no client exists, so the
    /// orchestrator's restart is the retry. Every leg rejecting the SDK key
    /// fails at once. The default.
    #[default]
    Fail,
    /// Keep blocking and retrying until a config arrives.
    Wait,
    /// Return a client that serves the callers' defaults and keep retrying
    /// in the background; [`crate::Client::is_ready`] turns true when it
    /// heals.
    Continue,
    /// The earlier name of [`OnInitFailure::Fail`]; logs a one-time WARN.
    #[doc(hidden)]
    #[deprecated(note = "use OnInitFailure::Fail")]
    Raise,
    /// The earlier name of [`OnInitFailure::Continue`]; logs a one-time
    /// WARN.
    #[doc(hidden)]
    #[deprecated(note = "use OnInitFailure::Continue")]
    Return,
}

impl OnInitFailure {
    #[allow(deprecated)]
    pub(crate) fn mode(self) -> Mode {
        match self {
            Self::Fail | Self::Raise => Mode::Fail,
            Self::Wait => Mode::Wait,
            Self::Continue | Self::Return => Mode::Continue,
        }
    }

    /// The one-time WARN for a deprecated alias (Go
    /// `warnDeprecatedInitAlias`): the alias and its replacement, once per
    /// process per alias.
    #[allow(deprecated)]
    pub(crate) fn deprecation_warning(self) -> Option<String> {
        let (flag, old, new) = match self {
            Self::Raise => (&RAISE, "Raise", "Fail"),
            Self::Return => (&RETURN, "Return", "Continue"),
            _ => return None,
        };
        if flag.swap(true, Ordering::AcqRel) {
            return None;
        }
        Some(format!(
            "[quonfig] on_init_failure(OnInitFailure::{old}) is deprecated; use OnInitFailure::{new} event=quonfig.init.deprecated_alias"
        ))
    }
}

/// Once-per-process flags for the deprecated init aliases.
static RAISE: AtomicBool = AtomicBool::new(false);
static RETURN: AtomicBool = AtomicBool::new(false);

/// Serializes the tests that count the alias warning.
#[cfg(test)]
pub(crate) static DEPRECATION_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Re-arms the alias warnings (Go `deprecatedInitAliasWarn.Delete`). Hold
/// [`DEPRECATION_TEST_LOCK`] across the reset and the count.
#[cfg(test)]
pub(crate) fn reset_deprecation_warnings() {
    RAISE.store(false, Ordering::Release);
    RETURN.store(false, Ordering::Release);
}

/// Which configured delivery leg served the config the client holds (Go
/// `ResolvedFrom`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ResolvedFrom {
    /// The first API URL.
    Primary,
    /// A later API URL, reached through failover.
    Secondary,
}

impl ResolvedFrom {
    pub(crate) fn from_index(i: usize) -> Self {
        if i == 0 {
            Self::Primary
        } else {
            Self::Secondary
        }
    }

    /// `primary` or `secondary`, as Go reports it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Primary => "primary",
            Self::Secondary => "secondary",
        }
    }
}

/// The client's connection to the delivery service, as
/// [`crate::Client::connection_state`] reports it (Go `ConnectionState`;
/// the values are the cross-SDK contract's).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ConnectionState {
    /// Before the stream first connects, and for a client with no stream
    /// (a datadir client, or one built with `sse(false)`).
    Initializing,
    /// The config stream is live: it delivered a valid frame.
    Connected,
    /// The stream dropped and is between reconnect attempts.
    Disconnected,
    /// The stream is down and the fallback poller keeps config fresh.
    FallingBack,
}

impl ConnectionState {
    /// `initializing`, `connected`, `disconnected` or `falling_back`, as
    /// every Quonfig SDK reports it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Initializing => "initializing",
            Self::Connected => "connected",
            Self::Disconnected => "disconnected",
            Self::FallingBack => "falling_back",
        }
    }

    pub(crate) fn to_u8(self) -> u8 {
        match self {
            Self::Initializing => 0,
            Self::Connected => 1,
            Self::Disconnected => 2,
            Self::FallingBack => 3,
        }
    }

    pub(crate) fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Connected,
            2 => Self::Disconnected,
            3 => Self::FallingBack,
            _ => Self::Initializing,
        }
    }
}

impl std::fmt::Display for ConnectionState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connection_state_strings_and_round_trip() {
        for (s, want) in [
            (ConnectionState::Initializing, "initializing"),
            (ConnectionState::Connected, "connected"),
            (ConnectionState::Disconnected, "disconnected"),
            (ConnectionState::FallingBack, "falling_back"),
        ] {
            assert_eq!(s.as_str(), want);
            assert_eq!(s.to_string(), want);
            assert_eq!(ConnectionState::from_u8(s.to_u8()), s);
        }
    }

    #[test]
    #[allow(deprecated)]
    fn aliases_map_to_their_policies_and_warn_once() {
        assert_eq!(OnInitFailure::default(), OnInitFailure::Fail);
        assert_eq!(OnInitFailure::Raise.mode(), Mode::Fail);
        assert_eq!(OnInitFailure::Return.mode(), Mode::Continue);
        assert_eq!(OnInitFailure::Wait.mode(), Mode::Wait);
        assert!(OnInitFailure::Fail.deprecation_warning().is_none());
        let _serial = crate::sync::lock(&super::DEPRECATION_TEST_LOCK);
        super::reset_deprecation_warnings();
        let n = (0..3)
            .filter_map(|_| OnInitFailure::Return.deprecation_warning())
            .inspect(|w| {
                assert!(
                    w.contains("OnInitFailure::Return) is deprecated; use OnInitFailure::Continue")
                )
            })
            .count();
        assert_eq!(n, 1);
    }
}

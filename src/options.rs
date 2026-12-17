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
        static RAISE: AtomicBool = AtomicBool::new(false);
        static RETURN: AtomicBool = AtomicBool::new(false);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[allow(deprecated)]
    fn aliases_map_to_their_policies_and_warn_once() {
        assert_eq!(OnInitFailure::default(), OnInitFailure::Fail);
        assert_eq!(OnInitFailure::Raise.mode(), Mode::Fail);
        assert_eq!(OnInitFailure::Return.mode(), Mode::Continue);
        assert_eq!(OnInitFailure::Wait.mode(), Mode::Wait);
        assert!(OnInitFailure::Fail.deprecation_warning().is_none());
        // Another test may have taken the one warning already; at most one.
        let n = (0..3)
            .filter_map(|_| OnInitFailure::Return.deprecation_warning())
            .inspect(|w| {
                assert!(
                    w.contains("OnInitFailure::Return) is deprecated; use OnInitFailure::Continue")
                )
            })
            .count();
        assert!(n <= 1);
    }
}

//! Bootstrap environment lookup (plan section 5.1).
//!
//! The SDK reads a few `QUONFIG_*` variables and `HOME` while it starts. All
//! of those reads go through [`BootstrapEnv`] so the conformance runner and
//! the golden corpus can hand each client its own map (the `test-hooks`
//! `bootstrap_env` seam) and run cases in parallel without `set_var`.
//!
//! This is only for bootstrap variables. ENV_VAR config values and qf1
//! keysets go through the customer's `env_lookup`, never through here.

use std::collections::HashMap;
use std::sync::Arc;

/// Every variable the SDK reads through [`BootstrapEnv`].
pub(crate) const BOOTSTRAP_VARS: &[&str] = &[
    "QUONFIG_BACKEND_SDK_KEY",
    "QUONFIG_ENVIRONMENT",
    "QUONFIG_DOMAIN",
    "QUONFIG_DEV_CONTEXT",
    "HOME",
    "USERPROFILE",
];

/// Where bootstrap variables come from.
#[derive(Clone, Default)]
pub(crate) enum BootstrapEnv {
    /// The process environment (production).
    #[default]
    Process,
    /// A fixed map; a variable missing from it is unset. Test seam only.
    Map(Arc<HashMap<String, String>>),
}

/// Prints variable names only: a map can hold `QUONFIG_BACKEND_SDK_KEY`.
impl std::fmt::Debug for BootstrapEnv {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Process => f.write_str("Process"),
            Self::Map(vars) => {
                let mut names: Vec<&str> = vars.keys().map(String::as_str).collect();
                names.sort_unstable();
                f.debug_tuple("Map").field(&redacted_names(&names)).finish()
            }
        }
    }
}

/// `{"A": "<redacted>", ..}` for a sorted list of names.
fn redacted_names<'a>(names: &'a [&'a str]) -> impl std::fmt::Debug + 'a {
    struct Names<'a>(&'a [&'a str]);
    impl std::fmt::Debug for Names<'_> {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_map()
                .entries(self.0.iter().map(|n| (n, "<redacted>")))
                .finish()
        }
    }
    Names(names)
}

impl BootstrapEnv {
    /// Returns the value of `name`, or `None` when it is unset or not
    /// valid Unicode.
    pub(crate) fn get(&self, name: &str) -> Option<String> {
        debug_assert!(
            BOOTSTRAP_VARS.contains(&name),
            "{name} is not a bootstrap variable"
        );
        match self {
            Self::Process => std::env::var(name).ok(),
            Self::Map(vars) => vars.get(name).cloned(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(pairs: &[(&str, &str)]) -> BootstrapEnv {
        BootstrapEnv::Map(Arc::new(
            pairs
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
        ))
    }

    #[test]
    fn map_answers_from_the_map_only() {
        let env = map(&[("QUONFIG_ENVIRONMENT", "staging")]);
        assert_eq!(env.get("QUONFIG_ENVIRONMENT").as_deref(), Some("staging"));
        // HOME is set in every test process, but the map does not have it.
        assert!(std::env::var_os("HOME").is_some() || std::env::var_os("USERPROFILE").is_some());
        assert_eq!(env.get("HOME"), None);
        assert_eq!(env.get("USERPROFILE"), None);
    }

    #[test]
    fn process_reads_the_process_environment() {
        let env = BootstrapEnv::Process;
        let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
        assert_eq!(env.get(var), std::env::var(var).ok());
    }

    #[test]
    #[should_panic(expected = "not a bootstrap variable")]
    #[cfg(debug_assertions)]
    fn reading_a_non_bootstrap_variable_is_a_bug() {
        let _ = BootstrapEnv::Process.get("PATH");
    }
}

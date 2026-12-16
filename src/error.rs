//! Public error types.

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
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Plan section 5: every public error is `Error + Send + Sync + 'static`.
    #[test]
    fn build_error_is_a_send_sync_static_error() {
        fn assert_error<E: std::error::Error + Send + Sync + 'static>() {}
        assert_error::<BuildError>();
    }
}

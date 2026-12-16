//! The dev context (plan section 5.8), ported from `sdk-go/dev_context.go`.
//!
//! `qfg login` writes the developer's email to `~/.quonfig/tokens.json`
//! (or `tokens-<domain-with-dashes>.json` for a non-production domain).
//! When that file is there, the client adds `quonfig-user.email` under its
//! global context, so rules keyed on it fire on a developer's machine and
//! never in production, where no one has logged in.

use std::path::PathBuf;

use crate::context::Contexts;
use crate::env::BootstrapEnv;

/// The default API URLs for `domain` (Go `apiURLsForDomain`).
pub(crate) fn api_urls_for_domain(domain: &str) -> Vec<String> {
    vec![
        format!("https://primary.{domain}"),
        format!("https://secondary.{domain}"),
    ]
}

/// Go `tokenFilenameForAPIURLs`.
pub(crate) fn token_filename(api_urls: &[String]) -> String {
    match derive_domain(api_urls) {
        None => "tokens.json".to_owned(),
        Some(d) if d == "quonfig.com" => "tokens.json".to_owned(),
        Some(d) => format!("tokens-{}.json", d.replace('.', "-")),
    }
}

/// Go `deriveDomainFromAPIURLs`: the first URL's host without a leading
/// `app.` or `primary.`.
fn derive_domain(api_urls: &[String]) -> Option<String> {
    let url = api_urls.first()?;
    let rest = url.split_once("://")?.1;
    let authority = rest.split(['/', '?', '#']).next()?;
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = if let Some(bracketed) = host_port.strip_prefix('[') {
        bracketed.split(']').next()?
    } else {
        host_port.split(':').next()?
    };
    if host.is_empty() {
        return None;
    }
    for prefix in ["app.", "primary."] {
        if let Some(d) = host.strip_prefix(prefix) {
            return Some(d.to_owned());
        }
    }
    Some(host.to_owned())
}

/// Go `resolveDevContextEnabled`: the builder setting, else
/// `QUONFIG_DEV_CONTEXT` (`false` turns it off), else on.
pub(crate) fn enabled(explicit: Option<bool>, env: &BootstrapEnv) -> bool {
    explicit.unwrap_or_else(|| env.get("QUONFIG_DEV_CONTEXT").as_deref() != Some("false"))
}

/// Go `os.UserHomeDir`: `HOME` on Unix, `USERPROFILE` on Windows.
fn home_dir(env: &BootstrapEnv) -> Option<PathBuf> {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    env.get(var).filter(|h| !h.is_empty()).map(PathBuf::from)
}

/// Go `loadQuonfigUserContext`: `{"quonfig-user": {"email": ..}}`, or
/// `None` when there is no tokens file or no email in it. A file that
/// cannot be read or parsed logs one WARN.
pub(crate) fn load(api_urls: &[String], env: &BootstrapEnv) -> Option<Contexts> {
    let path = home_dir(env)?
        .join(".quonfig")
        .join(token_filename(api_urls));
    let raw = match std::fs::read(&path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            log::warn!(
                target: "quonfig",
                "quonfig dev-context: could not read tokens file; skipping injection path={:?} err={:?}",
                path.display().to_string(),
                e.to_string()
            );
            return None;
        }
    };
    #[derive(serde::Deserialize)]
    struct Tokens {
        #[serde(rename = "userEmail", default)]
        user_email: Option<String>,
    }
    let tokens: Tokens = match serde_json::from_slice(&raw) {
        Ok(t) => t,
        Err(_) => {
            // serde's message can quote the file, which holds tokens.
            log::warn!(
                target: "quonfig",
                "quonfig dev-context: could not parse tokens file; skipping injection path={:?}",
                path.display().to_string()
            );
            return None;
        }
    };
    let email = tokens.user_email.filter(|e| !e.is_empty())?;
    Some(Contexts::new().with("quonfig-user", [("email", email)]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Arc;

    fn urls(u: &[&str]) -> Vec<String> {
        u.iter().map(|s| (*s).to_owned()).collect()
    }

    /// Port of `dev_context_domain_test.go`.
    #[test]
    fn token_filename_follows_the_api_domain() {
        assert_eq!(token_filename(&[]), "tokens.json");
        assert_eq!(
            token_filename(&api_urls_for_domain("quonfig.com")),
            "tokens.json"
        );
        assert_eq!(
            token_filename(&api_urls_for_domain("quonfig-staging.com")),
            "tokens-quonfig-staging-com.json"
        );
        assert_eq!(
            token_filename(&urls(&["https://app.quonfig-localhost"])),
            "tokens-quonfig-localhost.json"
        );
        assert_eq!(
            token_filename(&urls(&["http://localhost:6550"])),
            "tokens-localhost.json"
        );
        assert_eq!(token_filename(&urls(&["not a url"])), "tokens.json");
        assert_eq!(token_filename(&urls(&[""])), "tokens.json");
    }

    #[test]
    fn enabled_reads_the_setting_then_the_variable() {
        let env = |v: &str| {
            BootstrapEnv::Map(Arc::new(HashMap::from([(
                "QUONFIG_DEV_CONTEXT".to_owned(),
                v.to_owned(),
            )])))
        };
        assert!(enabled(None, &BootstrapEnv::Map(Arc::default())));
        assert!(!enabled(None, &env("false")));
        assert!(enabled(None, &env("true")));
        assert!(enabled(None, &env("other")));
        assert!(enabled(Some(true), &env("false")));
        assert!(!enabled(Some(false), &env("true")));
    }
}

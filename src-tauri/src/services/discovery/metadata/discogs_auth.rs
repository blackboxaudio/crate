//! The credential every Discogs API request carries.
//!
//! Discogs stopped answering unauthenticated requests on 2026-12-01. Crate signs its requests as
//! its own registered Discogs application, so users don't need a Discogs account. The consumer
//! key and secret are baked in by `build.rs`, from `DISCOGS_CONSUMER_KEY` /
//! `DISCOGS_CONSUMER_SECRET` or the gitignored `src-tauri/discogs.config.json`.
//!
//! Anyone can extract them from a shipped binary. They only grant read access to public catalog
//! data, but if Discogs revokes them, imports stay broken until a release ships new ones.

use crate::error::{CrateError, Result};

/// Starts the error for a build without a credential, so the canary can tell a setup problem
/// from a real break. `ci.canary.yml` greps for it.
pub(super) const MISSING_CREDENTIAL: &str = "no Discogs credential in this build";

/// The `Authorization` header value for Discogs API requests.
pub(super) fn authorization() -> Result<String> {
    authorization_from(
        option_env!("DISCOGS_CONSUMER_KEY"),
        option_env!("DISCOGS_CONSUMER_SECRET"),
    )
}

fn authorization_from(key: Option<&str>, secret: Option<&str>) -> Result<String> {
    let present = |value: Option<&str>| {
        value
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string)
    };
    match (present(key), present(secret)) {
        (Some(key), Some(secret)) => Ok(format!("Discogs key={key}, secret={secret}")),
        _ => Err(CrateError::DiscogsAuth(format!(
            "{MISSING_CREDENTIAL} (see discogs.config.example.json)"
        ))),
    }
}

/// The error for a 401, which Discogs sends when it doesn't recognize the key and secret.
pub(super) fn rejected() -> CrateError {
    CrateError::DiscogsAuth("Discogs rejected this app's credential".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signs_with_key_and_secret() {
        assert_eq!(
            authorization_from(Some("k"), Some(" s\n")).unwrap(),
            "Discogs key=k, secret=s"
        );
    }

    #[test]
    fn reports_a_missing_or_blank_credential() {
        for (key, secret) in [
            (None, None),
            (Some("k"), None),
            (None, Some("s")),
            (Some("k"), Some("")),
        ] {
            let err = authorization_from(key, secret).unwrap_err();
            assert!(matches!(err, CrateError::DiscogsAuth(_)));
            assert!(err.to_string().contains(MISSING_CREDENTIAL));
        }
    }

    /// `shared/utils/discoveryErrors.ts` recognizes the error by this prefix.
    #[test]
    fn errors_keep_the_prefix_the_frontend_matches() {
        assert!(rejected().to_string().starts_with("Discogs access error:"));
    }
}

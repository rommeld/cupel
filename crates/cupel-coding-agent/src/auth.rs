//! OAuth credential storage in `~/.cupel/auth.json`.
//!
//! The subscription login counterpart to settings.rs, settings.json holds
//! API keys the user typed, auth.json holds tokens a login flow minted
//! (and rotates on refresh). An OAuth entry has `type` set to `oauth`,
//! `access` and `refresh` tokens, an `expires` timestamp in milliseconds,
//! and an `accountId`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use cupel_core::oauth::openai_codex::{self, OAuthCredential, OAuthError};

use crate::auth::document::{Document, StoredCredential};
use crate::auth::file::{Create, Directory, ReadMode};

mod document;
pub(crate) mod file;

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod mcp;

/// Refresh proactively when less than five minutes of validity remain.
/// Entering this margin does not invalidate the stored access token.
const REFRESH_MARGIN_MS: u64 = 5 * 60 * 1000;

/// `~/.cupel/auth.json`.
#[must_use]
pub fn auth_path(home: &Path) -> PathBuf {
    home.join("auth.json")
}

/// Parse the auth file. Missing = empty, malformed = an error the caller
/// surfaces (same tiers as load_settings because a credentials file
/// that stopped parsing deserves a visible failure, not silent logouts).
fn load_auth(home: Option<&Path>) -> BTreeMap<String, StoredCredential> {
    let Some(home) = home else {
        return BTreeMap::new();
    };
    match Directory::open(home, Create::Never).and_then(|directory| {
        directory.map_or_else(
            || Ok(Document::default()),
            |dir| dir.read(ReadMode::Provider),
        )
    }) {
        Ok(auth) => auth.into_providers(),
        Err(e) => {
            tracing::warn!("ignoring auth file: {e}");
            BTreeMap::new()
        }
    }
}

#[must_use]
pub fn stored_providers(home: Option<&Path>) -> BTreeSet<String> {
    load_auth(home).into_keys().collect()
}

/// The stored OAuth credential for one provider, if any.
#[must_use]
pub fn credential(home: Option<&Path>, provider: &str) -> Option<OAuthCredential> {
    // The closure pattern is irrefutable, Oauth is the only variant.
    load_auth(home)
        .remove(provider)
        .map(|StoredCredential::Oauth(credential)| credential)
}

/// Whether a login is stored. Used by `/provider` status lines and
/// startup model selection (never inspects token validity, an expired
/// access token still counts, the refresh token is what matters).
#[must_use]
pub fn has_credential(home: Option<&Path>, provider: &str) -> bool {
    credential(home, provider).is_some()
}

pub fn save_credential(
    home: Option<&Path>,
    provider: &str,
    credential: &OAuthCredential,
) -> Result<PathBuf, crate::settings::SaveError> {
    modify_auth(home, |auth| {
        auth.insert(
            provider.to_string(),
            StoredCredential::Oauth(credential.clone()),
        );
    })
}

/// Store a refreshed Codex pair only while auth.json still holds the pair it
/// replaces. A refresh that finishes after `/logout`, a new `/login` or
/// another session's refresh must never write an older login back.
/// Ok(false) = the stored login changed meanwhile, so nothing was stored.
fn save_refreshed_credential(
    home: Option<&Path>,
    replaced: &OAuthCredential,
    fresh: &OAuthCredential,
) -> Result<bool, crate::settings::SaveError> {
    let provider = cupel_core::types::Provider::OPENAI_CODEX;
    let mut saved = false;
    modify_auth(home, |auth| {
        if matches!(
            auth.get(provider),
            Some(StoredCredential::Oauth(current)) if current.refresh == replaced.refresh
        ) {
            auth.insert(provider.to_string(), StoredCredential::Oauth(fresh.clone()));
            saved = true;
        }
    })?;
    Ok(saved)
}

/// Remove a credential (logout). Ok(false) = nothing was stored.
pub fn delete_credential(
    home: Option<&Path>,
    provider: &str,
) -> Result<bool, crate::settings::SaveError> {
    let mut existed = false;
    modify_auth(home, |auth| {
        existed = auth.remove(provider).is_some();
    })?;
    Ok(existed)
}

fn modify_auth(
    home: Option<&Path>,
    change: impl FnOnce(&mut BTreeMap<String, StoredCredential>),
) -> Result<PathBuf, crate::settings::SaveError> {
    use crate::settings::SaveError;

    let home = home.ok_or(SaveError::NoHome)?;
    let Some(directory) = Directory::open(home, Create::IfMissing)? else {
        return Err(SaveError::NoHome);
    };
    let (update, mut auth) = directory.begin_update(ReadMode::Provider)?;
    change(auth.providers_mut());
    update.commit(&auth)?;
    Ok(auth_path(home))
}

/// The refresh decision, pure for tests, inside the margin (or past
/// expiry) means refresh now.
#[must_use]
pub fn needs_refresh(credential: &OAuthCredential, now_ms: u64) -> bool {
    now_ms + REFRESH_MARGIN_MS >= credential.expires
}

/// A request ready Codex access token, the stored one while it is fresh,
/// or a refreshed (and re persisted) one. A failed refresh still permits the
/// stored token until its actual expiry. `None` = not logged in, or refresh
/// failed with no valid access token left. The provider points at `/login`.
/// This runs on every request via the agent loop api_key hook, which keeps
/// week long sessions alive across token expiry.
pub async fn openai_codex_access_token(
    home: Option<&Path>,
    http: &reqwest::Client,
) -> Option<String> {
    let stored = credential(home, cupel_core::types::Provider::OPENAI_CODEX)?;
    if !needs_refresh(&stored, cupel_core::types::now_ms()) {
        return Some(stored.access);
    }
    let refreshed = openai_codex::refresh(http, &stored.refresh).await;
    token_after_refresh(home, stored, refreshed, cupel_core::types::now_ms())
}

/// Resolve the refresh result against the time *after* the request finished.
fn token_after_refresh(
    home: Option<&Path>,
    stored: OAuthCredential,
    refreshed: Result<OAuthCredential, OAuthError>,
    now_ms: u64,
) -> Option<String> {
    match refreshed {
        Ok(fresh) => {
            // Persist the rotated pair. A failed save is only a warning, the
            // fresh token serves this request, but the next one re reads the
            // file and refreshes again with the old refresh token, which the
            // server may already have rotated away. Then the stored token
            // serves until it expires, and /login is needed after that.
            match save_refreshed_credential(home, &stored, &fresh) {
                Ok(true) => {}
                Ok(false) => tracing::debug!(
                    "codex login changed during the refresh; keeping the stored one"
                ),
                Err(e) => tracing::warn!("could not persist refreshed codex credential: {e}"),
            }
            Some(fresh.access)
        }
        Err(e) => {
            // Another session may have rotated the
            // pair while this refresh was in flight. The server then rejects
            // the old refresh token, but the new pair is already on disk.
            if let Some(current) = credential(home, cupel_core::types::Provider::OPENAI_CODEX)
                && current.refresh != stored.refresh
                && current.expires > now_ms
            {
                return Some(current.access);
            }
            let still_valid = stored.expires > now_ms;
            tracing::warn!(
                error = %e,
                using_stored_token = still_valid,
                "codex token refresh failed; run /login openai-codex to log in again if needed"
            );
            still_valid.then_some(stored.access)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    pub(super) struct TestHome(PathBuf);

    #[cfg(unix)]
    impl TestHome {
        pub(super) fn new() -> Self {
            let name = format!("cupel-auth-{}", file::nonce().unwrap());
            let path = std::env::temp_dir().join(name);
            assert!(!path.exists(), "fixture would reuse an existing home");
            Self(path)
        }

        pub(super) fn path(&self) -> &Path {
            &self.0
        }
    }

    #[cfg(unix)]
    impl Drop for TestHome {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn temp_home(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("cupel-auth-{name}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    pub(super) fn credential_fixture(expires: u64) -> OAuthCredential {
        OAuthCredential {
            access: "access-1".to_string(),
            refresh: "refresh-1".to_string(),
            expires,
            account_id: "acc-1".to_string(),
        }
    }

    #[test]
    fn save_load_delete_round_trip() {
        let home = temp_home("round-trip");
        assert!(!has_credential(Some(&home), "openai-codex"), "empty start");

        let path = save_credential(Some(&home), "openai-codex", &credential_fixture(42)).unwrap();
        assert_eq!(path, home.join("auth.json"));
        let stored = credential(Some(&home), "openai-codex").expect("stored");
        assert_eq!(stored.access, "access-1");
        assert_eq!(stored.expires, 42);
        // Unknown provider and no home stay empty.
        assert!(credential(Some(&home), "anthropic").is_none());
        assert!(credential(None, "openai-codex").is_none());

        assert!(delete_credential(Some(&home), "openai-codex").unwrap());
        assert!(!has_credential(Some(&home), "openai-codex"));
        // Deleting again reports "was not there" instead of erroring.
        assert!(!delete_credential(Some(&home), "openai-codex").unwrap());
    }

    #[test]
    fn auth_json_uses_tagged_camel_case_credentials() {
        let home = temp_home("shape");
        save_credential(Some(&home), "openai-codex", &credential_fixture(7)).unwrap();
        let json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(home.join("auth.json")).unwrap())
                .unwrap();
        assert!(
            json.get("version").is_none(),
            "provider save must not upgrade the store"
        );
        let entry = &json["openai-codex"];
        // The stored credential uses a tagged enum and camelCase fields.
        assert_eq!(entry["type"], "oauth");
        assert_eq!(entry["access"], "access-1");
        assert_eq!(entry["accountId"], "acc-1");
        assert_eq!(entry["expires"], 7);
    }

    #[test]
    fn malformed_files_load_empty_but_refuse_saves() {
        let home = temp_home("malformed");
        std::fs::write(home.join("auth.json"), "{broken").unwrap();
        // Reading fails soft (a broken file must not crash startup)...
        assert!(load_auth(Some(&home)).is_empty());
        // ...but writing refuses to clobber the user's bytes.
        let err = save_credential(Some(&home), "openai-codex", &credential_fixture(1)).unwrap_err();
        assert!(
            matches!(err, crate::settings::SaveError::Malformed { .. }),
            "{err}"
        );
        assert_eq!(
            std::fs::read_to_string(home.join("auth.json")).unwrap(),
            "{broken"
        );
    }

    #[cfg(unix)]
    #[test]
    fn auth_json_is_owner_only_even_over_a_looser_file() {
        use std::os::unix::fs::PermissionsExt as _;
        let home = temp_home("perms");
        // Pre existing world readable file, the rename must tighten it.
        std::fs::write(home.join("auth.json"), "{}").unwrap();
        save_credential(Some(&home), "openai-codex", &credential_fixture(1)).unwrap();
        let mode = std::fs::metadata(home.join("auth.json"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "mode was {mode:o}");
    }

    proptest::proptest! {
        #![proptest_config(proptest::test_runner::Config::with_cases(8))]
        #[test]
        fn prop_refresh_fallback_respects_expiry_and_concurrent_logins(
            now in 1_000_000_u64..10_000_000_000_000, generation in 1_u32..100_000,
        ) {
            let dir = tempfile::tempdir().unwrap();
            let home = Some(dir.path());
            let provider = "openai-codex";
            let mut rotated = credential_fixture(now + 1);
            rotated.refresh = format!("rotated-{generation}");
            rotated.access = format!("new-access-{generation}");
            let failed = || Err(OAuthError::TokenStatus {operation: "refresh", status: 400, body: "invalid_grant".into()});
            for expires in [now - 1, now, now + 1, now + 300_000, now + 300_001] {
                let stored = credential_fixture(expires);
                assert_eq!(needs_refresh(&stored, now), expires.saturating_sub(now) <= 300_000);
                save_credential(home, provider, &stored).unwrap();
                assert_eq!(token_after_refresh(home, stored.clone(), failed(), now), (expires > now).then(|| stored.access.clone()));
                save_credential(home, provider, &rotated).unwrap();
                assert_eq!(token_after_refresh(home, stored.clone(), failed(), now).as_ref(), Some(&rotated.access));
                let late = credential_fixture(now + 7200);
                assert!(!save_refreshed_credential(home, &stored, &late).unwrap());
                assert_eq!(credential(home, provider).as_ref(), Some(&rotated));
                delete_credential(home, provider).unwrap();
                assert!(!save_refreshed_credential(home, &stored, &late).unwrap());
                assert_eq!(credential(home, provider), None);
            }
        }
    }

    #[test]
    fn refresh_decision_uses_the_five_minute_margin() {
        let now = 1_000_000_000;
        let margin = 5 * 60 * 1000;
        // Comfortably fresh, margin + 1ms of headroom.
        assert!(!needs_refresh(&credential_fixture(now + margin + 1), now));
        // Exactly on the line, inside it, and already expired.
        assert!(needs_refresh(&credential_fixture(now + margin), now));
        assert!(needs_refresh(&credential_fixture(now + 1), now));
        assert!(needs_refresh(&credential_fixture(now - 1), now));
    }

    #[tokio::test]
    async fn failed_refresh_uses_stored_tokens_only_before_actual_expiry() {
        let home = temp_home("failed-refresh");
        let now = 1_000_000_000;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let http = reqwest::Client::builder()
            .no_proxy()
            .timeout(std::time::Duration::from_secs(1))
            .build()
            .unwrap();

        for expires in [now + 60_000, now, now - 1] {
            let stored = credential_fixture(expires);
            assert!(needs_refresh(&stored, now));
            save_credential(Some(&home), "openai-codex", &stored).unwrap();
            let before = std::fs::read_to_string(auth_path(&home)).unwrap();
            let network_error = http
                .get(format!("http://{address}"))
                .send()
                .await
                .unwrap_err();
            for error in [
                OAuthError::TokenStatus {
                    operation: "refresh",
                    status: 400,
                    body: "invalid_grant".to_string(),
                },
                OAuthError::TokenStatus {
                    operation: "refresh",
                    status: 500,
                    body: "server error".to_string(),
                },
                OAuthError::Http(network_error),
            ] {
                let token = token_after_refresh(Some(&home), stored.clone(), Err(error), now);
                assert_eq!(token.as_deref(), (expires > now).then_some("access-1"));
                assert_eq!(std::fs::read_to_string(auth_path(&home)).unwrap(), before);
            }
        }
    }

    #[test]
    fn successful_refresh_returns_and_persists_the_rotated_pair() {
        let home = temp_home("successful-refresh");
        let now = 1_000_000_000;
        let stored = credential_fixture(now);
        save_credential(Some(&home), "openai-codex", &stored).unwrap();
        let fresh = OAuthCredential {
            access: "access-2".to_string(),
            refresh: "refresh-2".to_string(),
            expires: now + 60 * 60 * 1000,
            account_id: "acc-1".to_string(),
        };
        let token = token_after_refresh(Some(&home), stored, Ok(fresh.clone()), now);
        assert_eq!(token.as_deref(), Some("access-2"));
        assert_eq!(credential(Some(&home), "openai-codex"), Some(fresh));
    }

    #[test]
    fn a_refresh_never_writes_an_older_login_back() {
        let home = temp_home("refresh-after-logout");
        let now = 1_000_000_000;
        let stored = credential_fixture(now);
        let mut fresh = credential_fixture(now + 60 * 60 * 1000);
        fresh.access = "access-2".to_string();
        fresh.refresh = "refresh-2".to_string();

        // The user logs out while the refresh is in flight.
        save_credential(Some(&home), "openai-codex", &stored).unwrap();
        assert!(delete_credential(Some(&home), "openai-codex").unwrap());
        let token = token_after_refresh(Some(&home), stored.clone(), Ok(fresh.clone()), now);
        assert_eq!(
            token.as_deref(),
            Some("access-2"),
            "this request still runs"
        );
        assert!(
            credential(Some(&home), "openai-codex").is_none(),
            "no resurrection"
        );

        // A new /login replaced the pair meanwhile, it stays.
        let mut relogin = credential_fixture(now + 2 * 60 * 60 * 1000);
        relogin.refresh = "refresh-new-login".to_string();
        save_credential(Some(&home), "openai-codex", &relogin).unwrap();
        token_after_refresh(Some(&home), stored, Ok(fresh), now);
        assert_eq!(
            credential(Some(&home), "openai-codex").map(|c| c.refresh),
            Some("refresh-new-login".to_string())
        );
    }

    #[test]
    fn failed_refresh_adopts_a_pair_another_session_rotated() {
        let home = temp_home("rotated-elsewhere");
        let now = 1_000_000_000;
        // This session still holds refresh 1, which expired meanwhile...
        let stored = credential_fixture(now - 1);
        // ...while another session already saved the rotated pair.
        let mut rotated = credential_fixture(now + 60 * 60 * 1000);
        rotated.access = "access-2".to_string();
        rotated.refresh = "refresh-2".to_string();
        save_credential(Some(&home), "openai-codex", &rotated).unwrap();

        let rejected = || OAuthError::TokenStatus {
            operation: "refresh",
            status: 400,
            body: "refresh_token_reused".to_string(),
        };
        let token = token_after_refresh(Some(&home), stored.clone(), Err(rejected()), now);
        assert_eq!(token.as_deref(), Some("access-2"));

        // An expired pair on disk is no rescue, back to the stored rules.
        let mut stale = rotated.clone();
        stale.expires = now - 1;
        save_credential(Some(&home), "openai-codex", &stale).unwrap();
        assert_eq!(
            token_after_refresh(Some(&home), stored, Err(rejected()), now),
            None
        );
    }

    #[test]
    fn refreshed_token_serves_the_request_even_when_persistence_fails() {
        let home = temp_home("refresh-save-failure");
        // A hand edit while the refresh was in flight must not be overwritten.
        std::fs::write(auth_path(&home), "{broken").unwrap();
        let mut fresh = credential_fixture(2_000_000_000);
        fresh.access = "access-2".to_string();
        let token = token_after_refresh(
            Some(&home),
            credential_fixture(1_000_000_000),
            Ok(fresh),
            1_000_000_000,
        );
        assert_eq!(token.as_deref(), Some("access-2"));
        assert_eq!(
            std::fs::read_to_string(auth_path(&home)).unwrap(),
            "{broken"
        );
    }

    #[tokio::test]
    async fn access_token_returns_the_stored_token_while_fresh() {
        let home = temp_home("fresh-token");
        let far_future = cupel_core::types::now_ms() + 60 * 60 * 1000;
        save_credential(Some(&home), "openai-codex", &credential_fixture(far_future)).unwrap();
        // Fresh, no network is touched (a refresh would hit
        // auth.openai.com and fail in tests).
        let token = openai_codex_access_token(Some(&home), &reqwest::Client::new()).await;
        assert_eq!(token.as_deref(), Some("access-1"));
        // Not logged in, None, no panic.
        assert!(
            openai_codex_access_token(None, &reqwest::Client::new())
                .await
                .is_none()
        );
    }
}

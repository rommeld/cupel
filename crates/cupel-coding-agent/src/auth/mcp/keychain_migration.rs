use cupel_core::oauth::openai_codex::OAuthCredential;
use cupel_core::types::Provider;
use thiserror::Error;

use crate::auth::document::StoredCredential;
use crate::auth::file::{Directory, ReadMode};
use crate::auth::mcp::keychain::Keychain;
use crate::auth::mcp::{AuthError, Backend, Store};
use crate::settings::SaveError;

pub enum MigrationConsent {
    Confirmed,
    Declined,
}

#[derive(Debug, Error)]
pub enum MigrationError {
    #[error(transparent)]
    Legacy(#[from] SaveError),
    #[error(transparent)]
    Backend(#[from] AuthError),
    #[cfg(test)]
    #[error("cannot access the protected Codex Keychain item")]
    Keychain,
    #[error("the protected Codex Keychain item does not match the legacy credential")]
    Verification,
}

trait CodexItem {
    fn read(&self) -> Result<Option<OAuthCredential>, MigrationError>;
    fn insert(&mut self, credential: &OAuthCredential) -> Result<(), MigrationError>;
    fn remove(&mut self) -> Result<(), MigrationError>;
}

impl CodexItem for &Keychain {
    fn read(&self) -> Result<Option<OAuthCredential>, MigrationError> {
        Ok(Keychain::read(self, "provider", Provider::OPENAI_CODEX)?)
    }

    fn insert(&mut self, credential: &OAuthCredential) -> Result<(), MigrationError> {
        Ok(self.replace("provider", Provider::OPENAI_CODEX, Some(credential))?)
    }

    fn remove(&mut self) -> Result<(), MigrationError> {
        Ok(self.replace::<OAuthCredential>("provider", Provider::OPENAI_CODEX, None)?)
    }
}

impl Store<'_> {
    fn codex_keychain(&self) -> Result<&Keychain, MigrationError> {
        self.directory.require_private_home()?;
        match &self.backend {
            Backend::Keychain(keychain) => Ok(keychain),
            #[cfg(test)]
            Backend::File => Err(AuthError::KeychainRecord.into()),
        }
    }

    pub fn migrate_codex(&self, consent: MigrationConsent) -> Result<bool, MigrationError> {
        match consent {
            MigrationConsent::Declined => Ok(false),
            MigrationConsent::Confirmed => {
                migrate_after_confirmation(&self.directory, &mut self.codex_keychain()?)
            }
        }
    }

    pub fn migrated_codex(&self) -> Result<Option<OAuthCredential>, MigrationError> {
        CodexItem::read(&self.codex_keychain()?)
    }

    pub fn logout_migrated_codex(&self) -> Result<(), MigrationError> {
        sign_out(&self.directory, &mut self.codex_keychain()?)
    }
}

fn migrate_after_confirmation(
    directory: &Directory<'_>,
    item: &mut impl CodexItem,
) -> Result<bool, MigrationError> {
    let (update, mut document) = directory.begin_update(ReadMode::Provider)?;
    let providers = document.providers_mut();
    let Some(StoredCredential::Oauth(legacy)) = providers.get(Provider::OPENAI_CODEX) else {
        return Ok(false);
    };
    if item.read()?.is_none() {
        item.insert(legacy)?;
    }
    if item.read()?.as_ref() != Some(legacy) {
        return Err(MigrationError::Verification);
    }
    providers.remove(Provider::OPENAI_CODEX);
    update.commit(&document)?;
    Ok(true)
}

fn sign_out(directory: &Directory<'_>, item: &mut impl CodexItem) -> Result<(), MigrationError> {
    let (update, mut document) = directory.begin_update(ReadMode::Provider)?;
    if document
        .providers_mut()
        .remove(Provider::OPENAI_CODEX)
        .is_some()
    {
        update.commit(&document)?;
    }
    item.remove()
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use security_framework::os::macos::keychain::{CreateOptions, SecKeychain};

    use super::*;

    struct InterruptedReadback<'chain> {
        chain: &'chain Keychain,
        deny_next_readback: Cell<bool>,
    }

    impl CodexItem for InterruptedReadback<'_> {
        fn read(&self) -> Result<Option<OAuthCredential>, MigrationError> {
            if self.deny_next_readback.replace(false) {
                return Err(MigrationError::Keychain);
            }
            CodexItem::read(&self.chain)
        }

        fn insert(&mut self, credential: &OAuthCredential) -> Result<(), MigrationError> {
            self.chain.insert(credential)?;
            self.deny_next_readback.set(true);
            Ok(())
        }

        fn remove(&mut self) -> Result<(), MigrationError> {
            CodexItem::remove(&mut self.chain)
        }
    }

    #[test]
    fn disposable_keychain_recovers_after_interrupted_copy_without_restoring_logout() {
        let home = crate::auth::tests::TestHome::new();
        let home = home.path();
        let codex = crate::auth::tests::credential_fixture(101);
        let unrelated = crate::auth::tests::credential_fixture(203);
        crate::auth::save_credential(Some(home), "other", &unrelated).unwrap();
        let keychain_path = home.join("disposable.keychain-db");
        let chain = CreateOptions::new()
            .password(&crate::auth::file::nonce().unwrap())
            .create(&keychain_path)
            .unwrap();
        let keychain = Keychain::disposable(home, chain).unwrap();
        let store = Store::open_backend(home, Backend::Keychain(keychain)).unwrap();
        let mcp_binding = || {
            crate::auth::mcp::Binding::static_header(
                Provider::OPENAI_CODEX,
                "https://fixture.example/mcp",
                "test",
                crate::mcp::AuthMethod::Bearer,
            )
            .unwrap()
        };
        store
            .install(
                mcp_binding(),
                crate::auth::mcp::Grant::Static {
                    token: "synthetic-mcp".to_owned(),
                },
            )
            .unwrap();

        for logout in [false, true] {
            crate::auth::save_credential(Some(home), Provider::OPENAI_CODEX, &codex).unwrap();
            assert!(!store.migrate_codex(MigrationConsent::Declined).unwrap());
            assert!(store.migrated_codex().unwrap().is_none());
            let legacy_file = crate::auth::auth_path(home);
            let before = std::fs::read(&legacy_file).unwrap();
            let mut item = InterruptedReadback {
                chain: store.codex_keychain().unwrap(),
                deny_next_readback: Cell::new(false),
            };
            assert!(matches!(
                migrate_after_confirmation(&store.directory, &mut item),
                Err(MigrationError::Keychain)
            ));
            assert_eq!(std::fs::read(&legacy_file).unwrap(), before);
            assert_eq!(store.migrated_codex().unwrap().as_ref(), Some(&codex));
            assert_eq!(
                crate::auth::credential(Some(home), Provider::OPENAI_CODEX).as_ref(),
                Some(&codex)
            );

            if logout {
                store.logout_migrated_codex().unwrap();
                assert!(!store.migrate_codex(MigrationConsent::Confirmed).unwrap());
                assert!(store.migrated_codex().unwrap().is_none());
            } else {
                assert!(store.migrate_codex(MigrationConsent::Confirmed).unwrap());
                assert_eq!(store.migrated_codex().unwrap().as_ref(), Some(&codex));
                store.logout_migrated_codex().unwrap();
            }
            assert!(crate::auth::credential(Some(home), Provider::OPENAI_CODEX).is_none());
            assert_eq!(
                crate::auth::credential(Some(home), "other").as_ref(),
                Some(&unrelated)
            );
        }

        drop(store);
        let chain = SecKeychain::open(keychain_path).unwrap();
        let keychain = Keychain::disposable(home, chain).unwrap();
        let reopened = Store::open_backend(home, Backend::Keychain(keychain)).unwrap();
        assert!(
            matches!(reopened.load(&mcp_binding()).unwrap().grant, crate::auth::mcp::Grant::Static { token } if token == "synthetic-mcp")
        );
        let file = std::fs::read(crate::auth::auth_path(home)).unwrap();
        assert!(
            !file
                .windows(b"synthetic-mcp".len())
                .any(|part| part == b"synthetic-mcp")
        );
    }
}

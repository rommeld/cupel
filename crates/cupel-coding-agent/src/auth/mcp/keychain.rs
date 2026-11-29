use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use security_framework::base::Error as SecurityError;
#[cfg(test)]
use security_framework::item::{ItemClass, ItemSearchOptions};
#[cfg(test)]
use security_framework::os::macos::keychain::SecKeychain;
use security_framework::passwords::{self, PasswordOptions};
use serde::Serialize;
use serde::de::DeserializeOwned;
use sha2::{Digest as _, Sha256};

use crate::auth::mcp::AuthError;
use crate::workspace_execution::ProtectedCredentials;

const ITEM_NOT_FOUND: i32 = -25300;

pub(super) struct Keychain {
    destination: Destination,
    home_id: String,
}

enum Destination {
    Protected(String),
    #[cfg(test)]
    Disposable(SecKeychain),
}

impl Keychain {
    pub(super) fn protected(
        home: &Path,
        protection: &ProtectedCredentials,
    ) -> Result<Self, AuthError> {
        let group = protection.keychain_access_group();
        if group.is_empty() {
            return Err(AuthError::KeychainRecord);
        }
        Self::new(home, Destination::Protected(group.to_owned()))
    }

    #[cfg(test)]
    pub(super) fn disposable(home: &Path, chain: SecKeychain) -> Result<Self, AuthError> {
        Self::new(home, Destination::Disposable(chain))
    }

    fn new(home: &Path, destination: Destination) -> Result<Self, AuthError> {
        let canonical = home
            .canonicalize()
            .map_err(|error| crate::settings::SaveError::Io {
                path: home.to_path_buf(),
                reason: error.to_string(),
            })?;
        let home_id = URL_SAFE_NO_PAD.encode(Sha256::digest(canonical.as_os_str().as_bytes()));
        Ok(Self {
            destination,
            home_id,
        })
    }

    pub(super) fn read<T>(&self, namespace: &str, id: &str) -> Result<Option<T>, AuthError>
    where
        T: DeserializeOwned,
    {
        let service = self.service(namespace);
        let bytes = match &self.destination {
            Destination::Protected(group) => {
                passwords::generic_password(options(group, &service, id))
            }
            #[cfg(test)]
            Destination::Disposable(chain) => chain
                .find_generic_password(&service, id)
                .map(|(entry, _)| entry.as_ref().to_vec()),
        };
        let Some(bytes) = if_present(bytes)? else {
            return Ok(None);
        };
        let record = serde_json::from_slice(&bytes).map_err(|_json| AuthError::KeychainRecord)?;
        Ok(Some(record))
    }

    pub(super) fn replace<T>(
        &self,
        namespace: &str,
        id: &str,
        record: Option<&T>,
    ) -> Result<(), AuthError>
    where
        T: Serialize,
    {
        let service = self.service(namespace);
        let Some(record) = record else {
            let removed = match &self.destination {
                Destination::Protected(group) => {
                    passwords::delete_generic_password_options(options(group, &service, id))
                }
                #[cfg(test)]
                Destination::Disposable(chain) => ItemSearchOptions::new()
                    .keychains(std::slice::from_ref(chain))
                    .class(ItemClass::generic_password())
                    .service(&service)
                    .account(id)
                    .delete(),
            };
            if_present(removed)?;
            return Ok(());
        };
        let bytes = serde_json::to_vec(record).map_err(|_json| AuthError::KeychainRecord)?;
        match &self.destination {
            Destination::Protected(group) => {
                passwords::set_generic_password_options(&bytes, options(group, &service, id))
                    .map_err(AuthError::Keychain)
            }
            #[cfg(test)]
            Destination::Disposable(chain) => {
                if let Some((_, mut entry)) = if_present(chain.find_generic_password(&service, id))?
                {
                    entry.set_password(&bytes).map_err(AuthError::Keychain)
                } else {
                    chain
                        .add_generic_password(&service, id, &bytes)
                        .map_err(AuthError::Keychain)
                }
            }
        }
    }

    fn service(&self, namespace: &str) -> String {
        format!("dev.cupel.credentials.v1.{namespace}.{}", self.home_id)
    }
}

fn options(group: &str, service: &str, account: &str) -> PasswordOptions {
    let mut options = PasswordOptions::new_generic_password(service, account);
    options.use_protected_keychain();
    options.set_access_group(group);
    options.set_access_synchronized(Some(false));
    options
}

fn if_present<T>(result: Result<T, SecurityError>) -> Result<Option<T>, AuthError> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.code() == ITEM_NOT_FOUND => Ok(None),
        Err(error) => Err(AuthError::Keychain(error)),
    }
}

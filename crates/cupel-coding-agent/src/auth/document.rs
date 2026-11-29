use std::collections::{BTreeMap, BTreeSet};

use cupel_core::oauth::openai_codex::OAuthCredential;
use serde::{Deserialize, Serialize};

const VERSION: u32 = 1;

#[derive(PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum StoredCredential {
    Oauth(OAuthCredential),
}

#[derive(PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Binding {
    pub registration: String,
    pub endpoint: String,
    pub profile: String,
    pub method: Method,
}

#[derive(PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Method {
    OAuth { issuer: String, client_id: String },
    Bearer,
    XApiKey,
    AuthorizationApiKey,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Grant {
    Static { token: String },
    OAuth(OAuthGrant),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OAuthGrant {
    pub access: String,
    pub refresh: Option<String>,
    pub expires_ms: Option<u64>,
    pub scopes: BTreeSet<String>,
    pub client_secret: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Record {
    pub binding: Binding,
    pub generation: String,
    pub grant: Grant,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Versioned {
    version: u32,
    providers: BTreeMap<String, StoredCredential>,
    mcp: BTreeMap<String, Record>,
}

#[cfg(any(test, target_os = "linux"))]
impl Versioned {
    pub(super) fn mcp_mut(&mut self) -> &mut BTreeMap<String, Record> {
        &mut self.mcp
    }
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
pub(super) enum Document {
    Versioned(Versioned),
    Legacy(BTreeMap<String, StoredCredential>),
}

impl Default for Document {
    fn default() -> Self {
        Self::Legacy(BTreeMap::new())
    }
}

impl Document {
    pub(super) fn into_providers(self) -> BTreeMap<String, StoredCredential> {
        match self {
            Self::Versioned(doc) => doc.providers,
            Self::Legacy(providers) => providers,
        }
    }

    pub(super) fn providers_mut(&mut self) -> &mut BTreeMap<String, StoredCredential> {
        match self {
            Self::Versioned(doc) => &mut doc.providers,
            Self::Legacy(providers) => providers,
        }
    }

    pub(super) fn unsupported_version(&self) -> Option<u32> {
        match self {
            Self::Versioned(doc) if doc.version != VERSION => Some(doc.version),
            Self::Versioned(_) | Self::Legacy(_) => None,
        }
    }

    #[cfg(any(test, target_os = "linux"))]
    pub(super) fn into_versioned(self) -> Versioned {
        match self {
            Self::Versioned(doc) => doc,
            Self::Legacy(providers) => Versioned {
                version: VERSION,
                providers,
                mcp: BTreeMap::new(),
            },
        }
    }
}

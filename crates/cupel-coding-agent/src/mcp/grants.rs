use std::collections::BTreeMap;
use std::path::Path;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use thiserror::Error;

use crate::auth::file::{self, Create, Directory};
use crate::mcp::{PluginConfig, Server};
use crate::settings::SaveError;

const FILE: &str = "mcp-write-grants-v1.json";
const LOCK: &str = "mcp-write-grants.lock";

#[derive(Clone, Deserialize, Serialize)]
pub struct WriteGrant {
    id: String,
    project: String,
    registration: String,
    endpoint: String,
    tool: String,
}

impl WriteGrant {
    #[must_use]
    pub fn target(&self) -> (&str, &str, &str) {
        (&self.registration, &self.endpoint, &self.tool)
    }
}

#[derive(Serialize)]
pub(super) enum GrantAccount<'a> {
    Anonymous,
    Authenticated(&'a str),
}

#[derive(Debug, Error)]
pub enum WriteGrantError {
    #[error("remembered approvals need a private Cupel home outside this project")]
    Unavailable,
    #[error("could not generate an MCP write grant ID")]
    Random,
    #[error("could not lock the MCP write grant store: {0}")]
    Lock(#[source] std::io::Error),
    #[error(transparent)]
    Storage(#[from] SaveError),
}

#[derive(Clone, Copy)]
pub(super) struct Store<'a> {
    home: &'a Path,
    project: &'a str,
}

type Records = BTreeMap<String, WriteGrant>;

impl<'a> Store<'a> {
    pub(super) fn for_project(config: &'a PluginConfig) -> Result<Self, WriteGrantError> {
        Ok(Self {
            home: config.home.as_deref().ok_or(WriteGrantError::Unavailable)?,
            project: config
                .project
                .to_str()
                .ok_or(WriteGrantError::Unavailable)?,
        })
    }

    fn open(self) -> Result<Directory<'a>, WriteGrantError> {
        let project = Path::new(self.project);
        let home = self
            .home
            .canonicalize()
            .map_err(|_unresolved| WriteGrantError::Unavailable)?;
        if project.canonicalize().ok().as_deref() != Some(project) || home.starts_with(project) {
            return Err(WriteGrantError::Unavailable);
        }
        let directory =
            Directory::open(self.home, Create::Never)?.ok_or(WriteGrantError::Unavailable)?;
        directory.require_private_home()?;
        Ok(directory)
    }

    fn records(self) -> Result<Records, WriteGrantError> {
        Ok(self.open()?.read_private_json(FILE)?)
    }

    fn edit<T>(self, update: impl FnOnce(&mut Records) -> T) -> Result<T, WriteGrantError> {
        let directory = self.open()?;
        let lock = directory.lock_file(LOCK)?;
        lock.lock().map_err(WriteGrantError::Lock)?;
        let mut records = directory.read_private_json(FILE)?;
        let result = update(&mut records);
        directory.replace_json(FILE, &records)?;
        Ok(result)
    }

    pub(super) fn key(
        self,
        id: &str,
        server: &Server,
        account: GrantAccount<'_>,
        definition: &str,
    ) -> Option<String> {
        let oauth = server.oauth.as_ref().map(|settings| {
            json!([
                settings.issuer,
                settings.client_id,
                settings.client_secret.as_ref().map(|secret| &secret.0),
                settings.scopes
            ])
        });
        Some(fingerprint(json!([
            self.project,
            id,
            server.url()?.as_str(),
            server.auth().as_str(),
            server.binding_revision,
            server.all_tools,
            server.tls_ca_pem,
            oauth,
            account,
            definition,
        ])))
    }

    pub(super) fn current(self, key: &str) -> Result<Option<String>, WriteGrantError> {
        Ok(self.records()?.remove(key).map(|grant| grant.id))
    }

    pub(super) fn save(
        self,
        key: &str,
        registration: &str,
        endpoint: &str,
        tool: &str,
    ) -> Result<String, WriteGrantError> {
        let id = file::nonce().map_err(|_random| WriteGrantError::Random)?;
        let grant = WriteGrant {
            id: id.clone(),
            project: self.project.to_owned(),
            registration: registration.to_owned(),
            endpoint: endpoint.to_owned(),
            tool: tool.to_owned(),
        };
        self.edit(|records| records.insert(key.to_owned(), grant))?;
        Ok(id)
    }

    pub(super) fn list(self) -> Result<Vec<WriteGrant>, WriteGrantError> {
        let mut grants: Vec<_> = self
            .records()?
            .into_values()
            .filter(|grant| grant.project == self.project)
            .collect();
        grants.sort_by(|a, b| a.target().cmp(&b.target()));
        grants.dedup_by(|a, b| a.target() == b.target());
        Ok(grants)
    }

    pub(super) fn revoke(self, grant: &WriteGrant) -> Result<(), WriteGrantError> {
        if grant.project != self.project {
            return Ok(());
        }
        self.edit(|records| {
            records.retain(|_, current| {
                current.project != self.project || current.target() != grant.target()
            });
        })
    }
}

pub(super) fn fingerprint(mut value: Value) -> String {
    value.sort_all_objects();
    URL_SAFE_NO_PAD.encode(Sha256::digest(value.to_string()))
}

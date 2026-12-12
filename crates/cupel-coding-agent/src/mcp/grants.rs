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

#[derive(Clone, Copy)]
pub(super) enum Kind {
    Read,
    Write,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Grant {
    id: String,
    project: String,
    registration: String,
    endpoint: String,
    tool: String,
}

impl Grant {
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
pub enum GrantError {
    #[error("remembered approvals need a private Cupel home outside this project")]
    Unavailable,
    #[error("could not generate an MCP grant ID")]
    Random,
    #[error("could not lock the MCP grant store: {0}")]
    Lock(#[source] std::io::Error),
    #[error(transparent)]
    Storage(#[from] SaveError),
}

#[derive(Clone, Copy)]
pub(super) struct Store<'a> {
    home: &'a Path,
    project: &'a str,
    file: &'static str,
    lock: &'static str,
}

pub(super) type Records = BTreeMap<String, Grant>;

impl<'a> Store<'a> {
    pub(super) fn for_project(config: &'a PluginConfig, kind: Kind) -> Result<Self, GrantError> {
        let (file, lock) = match kind {
            Kind::Read => ("mcp-read-grants-v1.json", "mcp-read-grants.lock"),
            Kind::Write => ("mcp-write-grants-v1.json", "mcp-write-grants.lock"),
        };
        Ok(Self {
            home: config.home.as_deref().ok_or(GrantError::Unavailable)?,
            project: config.project.to_str().ok_or(GrantError::Unavailable)?,
            file,
            lock,
        })
    }

    fn open(self) -> Result<Directory<'a>, GrantError> {
        let project = Path::new(self.project);
        let home = self
            .home
            .canonicalize()
            .map_err(|_unresolved| GrantError::Unavailable)?;
        if project.canonicalize().ok().as_deref() != Some(project) || home.starts_with(project) {
            return Err(GrantError::Unavailable);
        }
        let directory =
            Directory::open(self.home, Create::Never)?.ok_or(GrantError::Unavailable)?;
        directory.require_private_home()?;
        Ok(directory)
    }

    pub(super) fn records(self) -> Result<Records, GrantError> {
        Ok(self.open()?.read_private_json(self.file)?)
    }

    fn edit<T>(self, update: impl FnOnce(&mut Records) -> T) -> Result<T, GrantError> {
        let directory = self.open()?;
        let lock = directory.lock_file(self.lock)?;
        lock.lock().map_err(GrantError::Lock)?;
        let mut records = directory.read_private_json(self.file)?;
        let result = update(&mut records);
        directory.replace_json(self.file, &records)?;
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

    pub(super) fn current(self, key: &str) -> Result<Option<String>, GrantError> {
        Ok(self.records()?.remove(key).map(|grant| grant.id))
    }

    pub(super) fn save(
        self,
        key: &str,
        registration: &str,
        endpoint: &str,
        tool: &str,
    ) -> Result<String, GrantError> {
        let id = file::nonce().map_err(|_random| GrantError::Random)?;
        let grant = Grant {
            id: id.clone(),
            project: self.project.to_owned(),
            registration: registration.to_owned(),
            endpoint: endpoint.to_owned(),
            tool: tool.to_owned(),
        };
        self.edit(|records| records.insert(key.to_owned(), grant))?;
        Ok(id)
    }

    pub(super) fn list(self) -> Result<Vec<Grant>, GrantError> {
        let mut grants: Vec<_> = self
            .records()?
            .into_values()
            .filter(|grant| grant.project == self.project)
            .collect();
        grants.sort_by(|a, b| a.target().cmp(&b.target()));
        grants.dedup_by(|a, b| a.target() == b.target());
        Ok(grants)
    }

    pub(super) fn revoke(self, grant: &Grant) -> Result<(), GrantError> {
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

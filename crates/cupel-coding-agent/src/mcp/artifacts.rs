use std::collections::VecDeque;
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde_json::Value;
use thiserror::Error;
use tokio::io::AsyncWriteExt as _;

use crate::mcp::skills::MAX_SKILL_BYTES;
use crate::mcp::worker::RunError;

const MAX_ARTIFACTS: usize = 8;
const MAX_ARTIFACT_BYTES: usize = 256 * 1024;

struct Artifact {
    id: String,
    payload: Arc<[u8]>,
}

#[derive(Default)]
pub(crate) struct ArtifactStore(Mutex<VecDeque<Artifact>>);

#[derive(Debug, Error)]
pub enum ArtifactExportError {
    #[error("MCP artifact is missing or expired in this session")]
    Missing,
    #[error("cannot access this session's MCP artifacts")]
    Unavailable,
    #[error("cannot export MCP artifact: {0}")]
    Write(#[from] io::Error),
}

impl ArtifactStore {
    pub(super) fn insert(&self, kind: &str, block: &Value) -> Result<String, RunError> {
        let payload = match kind {
            "audio" => decode_data(block)?,
            "resource" | "resource_link" => block.to_string().into_bytes(),
            _ => return Err(RunError::MalformedResult),
        };
        if payload.len() > MAX_ARTIFACT_BYTES {
            return Err(RunError::ResultLimit);
        }
        self.insert_bytes(payload)
    }

    pub(super) fn insert_skill_file(&self, payload: Vec<u8>) -> Result<String, RunError> {
        self.insert_bytes(payload)
    }

    fn insert_bytes(&self, payload: Vec<u8>) -> Result<String, RunError> {
        if payload.len() > MAX_SKILL_BYTES {
            return Err(RunError::ResultLimit);
        }
        let (Ok(first), Ok(second)) = (getrandom::u64(), getrandom::u64()) else {
            return Err(RunError::ArtifactUnavailable);
        };
        let id = format!("mcp-{first:016x}{second:016x}");
        let Ok(mut artifacts) = self.0.lock() else {
            return Err(RunError::ArtifactUnavailable);
        };
        if artifacts.iter().any(|artifact| artifact.id == id) {
            return Err(RunError::ArtifactUnavailable);
        }
        let mut retained: usize = artifacts.iter().map(|item| item.payload.len()).sum();
        while artifacts.len() >= MAX_ARTIFACTS || retained + payload.len() > MAX_SKILL_BYTES {
            let removed = artifacts.pop_front().ok_or(RunError::ResultLimit)?;
            retained -= removed.payload.len();
        }
        artifacts.push_back(Artifact {
            id: id.clone(),
            payload: payload.into(),
        });
        Ok(id)
    }

    pub(crate) async fn export(&self, id: &str, path: &Path) -> Result<(), ArtifactExportError> {
        let payload = {
            let Ok(artifacts) = self.0.lock() else {
                return Err(ArtifactExportError::Unavailable);
            };
            let artifact = artifacts
                .iter()
                .find(|artifact| artifact.id == id)
                .ok_or(ArtifactExportError::Missing)?;
            Arc::clone(&artifact.payload)
        };
        let mut options = tokio::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options.open(path).await?;
        file.write_all(&payload).await?;
        file.flush().await?;
        Ok(())
    }
}

pub(super) fn decode_data(block: &Value) -> Result<Vec<u8>, RunError> {
    let data = block["data"].as_str().ok_or(RunError::MalformedResult)?;
    STANDARD
        .decode(data)
        .map_err(|_error| RunError::MalformedResult)
}

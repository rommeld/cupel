use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Display;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};
use thiserror::Error;
use tokio::time;
use tokio::time::Instant;

use cupel_agent::AgentMessage;
use cupel_core::types::Message;

use crate::mcp::http::{Connection, DiscoveryError};
use crate::skills;

const MAX_CATALOG_BYTES: usize = 2 * 1024 * 1024;
const MAX_PAGES: usize = 8;
const MAX_LISTED_ENTRIES: usize = 256;
const MAX_HELD_ENTRIES: usize = MAX_LISTED_ENTRIES + 32;
const MAX_FILES: usize = 512;
pub(super) const MAX_SKILL_BYTES: usize = 16 * 1024 * 1024;
const MAX_URI_BYTES: usize = 2048;
pub(super) const MAX_TEXT_BYTES: usize = 64 * 1024;
pub(super) const RESULT_ORIGIN: &str = "mcpSkillOrigin";

#[derive(Default)]
pub(crate) struct SkillPolicy(OnceLock<String>);

impl SkillPolicy {
    pub(crate) fn active(&self) -> bool {
        self.0.get().is_some()
    }

    pub(super) fn permits_origin(&self, server: &str) -> bool {
        self.0.get().is_none_or(|active| active == server)
    }

    pub(super) fn activate(&self, server: &str) -> Result<(), SkillError> {
        let active = self.0.get_or_init(|| server.to_owned());
        if active != server {
            return Err(SkillError::Origin);
        }
        Ok(())
    }
}

pub(crate) fn is_remote_skill_result(message: &AgentMessage) -> bool {
    matches!(message, AgentMessage::Llm(Message::ToolResult(result))
        if result.details.as_ref().is_some_and(|details|
            (result.tool_name == "mcp" && details.get(RESULT_ORIGIN).is_some())
                || (result.tool_name == "code" && details["remoteCodeSkill"] == true)))
}

#[derive(Debug, Error)]
pub(super) enum SkillError {
    #[error("invalid MCP skill entry or resource URI")]
    InvalidEntry,
    #[error("dynamic MCP skills are unsupported because they have no stable manifest")]
    Dynamic,
    #[error("MCP skill manifest exceeds 512 files or 16 MiB")]
    ManifestLimit,
    #[error("MCP skill activation requires a trusted approval UI")]
    ApprovalUnavailable,
    #[error("MCP SKILL.md declares {size} bytes, exceeding the {} KiB model context limit", MAX_TEXT_BYTES / 1024)]
    ContextLimit { size: usize },
    #[error("MCP skill file is missing from the held manifest")]
    NotInManifest,
    #[error("MCP skill resource did not match the requested URI, byte length, or SHA-256 digest")]
    ResourceMismatch,
    #[error("MCP skill frontmatter does not match the entry")]
    Frontmatter,
    #[error("cross-origin skill reads are blocked after remote skill activation")]
    Origin,
    #[error("MCP skill I/O timed out")]
    Timeout,
    #[error("operation aborted")]
    Cancelled,
    #[error(transparent)]
    Protocol(#[from] DiscoveryError),
}

impl SkillError {
    pub(super) fn invalidates_entry(&self) -> bool {
        matches!(
            self,
            Self::ResourceMismatch
                | Self::Frontmatter
                | Self::NotInManifest
                | Self::Protocol(
                    DiscoveryError::Rpc(-32602)
                        | DiscoveryError::ReplyLimit
                        | DiscoveryError::InvalidReply
                )
        )
    }
}

#[derive(Deserialize)]
pub(super) struct Resource {
    uri: String,
    size: usize,
    digest: String,
}

pub(super) struct SkillEntry {
    uri: String,
    frontmatter: Map<String, Value>,
    files: BTreeMap<String, Resource>,
}

#[derive(Deserialize)]
struct WireEntry {
    uri: String,
    frontmatter: Map<String, Value>,
    resources: Value,
}

impl SkillEntry {
    fn from_value(value: Value) -> Result<Self, SkillError> {
        let entry: WireEntry =
            serde_json::from_value(value).map_err(|_error| SkillError::InvalidEntry)?;
        let name = entry.frontmatter.get("name").and_then(Value::as_str);
        let root = skill_root(&entry.uri).ok_or(SkillError::InvalidEntry)?;
        let root_name = root.rsplit('/').next().and_then(decoded_segment);
        if name != root_name.as_deref()
            || !name.is_some_and(valid_name)
            || entry
                .frontmatter
                .get("description")
                .and_then(Value::as_str)
                .is_none_or(|s| s.trim().is_empty())
        {
            return Err(SkillError::InvalidEntry);
        }
        if entry.resources == "dynamic" {
            return Err(SkillError::Dynamic);
        }
        let resources: Vec<Resource> =
            serde_json::from_value(entry.resources).map_err(|_error| SkillError::InvalidEntry)?;
        if resources.len() > MAX_FILES {
            return Err(SkillError::ManifestLimit);
        }
        let prefix = format!("{root}/");
        let mut remaining = MAX_SKILL_BYTES;
        let mut files = BTreeMap::new();
        for resource in resources {
            remaining = remaining
                .checked_sub(resource.size)
                .ok_or(SkillError::ManifestLimit)?;
            if resource.uri.len() > MAX_URI_BYTES
                || !resource.uri.strip_prefix(&prefix).is_some_and(valid_path)
                || !valid_digest(&resource.digest)
                || files.insert(resource.uri.clone(), resource).is_some()
            {
                return Err(SkillError::InvalidEntry);
            }
        }
        if !files.contains_key(&entry.uri) {
            return Err(SkillError::InvalidEntry);
        }
        Ok(Self {
            uri: entry.uri,
            frontmatter: entry.frontmatter,
            files,
        })
    }

    pub(super) fn name(&self) -> &str {
        self.frontmatter["name"].as_str().unwrap_or_default()
    }

    pub(super) fn uri(&self) -> &str {
        &self.uri
    }

    pub(super) fn description(&self) -> String {
        label(
            self.frontmatter["description"].as_str().unwrap_or_default(),
            192,
        )
    }

    pub(super) fn check_activation_size(&self) -> Result<(), SkillError> {
        let size = self.resource(&self.uri)?.size;
        if size > MAX_TEXT_BYTES {
            return Err(SkillError::ContextLimit { size });
        }
        Ok(())
    }

    pub(super) fn verify_frontmatter(&self, bytes: &[u8]) -> Result<(), SkillError> {
        let parsed = skills::frontmatter(bytes).map_err(|_error| SkillError::Frontmatter)?;
        let declared =
            yaml_serde::to_value(&self.frontmatter).map_err(|_error| SkillError::Frontmatter)?;
        if parsed != declared {
            return Err(SkillError::Frontmatter);
        }
        Ok(())
    }

    pub(super) fn resource_uri(&self, path: &str) -> Result<String, SkillError> {
        let path = path.strip_prefix("./").unwrap_or(path);
        if path.len() > MAX_URI_BYTES || !valid_path(path) {
            return Err(SkillError::InvalidEntry);
        }
        let root = skill_root(&self.uri).ok_or(SkillError::InvalidEntry)?;
        Ok(format!("{root}/{path}"))
    }

    pub(super) fn resource(&self, uri: &str) -> Result<&Resource, SkillError> {
        self.files.get(uri).ok_or(SkillError::NotInManifest)
    }
}

pub(super) fn label(input: &str, limit: usize) -> String {
    input
        .chars()
        .take(limit)
        .filter(|ch| {
            !matches!(ch,
        '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        .map(|ch| {
            if ch.is_control() || ch.is_whitespace() {
                ' '
            } else {
                ch
            }
        })
        .collect::<String>()
        .trim()
        .to_owned()
}

fn valid_name(name: &str) -> bool {
    (1..=64).contains(&name.chars().count())
        && !name.starts_with('-')
        && !name.ends_with('-')
        && !name.contains("--")
        && name
            .chars()
            .all(|ch| ch == '-' || (ch.is_alphanumeric() && !ch.is_uppercase()))
}

pub(super) fn skill_root(uri: &str) -> Option<&str> {
    if uri.len() > MAX_URI_BYTES {
        return None;
    }
    let root = uri.strip_suffix("/SKILL.md")?;
    let (scheme, path) = root.split_once("://")?;
    let mut scheme = scheme.bytes();
    if !scheme.next().is_some_and(|ch| ch.is_ascii_alphabetic())
        || !scheme.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'+' | b'-' | b'.'))
        || !valid_path(path)
        || path
            .split('/')
            .next()
            .and_then(decoded_segment)
            .is_some_and(|authority| authority.contains('@'))
    {
        return None;
    }
    Some(root)
}

fn valid_path(path: &str) -> bool {
    path.split('/')
        .all(|segment| decoded_segment(segment).is_some())
}

fn decoded_segment(segment: &str) -> Option<std::borrow::Cow<'_, str>> {
    let mut bytes = segment.bytes();
    while let Some(ch) = bytes.next() {
        if ch == b'%' {
            if !(0..2).all(|_| bytes.next().is_some_and(|ch| ch.is_ascii_hexdigit())) {
                return None;
            }
        } else if !(ch.is_ascii_alphanumeric() || b"-._~!$&'()*+,;=:@".contains(&ch)) {
            return None;
        }
    }
    let decoded = percent_encoding::percent_decode_str(segment)
        .decode_utf8()
        .ok()?;
    if matches!(decoded.as_ref(), "" | "." | "..")
        || decoded.contains(['/', '\\', '%', '?', '#'])
        || decoded.chars().any(char::is_control)
    {
        return None;
    }
    Some(decoded)
}

fn valid_digest(digest: &str) -> bool {
    digest.strip_prefix("sha256:").is_some_and(|hex| {
        hex.len() == 64
            && hex
                .bytes()
                .all(|ch| matches!(ch, b'0'..=b'9' | b'a'..=b'f'))
    })
}

#[derive(Default)]
pub(super) struct SkillCatalog {
    entries: BTreeMap<String, HeldSkill>,
    cache: Option<CachedFile>,
}

#[derive(Default)]
struct HeldSkill {
    latest: Option<Arc<SkillEntry>>,
    // Keep the manifest of instructions still in context, even after revocation.
    activated: Option<Arc<SkillEntry>>,
}

struct CachedFile {
    uri: String,
    digest: String,
    bytes: Vec<u8>,
    expires: Instant,
}

impl SkillCatalog {
    pub(super) async fn list(connection: &Connection, deadline: Instant) -> (Self, Option<String>) {
        let mut catalog = Self::default();
        let mut warning = None;
        let mut remaining_bytes = MAX_CATALOG_BYTES;
        let mut remaining_entries = MAX_LISTED_ENTRIES;
        let mut params = json!({});
        let mut cursors = BTreeSet::new();
        let mut duplicates = BTreeSet::new();
        for _ in 0..MAX_PAGES {
            if Instant::now() >= deadline {
                return catalog.partial("discovery timed out");
            }
            let page = connection.skill_request("skills/list", params, remaining_bytes);
            let mut result = match time::timeout_at(deadline, page).await {
                Ok(Ok(result)) => result,
                Ok(Err(error)) => return catalog.partial(error),
                Err(_) => return catalog.partial("discovery timed out"),
            };
            let Some(bytes_left) = remaining_bytes.checked_sub(result.to_string().len()) else {
                return catalog.partial("byte limit reached");
            };
            remaining_bytes = bytes_left;
            let next_cursor = match result.get_mut("nextCursor").map(Value::take) {
                Some(Value::String(cursor)) if !cursor.is_empty() && cursor.len() <= 1024 => {
                    if !cursors.insert(cursor.clone()) {
                        return catalog.partial("server repeated a pagination cursor");
                    }
                    Some(cursor)
                }
                Some(_) => return catalog.partial("invalid pagination cursor"),
                None => None,
            };
            let Value::Array(entries) = result["skills"].take() else {
                return catalog.partial(DiscoveryError::InvalidReply);
            };
            let page_overflow = entries.len() > remaining_entries;
            let accepted = entries.len().min(remaining_entries);
            remaining_entries -= accepted;
            for value in entries.into_iter().take(accepted) {
                match SkillEntry::from_value(value) {
                    Ok(entry) if !duplicates.contains(&entry.uri) => {
                        let uri = entry.uri.clone();
                        if catalog.entries.remove(&uri).is_some() {
                            duplicates.insert(uri);
                            warning = Some("ambiguous MCP skill URI skipped".to_owned());
                        } else {
                            catalog.insert(entry);
                        }
                    }
                    Ok(_) => {}
                    Err(error) => warning = Some(error.to_string()),
                }
            }
            if page_overflow || (remaining_entries == 0 && next_cursor.is_some()) {
                return catalog.partial("entry limit reached");
            }
            let Some(cursor) = next_cursor else {
                return (catalog, warning);
            };
            if remaining_bytes == 0 {
                return catalog.partial("byte limit reached");
            }
            params = json!({"cursor": cursor});
        }
        catalog.partial("page limit reached")
    }

    fn partial(self, reason: impl Display) -> (Self, Option<String>) {
        (self, Some(format!("partial MCP skill catalog: {reason}")))
    }

    pub(super) async fn get(connection: &Connection, uri: &str) -> Result<SkillEntry, SkillError> {
        let mut result = connection
            .skill_request("skills/get", json!({"uri": uri}), MAX_CATALOG_BYTES)
            .await?;
        let entry = SkillEntry::from_value(result["skill"].take())?;
        if entry.uri != uri {
            return Err(SkillError::InvalidEntry);
        }
        Ok(entry)
    }

    pub(super) fn invalidate(&mut self, uri: &str) {
        if let Some(skill) = self.entries.get_mut(uri) {
            skill.latest = None;
            if skill.activated.is_none() {
                self.entries.remove(uri);
            }
        }
        self.cache = None;
    }

    pub(super) fn latest_entries(&self) -> impl Iterator<Item = &SkillEntry> {
        self.entries
            .values()
            .filter_map(|skill| skill.latest.as_deref())
    }

    pub(super) fn latest_entry(&self, uri: &str) -> Option<Arc<SkillEntry>> {
        self.entries.get(uri)?.latest.as_ref().map(Arc::clone)
    }

    pub(super) fn is_approved(&self, entry: &Arc<SkillEntry>) -> bool {
        self.entries
            .get(entry.uri())
            .and_then(|skill| skill.activated.as_ref())
            .is_some_and(|held| Arc::ptr_eq(held, entry))
    }

    pub(super) fn approve(&mut self, entry: Arc<SkillEntry>) {
        let skill = self.entries.entry(entry.uri.clone()).or_default();
        skill.latest = Some(Arc::clone(&entry));
        skill.activated = Some(entry);
    }

    pub(super) fn insert(&mut self, entry: SkillEntry) {
        let skill = self.entries.entry(entry.uri.clone()).or_default();
        skill.latest = Some(Arc::new(entry));
    }

    pub(super) fn can_hold(&self, uri: &str) -> bool {
        self.entries.contains_key(uri) || self.entries.len() < MAX_HELD_ENTRIES
    }

    pub(super) fn cached(&self, resource: &Resource) -> Option<Vec<u8>> {
        if let Some(cached) = &self.cache
            && cached.uri == resource.uri
            && cached.digest == resource.digest
            && cached.bytes.len() == resource.size
            && cached.expires > Instant::now()
        {
            return Some(cached.bytes.clone());
        }
        None
    }

    pub(super) fn cache(&mut self, resource: &Resource, bytes: &[u8], ttl: Duration) {
        if !ttl.is_zero() && bytes.len() <= MAX_TEXT_BYTES {
            self.cache = Some(CachedFile {
                uri: resource.uri.clone(),
                digest: resource.digest.clone(),
                bytes: bytes.to_vec(),
                expires: Instant::now() + ttl,
            });
        }
    }
}

impl Resource {
    pub(super) async fn read(
        &self,
        connection: &Connection,
    ) -> Result<(Vec<u8>, Duration), SkillError> {
        let mut result = connection
            .skill_request(
                "resources/read",
                json!({"uri": self.uri}),
                self.size * 6 + 8192,
            )
            .await?;
        let Value::Array(contents) = &mut result["contents"] else {
            return Err(SkillError::ResourceMismatch);
        };
        let [content] = contents.as_mut_slice() else {
            return Err(SkillError::ResourceMismatch);
        };
        let Some(content) = content.as_object_mut() else {
            return Err(SkillError::ResourceMismatch);
        };
        if content.get("uri").and_then(Value::as_str) != Some(&self.uri) {
            return Err(SkillError::ResourceMismatch);
        }
        let bytes = match (content.remove("text"), content.remove("blob")) {
            (Some(Value::String(text)), None) => text.into_bytes(),
            (None, Some(Value::String(blob))) if blob.len() == self.size.div_ceil(3) * 4 => {
                STANDARD
                    .decode(blob)
                    .map_err(|_error| SkillError::ResourceMismatch)?
            }
            _ => return Err(SkillError::ResourceMismatch),
        };
        if bytes.len() != self.size || !matches_digest(&bytes, &self.digest) {
            return Err(SkillError::ResourceMismatch);
        }
        let ttl = result["ttlMs"].as_u64().unwrap_or_default().min(30_000);
        Ok((bytes, Duration::from_millis(ttl)))
    }
}

fn matches_digest(bytes: &[u8], digest: &str) -> bool {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let hash = Sha256::digest(bytes);
    let expected = hash
        .iter()
        .flat_map(|byte| [HEX[usize::from(byte >> 4)], HEX[usize::from(byte & 15)]]);
    digest.bytes().skip(b"sha256:".len()).eq(expected)
}

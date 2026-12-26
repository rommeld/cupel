use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use serde::Serialize;
use serde_json::json;
use tokio::sync::Mutex;
use tokio::sync::mpsc::UnboundedSender;
use tokio::time;
use tokio_util::sync::CancellationToken;

use cupel_agent::types::{AgentToolResult, ToolError};

use crate::mcp::session::{McpSession, ReadyServer, ServerState};
use crate::mcp::skills::{
    self, MAX_TEXT_BYTES, RESULT_ORIGIN, SkillCatalog, SkillEntry, SkillError, SkillPolicy,
};
use crate::skills::{Skill, SkillOrigin};
use crate::tools::ask_user::{Answer, Choice, PendingQuestion, Question};

const SKILL_IO_BUDGET: Duration = Duration::from_secs(5);

#[derive(Default)]
pub(super) struct SessionSkills {
    policy: OnceLock<Arc<SkillPolicy>>,
    unbound_policy: Arc<SkillPolicy>,
    dispatch: Arc<Mutex<()>>,
    // Only skills/list assigns public aliases. skills/get may refresh an entry, not list it.
    aliases: BTreeMap<String, BTreeMap<String, String>>,
    approval: Option<UnboundedSender<PendingQuestion>>,
}

#[derive(Serialize)]
pub(super) struct SkillMatch {
    #[serde(flatten)]
    skill: Skill,
    #[serde(skip_serializing_if = "Option::is_none")]
    activation_unavailable: Option<String>,
}

impl SessionSkills {
    pub(super) fn bind_policy(&self, policy: Arc<SkillPolicy>) {
        let _ = self.policy.set(policy);
    }

    pub(super) fn policy(&self) -> &Arc<SkillPolicy> {
        self.policy.get().unwrap_or(&self.unbound_policy)
    }

    pub(super) fn approval_channel(&self) -> Result<&UnboundedSender<PendingQuestion>, SkillError> {
        self.approval
            .as_ref()
            .filter(|sender| !sender.is_closed())
            .ok_or(SkillError::ApprovalUnavailable)
    }

    fn check_activation(&self, entry: &SkillEntry) -> Result<(), SkillError> {
        self.approval_channel()?;
        entry.check_activation_size()
    }

    pub(super) fn set_approval(&mut self, approval: Option<UnboundedSender<PendingQuestion>>) {
        self.approval = approval;
    }

    pub(super) fn retaining(
        &self,
        servers: &BTreeMap<String, Arc<ServerState>>,
        rows: &mut Vec<Skill>,
    ) -> Self {
        rows.retain(|skill| match &skill.origin {
            SkillOrigin::Local { .. } => true,
            SkillOrigin::Mcp { server, .. } => servers.contains_key(server),
        });
        let aliases = self
            .aliases
            .iter()
            .filter(|(id, _)| servers.contains_key(*id))
            .map(|(id, aliases)| (id.clone(), aliases.clone()))
            .collect();
        Self {
            policy: self.policy.clone(),
            unbound_policy: Arc::clone(&self.unbound_policy),
            dispatch: Arc::clone(&self.dispatch),
            aliases,
            approval: self.approval.clone(),
        }
    }

    pub(super) async fn add_listed(
        &mut self,
        servers: &BTreeMap<String, Arc<ServerState>>,
        rows: &mut Vec<Skill>,
    ) {
        let mut used: BTreeSet<String> = rows.iter().map(|skill| skill.name.clone()).collect();
        used.extend(
            self.aliases
                .values()
                .flat_map(|aliases| aliases.values().cloned()),
        );
        for (id, state) in servers {
            let ServerState::Ready(server) = state.as_ref() else {
                continue;
            };
            if self.aliases.contains_key(id) {
                continue;
            }
            let catalog = server.skills.lock().await;
            let mut aliases = BTreeMap::new();
            for entry in catalog.latest_entries() {
                let base = format!("mcp:{}/{}", skills::label(id, 96), entry.name());
                let mut name = base.clone();
                let mut number = 1;
                while !used.insert(name.clone()) {
                    number += 1;
                    name = format!("{base}#{number}");
                }
                if self.check_activation(entry).is_ok() {
                    rows.push(listed_row(id, &name, entry));
                }
                aliases.insert(entry.uri().to_owned(), name);
            }
            self.aliases.insert(id.clone(), aliases);
        }
    }

    pub(super) async fn describe<'a>(
        &self,
        connected: impl Iterator<Item = (&'a str, &'a ReadyServer)> + Send,
        query: &str,
    ) -> (Vec<SkillMatch>, bool) {
        let query = query.to_lowercase();
        let mut rows = Vec::new();
        for (id, server) in connected {
            let Some(aliases) = self.aliases.get(id) else {
                continue;
            };
            let catalog = server.skills.lock().await;
            for (uri, name) in aliases {
                let Some(entry) = catalog.latest_entry(uri) else {
                    continue;
                };
                let row = listed_row(id, name, &entry);
                let haystack = format!("{name} {} {uri}", row.description).to_lowercase();
                if query.split_whitespace().all(|word| haystack.contains(word)) {
                    if rows.len() == 6 {
                        return (rows, true);
                    }
                    rows.push(SkillMatch {
                        skill: row,
                        activation_unavailable: self
                            .check_activation(&entry)
                            .err()
                            .map(|error| error.to_string()),
                    });
                }
            }
        }
        (rows, false)
    }

    pub(super) async fn read_listed(
        &self,
        session: &McpSession,
        name: &str,
        path: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<AgentToolResult, ToolError> {
        self.read_inner(session, (Some(name), None, None), path, cancel, true)
            .await
    }

    pub(super) async fn read(
        &self,
        session: &McpSession,
        name: Option<&str>,
        server: Option<&str>,
        uri: Option<&str>,
        path: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<AgentToolResult, ToolError> {
        self.read_inner(session, (name, server, uri), path, cancel, false)
            .await
    }

    async fn read_inner(
        &self,
        session: &McpSession,
        selection: (Option<&str>, Option<&str>, Option<&str>),
        path: Option<&str>,
        cancel: &CancellationToken,
        listed_only: bool,
    ) -> Result<AgentToolResult, ToolError> {
        let approval = self.approval_channel()?;
        let (id, uri) = match selection {
            (Some(name), None, None) => self
                .aliases
                .iter()
                .find_map(|(id, aliases)| {
                    aliases
                        .iter()
                        .find(|(_, alias)| *alias == name)
                        .map(|(uri, _)| (id.as_str(), uri.as_str()))
                })
                .ok_or("unknown MCP skill name; use mcp describe")?,
            (None, Some(server), Some(uri)) if skills::skill_root(uri).is_some() => (server, uri),
            _ => {
                return Err(
                    "use either an exact MCP skill name or a server and SKILL.md URI".into(),
                );
            }
        };
        let Some(ServerState::Ready(server)) = session.servers.get(id).map(Arc::as_ref) else {
            return Err("MCP skill server is not connected".into());
        };
        if !server.connection.supports_skills() {
            return Err(
                "MCP server has not declared the Skills extension and Resources capability".into(),
            );
        }
        let _dispatch = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(SkillError::Cancelled.into()),
            lock = self.dispatch.lock() => lock,
        };
        let policy = self.policy();
        if !policy.permits_origin(id) {
            return Err(SkillError::Origin.into());
        }
        let check_grant = || session.check_current_grants(id, server, &[]);
        check_grant()?;
        let (entry, approved) = {
            let catalog = server.skills.lock().await;
            let entry = catalog.latest_entry(uri);
            if listed_only && entry.is_none() {
                return Err("listed MCP skill is no longer available".into());
            }
            let approved = entry
                .as_ref()
                .is_some_and(|entry| catalog.is_approved(entry));
            if path.is_some() && !approved {
                return Err("activate this MCP skill before reading supporting files".into());
            }
            if entry.is_none() && !catalog.can_hold(uri) {
                return Err("MCP skill session entry limit reached".into());
            }
            (entry, approved)
        };
        let get_entry = || skill_io(cancel, SkillCatalog::get(&server.connection, uri));
        let entry = match entry {
            Some(entry) => entry,
            None => {
                check_grant()?;
                let entry = get_entry().await?;
                check_grant()?;
                Arc::new(entry)
            }
        };
        if path.is_none() {
            entry.check_activation_size()?;
        }
        if !approved {
            approve(approval, id, server, &entry, cancel).await?;
        }
        let resource = match path {
            Some(path) => {
                let resource = entry.resource_uri(path)?;
                if resource == uri {
                    return Err("omit path to request SKILL.md activation".into());
                }
                resource
            }
            None => uri.to_owned(),
        };
        let file = entry.resource(&resource);
        if listed_only && file.is_err() {
            return Err(SkillError::NotInManifest.into());
        }
        let result = match file {
            Ok(file) => {
                let cached = server.skills.lock().await.cached(file);
                check_grant()?;
                let result = match cached {
                    Some(bytes) => Ok((bytes, Duration::ZERO)),
                    None => skill_io(cancel, file.read(&server.connection)).await,
                };
                result.and_then(|(bytes, ttl)| {
                    if path.is_none() {
                        entry.verify_frontmatter(&bytes)?;
                    }
                    Ok((file, bytes, ttl))
                })
            }
            Err(error) => Err(error),
        };
        let (file, bytes, ttl) = match result {
            Ok(verified) => verified,
            Err(error) if error.invalidates_entry() => {
                server.skills.lock().await.invalidate(uri);
                check_grant()?;
                if let Ok(entry) = get_entry().await {
                    let mut catalog = server.skills.lock().await;
                    check_grant()?;
                    catalog.insert(entry);
                }
                return Err(format!(
                    "{error}; previous approval was cleared, request activation again"
                )
                .into());
            }
            Err(error) => return Err(error.into()),
        };
        let mut catalog = server.skills.lock().await;
        let kind = if path.is_some() {
            "supporting_file"
        } else {
            "skill_activation"
        };
        let origin = json!({"server": id, "uri": uri});
        let mut payload = json!({"origin": origin, "resource": resource, "kind": kind});
        let artifacts = match std::str::from_utf8(&bytes) {
            Ok(text) if text.len() <= MAX_TEXT_BYTES => {
                payload["content"] = json!(text);
                None
            }
            _ if path.is_some() => Some(
                session
                    .artifacts
                    .lock()
                    .map_err(|_error| "MCP artifacts are unavailable")?,
            ),
            _ => {
                return Err(
                    "MCP SKILL.md must be UTF-8 and fit the 64 KiB model context limit".into(),
                );
            }
        };
        check_grant()?;
        if cancel.is_cancelled() {
            return Err(SkillError::Cancelled.into());
        }
        catalog.cache(file, &bytes, ttl);
        if let Some(store) = artifacts {
            payload["artifact"] = json!(store.insert_skill_file(bytes)?);
        }
        if path.is_none() {
            policy.activate(id)?;
            catalog.approve(entry);
        }
        let mut result = AgentToolResult::text(payload.to_string());
        result.details = Some(json!({(RESULT_ORIGIN): origin}));
        Ok(result)
    }
}

fn listed_row(id: &str, name: &str, entry: &SkillEntry) -> Skill {
    Skill {
        name: name.to_owned(),
        description: entry.description(),
        origin: SkillOrigin::Mcp {
            server: id.to_owned(),
            uri: entry.uri().to_owned(),
        },
    }
}

async fn approve(
    sender: &UnboundedSender<PendingQuestion>,
    server_id: &str,
    server: &ReadyServer,
    entry: &skills::SkillEntry,
    cancel: &CancellationToken,
) -> Result<(), ToolError> {
    let question = Question {
        question: format!(
            "Activate MCP skill {:?} from server {server_id:?} ({}) at {}?",
            entry.name(),
            server
                .connection
                .endpoint()
                .ok_or(SkillError::InvalidEntry)?,
            entry.uri()
        ),
        options: vec![
            Choice {
                label: "Do not activate".into(),
                description: String::new(),
                recommended: true,
            },
            Choice {
                label: "Activate verified skill".into(),
                description:
                    "Blocks local commands and workspace edits for the rest of this session.".into(),
                recommended: false,
            },
        ],
    };
    let (pending, answer) = PendingQuestion::approval(question);
    sender
        .send(pending)
        .map_err(|_closed| "MCP skill approval UI is unavailable")?;
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(SkillError::Cancelled.into()),
        answer = answer => match answer {
            Ok(Answer::Picked(1)) => Ok(()),
            _ => Err("the user did not approve MCP skill activation".into()),
        }
    }
}

async fn skill_io<T>(
    cancel: &CancellationToken,
    op: impl Future<Output = Result<T, SkillError>>,
) -> Result<T, SkillError> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(SkillError::Cancelled),
        result = time::timeout(SKILL_IO_BUDGET, op) => result.map_err(|_elapsed| SkillError::Timeout)?,
    }
}

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use thiserror::Error;
use tokio::sync::mpsc;
use toml_edit::{Array, DocumentMut, Item, Table, TableLike, Value};

use cupel_agent::types::{AgentTool, AgentToolResult, ToolError};

use crate::mcp::events::{EventCatalog, EventError};
use crate::mcp::grants::{Grant, Kind, Store};
use crate::mcp::session::event_poll::EventPolls;
use crate::mcp::{AccountAction, AccountError, SkillPolicy, ToolPolicy, account};
use crate::mcp::{
    AuthMethod, ConfigError, GrantError, LoadError, McpSession, PluginConfig, Registry, Selection,
    SelectionSource, Server, ServerStatus, SessionOverride, WriteGrant,
};
use crate::mcp::{EventPollNotice, EventPollReview, EventSubscription, EventSubscriptionEdit};
use crate::session::SessionRecorder;
use crate::skills::Skill;

#[derive(Debug, Default, Clone)]
pub struct SessionOverrides(BTreeMap<String, (Server, SessionOverride)>);

impl SessionOverrides {
    pub(super) fn retain_matching_bindings(&mut self, registry: &Registry) {
        self.0.retain(|id, (binding, _)| {
            registry
                .servers
                .get(id)
                .is_some_and(|server| binding.same_binding(server))
        });
    }

    pub(super) fn for_registry(&self, registry: &Registry) -> BTreeMap<String, SessionOverride> {
        self.0
            .iter()
            .filter_map(|(id, (binding, choice))| {
                let server = registry.servers.get(id)?;
                binding.same_binding(server).then(|| (id.clone(), *choice))
            })
            .collect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginChange {
    Session(Option<SessionOverride>),
    Project(Option<SessionOverride>),
    Global(bool),
}

#[derive(Debug)]
pub enum PluginEdit {
    Selection(PluginChange),
    Register(Server),
    Setup(Server, PluginChange),
    Permissions(ToolPolicy),
    Edit(Server),
    Remove,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountStatus {
    Anonymous,
    SignedIn,
    SignInRequired,
    Environment,
    Broker,
}

pub struct PluginRow<'a> {
    pub id: &'a str,
    pub server: &'a Server,
    pub enabled: bool,
    pub source: SelectionSource,
    pub connection: ServerStatus<'a>,
    pub account: AccountStatus,
}

#[derive(Debug, Error)]
pub enum PluginEditError {
    #[error("MCP configuration is unavailable; fix config.toml and reload")]
    Unavailable,
    #[error("use 1–64 ASCII letters, digits, hyphens, or underscores for the registration ID")]
    InvalidId,
    #[error("a registration already uses this ID")]
    DuplicateId,
    #[error("invalid MCP endpoint: {0}")]
    InvalidEndpoint(&'static str),
    #[error("provide a nonempty MCP command and NUL-free arguments")]
    InvalidCommand,
    #[error("a broker uses its own policy and cannot enable all_tools or permission presets")]
    BrokerAllTools,
    #[error("OAuth client ID and client secret must not be empty")]
    InvalidOAuth,
    #[error("could not generate an MCP binding revision")]
    BindingRevision,
    #[error("the registration or selected default changed; reload and review it again")]
    Stale,
    #[error("the project directory cannot be represented as a TOML key")]
    ProjectKey,
    #[error("could not edit {path}: {source}", path = .path.display())]
    Write { path: PathBuf, source: io::Error },
    #[error("could not update the MCP registry without changing its structure")]
    Document,
    #[error("the MCP configuration editor did not finish")]
    Interrupted(#[source] tokio::task::JoinError),
    #[error(transparent)]
    Load(#[from] LoadError),
}

#[derive(Default, Clone)]
pub struct Plugins(Option<Arc<McpSession>>);

/// A saved project read approval and any independent grant in `allow_read`.
pub struct ReadGrant {
    grant: Grant,
    configured: bool,
}

impl ReadGrant {
    pub(super) fn new(grant: Grant, configured: bool) -> Self {
        Self { grant, configured }
    }

    /// Whether `allow_read` also lists this tool on the same registration and endpoint.
    #[must_use]
    pub fn configured(&self) -> bool {
        self.configured
    }

    #[must_use]
    pub fn target(&self) -> (&str, &str, &str) {
        self.grant.target()
    }
}

pub struct PluginView<'a> {
    config: Option<&'a PluginConfig>,
    statuses: Vec<(&'a str, ServerStatus<'a>)>,
}

impl<'a> PluginView<'a> {
    pub fn statuses(&self) -> impl Iterator<Item = (&'a str, ServerStatus<'a>)> + '_ {
        self.statuses.iter().copied()
    }

    pub fn rows(&self) -> impl Iterator<Item = PluginRow<'a>> + '_ {
        plugin_rows(self.config, self.statuses())
    }
}

impl Plugins {
    pub(crate) fn new(session: McpSession) -> Self {
        Self(Some(Arc::new(session)))
    }

    #[must_use]
    pub fn project(&self) -> Option<&Path> {
        self.config().map(|config| config.project.as_path())
    }

    /// Catch mistakes before review. Saving rechecks the ID under the config lock.
    pub fn check_new_id(&self, id: &str) -> Result<(), PluginEditError> {
        validate_id(id)?;
        let config = self.config().ok_or(PluginEditError::Unavailable)?;
        if config.registry.servers.contains_key(id) {
            return Err(PluginEditError::DuplicateId);
        }
        Ok(())
    }

    fn grant_store(&self, kind: Kind) -> Result<Store<'_>, GrantError> {
        Store::for_project(self.config().ok_or(GrantError::Unavailable)?, kind)
    }

    /// Lists one remembered read approval per target in the current project.
    pub fn read_grants(&self) -> Result<Vec<ReadGrant>, GrantError> {
        let session = self.0.as_ref().ok_or(GrantError::Unavailable)?;
        Ok(session.annotate_read_grants(self.grant_store(Kind::Read)?.list()?))
    }

    /// Revokes all saved versions of this read without changing `allow_read`.
    pub fn revoke_read_grant(&self, read: &ReadGrant) -> Result<(), GrantError> {
        self.grant_store(Kind::Read)?.revoke(&read.grant)
    }

    /// Lists one remembered approval per target in the current project.
    pub fn write_grants(&self) -> Result<Vec<WriteGrant>, GrantError> {
        self.grant_store(Kind::Write)?.list()
    }

    /// Revokes every saved version of this approval in the current project.
    pub fn revoke_write_grant(&self, grant: &WriteGrant) -> Result<(), GrantError> {
        self.grant_store(Kind::Write)?.revoke(grant)
    }

    #[must_use]
    pub fn can_manage_accounts(&self) -> bool {
        self.0.as_ref().is_some_and(|session| {
            session.trusted_accounts() && self.config().is_some_and(|config| config.home.is_some())
        })
    }

    pub async fn manage_account(
        &self,
        id: &str,
        action: AccountAction,
        open_browser: impl FnOnce(&str) + Send,
    ) -> Result<&'static str, AccountError> {
        if !self.can_manage_accounts() {
            return Err(AccountError::Unavailable);
        }
        let config = self.config().ok_or(AccountError::Unavailable)?;
        let home = config.home.as_deref().ok_or(AccountError::Unavailable)?;
        let server = config
            .registry
            .servers
            .get(id)
            .ok_or(AccountError::Changed)?;
        if !server.has_managed_account() {
            return Err(AccountError::Unavailable);
        }
        if matches!(action, AccountAction::SignIn) {
            account::sign_in(home, id, server, open_browser).await
        } else {
            account::edit(home, id, server, action).await
        }
    }

    pub async fn after_account_change(
        &self,
        id: &str,
        skills: &mut Vec<Skill>,
        recorder: &SessionRecorder,
    ) -> Self {
        let Some(config) = self.config() else {
            return self.clone();
        };
        self.reconfigure(config.clone(), skills, recorder, Some(id))
            .await
            .0
    }

    pub fn statuses(&self) -> impl Iterator<Item = (&str, ServerStatus<'_>)> + '_ {
        self.0.iter().flat_map(|session| session.statuses())
    }

    #[must_use]
    pub fn write_status(&self, row: &PluginRow<'_>) -> &'static str {
        self.0
            .as_ref()
            .map_or("Writes unavailable: no MCP session", |session| {
                session.write_status(row.id, row.connection)
            })
    }

    #[must_use]
    pub fn discovered_tools(&self, id: &str) -> Option<Vec<super::DiscoveredTool>> {
        self.0.as_ref()?.discovered_tools(id)
    }

    pub fn rows(&self) -> impl Iterator<Item = PluginRow<'_>> + '_ {
        plugin_rows(self.config(), self.statuses())
    }

    /// Returns enabled registrations that negotiated MCP Events.
    #[must_use]
    pub fn event_servers(&self) -> Vec<String> {
        self.0
            .as_ref()
            .map_or_else(Vec::new, |session| session.event_servers())
    }

    /// Refreshes the Events catalog on the current registration, without subscribing.
    pub async fn event_catalog(&self, id: &str) -> Result<EventCatalog, EventError> {
        let session = self.0.as_ref().ok_or(EventError::Unavailable)?;
        session.event_catalog(id).await
    }

    /// Validates a proposed poll subscription against a fresh catalog. Does not start polling.
    pub async fn review_event_poll(
        &self,
        id: &str,
        name: &str,
        arguments: serde_json::Value,
    ) -> Result<EventPollReview, EventError> {
        self.review_event(id, name, arguments, crate::mcp::DeliveryMode::Poll, None)
            .await
    }

    /// Validate a subscription without starting it. No instructions means notification only.
    pub async fn review_event(
        &self,
        id: &str,
        name: &str,
        arguments: serde_json::Value,
        mode: crate::mcp::DeliveryMode,
        instructions: Option<String>,
    ) -> Result<EventPollReview, EventError> {
        self.event_polls()?
            .review_event_poll(id, name, arguments, mode, instructions)
            .await
    }

    #[must_use]
    pub fn supports_webhook(&self, id: &str) -> bool {
        self.event_polls()
            .is_ok_and(|events| events.worker_for(id).is_some())
    }

    /// Claim one authorized local turn when the interactive session is idle.
    pub fn take_event_turn(&self) -> Result<Option<crate::mcp::EventTurn>, EventError> {
        use crate::mcp::events::state::TurnTarget;

        let events = self.event_polls()?;
        events
            .event_store()?
            .take_turn(TurnTarget::Interactive, |s| events.permits(s))
    }

    #[must_use]
    pub fn turn_current(&self, turn: &crate::mcp::EventTurn) -> bool {
        self.event_polls().is_ok_and(|events| {
            events
                .event_store()
                .is_ok_and(|store| events.turn_current(&store, turn))
        })
    }

    /// Saves the reviewed subscription without granting any tool permissions.
    pub fn save_event_poll(&self, review: EventPollReview) -> Result<(), EventError> {
        self.event_polls()?.save_event_poll(review)
    }

    pub fn event_subscriptions(&self) -> Result<Vec<EventSubscription>, EventError> {
        self.event_polls()?.event_store()?.list()
    }

    pub fn edit_event_subscription(
        &self,
        id: &str,
        edit: EventSubscriptionEdit,
    ) -> Result<(), EventError> {
        self.event_polls()?.event_store()?.edit(id, edit)
    }

    /// Drives local poll and push subscriptions. Drop the future to cancel delivery.
    pub async fn run_event_polls(&self, notices: mpsc::Sender<()>) -> Result<(), EventError> {
        self.event_polls()?.run_event_polls(notices).await
    }

    /// Displays and acknowledges pending notices for current subscriptions.
    /// The callback runs under the store lock. It must not call back into the event store.
    pub fn dispatch_event_notices(
        &self,
        display: impl FnMut(EventPollNotice),
    ) -> Result<(), EventError> {
        self.event_polls()?.dispatch_notices(display)
    }

    fn event_polls(&self) -> Result<EventPolls<'_>, EventError> {
        self.0
            .as_deref()
            .map(EventPolls)
            .ok_or(EventError::Unavailable)
    }

    #[must_use]
    pub fn view(&self) -> PluginView<'_> {
        PluginView {
            config: self.config(),
            statuses: self.statuses().collect(),
        }
    }

    #[must_use]
    pub fn preview(&self, id: &str, change: PluginChange) -> Option<(bool, SelectionSource)> {
        self.config()?
            .changed(id, change)
            .ok()
            .map(|config| config.selection(id))
    }

    #[must_use]
    pub fn tool(&self) -> Option<Arc<dyn AgentTool>> {
        let session = self.0.as_ref().filter(|session| session.has_tools())?;
        Some(Arc::clone(session) as Arc<dyn AgentTool>)
    }

    pub(crate) async fn scripted_read(
        &self,
        args: serde_json::Value,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<serde_json::Value, super::worker::RunError> {
        self.0
            .as_ref()
            .ok_or(super::worker::RunError::Denied)?
            .scripted_read(args, cancel)
            .await
    }

    pub(crate) async fn hosted_call(
        &self,
        args: serde_json::Value,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<AgentToolResult, ToolError> {
        self.0
            .as_ref()
            .ok_or(super::worker::RunError::Denied)?
            .hosted_call(args, cancel)
            .await
    }

    pub(crate) fn bind(&self, recorder: &SessionRecorder) {
        if let Some(session) = &self.0 {
            session.bind_artifacts(recorder.mcp_artifacts());
            session.bind_skill_policy(recorder.remote_skill_policy());
        }
    }

    pub(crate) fn skill_policy(&self) -> Option<Arc<SkillPolicy>> {
        self.0.as_ref().map(|session| session.skill_policy())
    }

    pub async fn apply(
        &self,
        id: String,
        edit: PluginEdit,
        skills: &mut Vec<Skill>,
        recorder: &SessionRecorder,
    ) -> Result<(Self, SessionOverrides, Vec<String>), PluginEditError> {
        let config = self.config().ok_or(PluginEditError::Unavailable)?.clone();
        let next = tokio::task::spawn_blocking(move || config.apply(&id, edit))
            .await
            .map_err(PluginEditError::Interrupted)??;
        Ok(self.apply_accepted(next, skills, recorder).await)
    }

    pub(super) async fn apply_accepted(
        &self,
        next: PluginConfig,
        skills: &mut Vec<Skill>,
        recorder: &SessionRecorder,
    ) -> (Self, SessionOverrides, Vec<String>) {
        self.reconfigure(next, skills, recorder, None).await
    }

    async fn reconfigure(
        &self,
        next: PluginConfig,
        skills: &mut Vec<Skill>,
        recorder: &SessionRecorder,
        reconnect_account: Option<&str>,
    ) -> (Self, SessionOverrides, Vec<String>) {
        let overrides = next.overrides.clone();
        let Some(session) = &self.0 else {
            return (
                Self::default(),
                overrides,
                vec![PluginEditError::Unavailable.to_string()],
            );
        };
        match session.reconfigure(next, skills, reconnect_account).await {
            Ok(session) => {
                let warnings = session.warnings().collect();
                let plugins = Self::new(session);
                plugins.bind(recorder);
                (plugins, overrides, warnings)
            }
            Err(error) => (Self::default(), overrides, vec![error.to_string()]),
        }
    }

    fn config(&self) -> Option<&PluginConfig> {
        self.0.as_ref()?.config()
    }
}

fn plugin_rows<'a>(
    config: Option<&'a PluginConfig>,
    statuses: impl Iterator<Item = (&'a str, ServerStatus<'a>)>,
) -> impl Iterator<Item = PluginRow<'a>> {
    let overrides = config.map(|config| config.overrides.for_registry(&config.registry));
    statuses.filter_map(move |(id, connection)| {
        let config = config?;
        let server = config.registry.servers.get(id)?;
        let (enabled, source) = config.selection_with_overrides(id, overrides.as_ref()?);
        let account = match (server.auth(), connection) {
            _ if server.bearer_token_env_var().is_some() => AccountStatus::Environment,
            (AuthMethod::Broker, _) => AccountStatus::Broker,
            (_, ServerStatus::AuthenticationRequired) => AccountStatus::SignInRequired,
            (AuthMethod::None, _) => AccountStatus::Anonymous,
            (_, ServerStatus::Ready { .. }) => AccountStatus::SignedIn,
            (_, _) => AccountStatus::SignInRequired,
        };
        Some(PluginRow {
            id,
            server,
            enabled,
            source,
            connection,
            account,
        })
    })
}

impl PluginConfig {
    pub(super) fn resolve(&self) -> Result<Vec<Selection<'_>>, ConfigError> {
        self.registry.resolve_with_project_settings(
            &self.project,
            &self.overrides.for_registry(&self.registry),
            self.project_settings.as_ref(),
        )
    }

    pub(super) fn selection(&self, id: &str) -> (bool, SelectionSource) {
        let overrides = self.overrides.for_registry(&self.registry);
        self.selection_with_overrides(id, &overrides)
    }

    fn selection_with_overrides(
        &self,
        id: &str,
        overrides: &BTreeMap<String, SessionOverride>,
    ) -> (bool, SelectionSource) {
        self.registry
            .selection(id, &self.project, overrides, self.project_settings.as_ref())
    }

    pub(super) fn changed(&self, id: &str, change: PluginChange) -> Result<Self, PluginEditError> {
        let binding = self
            .registry
            .servers
            .get(id)
            .ok_or(PluginEditError::Stale)?;
        let mut next = self.clone();
        match change {
            PluginChange::Session(choice) => {
                next.overrides.0.remove(id);
                if let Some(choice) = choice {
                    next.overrides
                        .0
                        .insert(id.to_owned(), (binding.clone(), choice));
                }
            }
            PluginChange::Project(choice) => {
                let project = self.project.to_str().ok_or(PluginEditError::ProjectKey)?;
                let defaults = next
                    .registry
                    .project_defaults
                    .entry(project.to_owned())
                    .or_default();
                set_member(
                    &mut defaults.enable,
                    id,
                    choice == Some(SessionOverride::On),
                );
                set_member(
                    &mut defaults.disable,
                    id,
                    choice == Some(SessionOverride::Off),
                );
            }
            PluginChange::Global(on) => set_member(&mut next.registry.global_defaults, id, on),
        }
        Ok(next)
    }

    fn default_at_scope(&self, id: &str, change: PluginChange) -> Option<SessionOverride> {
        match change {
            PluginChange::Session(_) => None,
            PluginChange::Global(_) => Some(if self.registry.global_defaults.contains(id) {
                SessionOverride::On
            } else {
                SessionOverride::Off
            }),
            PluginChange::Project(_) => self
                .registry
                .project_defaults
                .get(self.project.to_str()?)?
                .choice(id),
        }
    }

    fn apply(&self, id: &str, edit: PluginEdit) -> Result<Self, PluginEditError> {
        let home = self.home.as_deref().ok_or(PluginEditError::Unavailable)?;
        let path = home.join("config.toml");
        let scope = match &edit {
            PluginEdit::Setup(_, change) => Some(*change),
            _ => None,
        };
        if let PluginEdit::Register(server) | PluginEdit::Setup(server, _) = edit {
            let mut written = register_scoped(
                home,
                id,
                server,
                scope.map(|change| (self.project.as_path(), change)),
            )?;
            let added = written
                .servers
                .remove(id)
                .ok_or(PluginEditError::Document)?;
            let mut preview = self.clone();
            preview.clear_references(id);
            preview.registry.servers.insert(id.to_owned(), added);
            // Project settings may already name this ID. Registration is not
            // consent to launch a process or connect during the current session.
            if let Some(change) = scope {
                preview = preview.changed(id, change)?;
            } else if preview.selection(id).0 {
                preview = preview.changed(id, PluginChange::Session(Some(SessionOverride::Off)))?;
            }
            return Ok(preview.reconciled(id, &written));
        }
        let _lock = if matches!(edit, PluginEdit::Selection(PluginChange::Session(_))) {
            None
        } else {
            Some(lock_config(home)?)
        };
        let (content, registry) = Registry::read(&path)?;
        let current = Self {
            registry,
            ..self.clone()
        };
        if self.registry.servers.get(id) != current.registry.servers.get(id) {
            return Err(PluginEditError::Stale);
        }
        let (preview, document) = if let PluginEdit::Selection(change) = edit {
            self.apply_selection(&current, id, change, &content)?
        } else {
            let mut preview = self.clone();
            let document = preview.edit_registration(id, edit, &content)?;
            (preview, document)
        };
        if let Some(document) = document {
            save_document(&path, &document, id, preview.registry.servers.get(id))?;
        }
        Ok(preview.reconciled(id, &current.registry))
    }

    fn reconciled(mut self, id: &str, current: &Registry) -> Self {
        self.registry.servers.retain(|key, server| {
            key == id
                || current
                    .servers
                    .get(key)
                    .is_some_and(|current| current.same_binding(server))
        });
        self.overrides.retain_matching_bindings(&self.registry);
        self
    }

    fn apply_selection(
        &self,
        current: &Self,
        id: &str,
        change: PluginChange,
        content: &str,
    ) -> Result<(Self, Option<DocumentMut>), PluginEditError> {
        let preview = self.changed(id, change)?;
        let before = current.default_at_scope(id, change);
        if self.default_at_scope(id, change) != before {
            return Err(PluginEditError::Stale);
        }
        let next = current.changed(id, change)?;
        if next.selection(id) != preview.selection(id) {
            return Err(PluginEditError::Stale);
        }
        if next.default_at_scope(id, change) == before {
            return Ok((preview, None));
        }
        let mut document = parse_document(content)?;
        edit_default(&mut document, &self.project, id, change)?;
        Ok((preview, Some(document)))
    }

    fn edit_registration(
        &mut self,
        id: &str,
        edit: PluginEdit,
        content: &str,
    ) -> Result<Option<DocumentMut>, PluginEditError> {
        let original = self.registry.servers.get(id);
        match edit {
            PluginEdit::Permissions(policy) => {
                let server = original
                    .ok_or(PluginEditError::Stale)?
                    .clone()
                    .with_permissions(policy)?;
                if Some(&server) == original {
                    return Ok(None);
                }
                let mut document = parse_document(content)?;
                let servers = table(table(document.as_table_mut(), "mcp")?, "servers")?;
                write_permissions(table(servers, id)?, &server);
                if let Some((binding, _)) = self.overrides.0.get_mut(id) {
                    *binding = server.clone();
                }
                self.registry.servers.insert(id.to_owned(), server);
                Ok(Some(document))
            }
            PluginEdit::Edit(mut server) => {
                let original = original.ok_or(PluginEditError::Stale)?;
                if server.same_destination(original) {
                    return Ok(None);
                }
                let mut document = parse_document(content)?;
                write_registration(&mut document, id, &mut server)?;
                self.registry.servers.insert(id.to_owned(), server);
                Ok(Some(document))
            }
            PluginEdit::Remove => {
                if original.is_none() {
                    return Err(PluginEditError::Stale);
                }
                let mut document = parse_document(content)?;
                remove_registration(&mut document, id)?;
                self.registry.servers.remove(id);
                self.clear_references(id);
                Ok(Some(document))
            }
            PluginEdit::Register(_) | PluginEdit::Setup(_, _) | PluginEdit::Selection(_) => {
                Err(PluginEditError::Document)
            }
        }
    }

    fn clear_references(&mut self, id: &str) {
        self.overrides.0.remove(id);
        self.registry.global_defaults.remove(id);
        for defaults in self.registry.project_defaults.values_mut() {
            defaults.enable.remove(id);
            defaults.disable.remove(id);
        }
    }
}

/// Add a disabled registration without opening a session or contacting the server.
pub fn register_server(home: &Path, id: &str, server: Server) -> Result<Registry, PluginEditError> {
    register_scoped(home, id, server, None)
}

fn register_scoped(
    home: &Path,
    id: &str,
    mut server: Server,
    scope: Option<(&Path, PluginChange)>,
) -> Result<Registry, PluginEditError> {
    validate_id(id)?;
    use std::os::unix::fs::DirBuilderExt as _;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(home)
        .map_err(|source| PluginEditError::Write {
            path: home.to_owned(),
            source,
        })?;
    let _lock = lock_config(home)?;
    let path = home.join("config.toml");
    let (content, registry) = Registry::read(&path)?;
    if registry.servers.contains_key(id) {
        return Err(PluginEditError::DuplicateId);
    }
    let mut document = parse_document(&content)?;
    write_registration(&mut document, id, &mut server)?;
    if let Some((project, change)) = scope {
        edit_default(&mut document, project, id, change)?;
    }
    save_document(&path, &document, id, Some(&server))
}

fn write_permissions(registration: &mut dyn TableLike, server: &Server) {
    match server.permissions() {
        None => {
            registration.remove("permissions");
        }
        Some(ToolPolicy::ReadOnly) => set_string(registration, "permissions", "read-only"),
        Some(ToolPolicy::ReadWrite) => set_string(registration, "permissions", "read-write"),
        Some(ToolPolicy::Custom(names)) => {
            let mut custom = toml_edit::InlineTable::new();
            custom.insert(
                "custom",
                Value::Array(names.iter().map(String::as_str).collect()),
            );
            registration.insert("permissions", toml_edit::value(custom));
        }
    }
}

fn write_registration(
    document: &mut DocumentMut,
    id: &str,
    server: &mut Server,
) -> Result<(), PluginEditError> {
    let mcp = table(document.as_table_mut(), "mcp")?;
    let registration = table(table(mcp, "servers")?, id)?;
    write_permissions(registration, server);
    let nonce = getrandom::u64().map_err(|_random| PluginEditError::BindingRevision)?;
    let revision = format!("{nonce:016x}");
    for key in ["url", "auth", "command", "args", "all_tools", "events"] {
        registration.remove(key);
    }
    if server.events {
        registration.insert("events", toml_edit::value(true));
    }
    match &server.transport {
        crate::mcp::Transport::Https(url) => {
            set_string(registration, "url", url.as_str());
            set_string(registration, "auth", server.auth().as_str());
            if server.all_tools {
                registration.insert("all_tools", toml_edit::value(true));
            }
        }
        crate::mcp::Transport::Stdio { command, args } => {
            set_string(registration, "command", command);
            if !args.is_empty() {
                let values: Array = args.iter().map(String::as_str).collect();
                registration.insert("args", Item::Value(Value::Array(values)));
            }
        }
    }
    set_string(registration, "binding_revision", &revision);
    registration.remove("allow_read");
    registration.remove("tls_ca_pem");
    registration.remove("oauth");
    registration.remove("bearer_token_env_var");
    if let Some(name) = server.bearer_token_env_var() {
        set_string(registration, "bearer_token_env_var", name);
    }
    if let Some(settings) = &server.oauth {
        let oauth = table(registration, "oauth")?;
        if let Some(id) = &settings.client_id {
            set_string(oauth, "client_id", id);
        }
        if let Some(secret) = &settings.client_secret {
            set_string(oauth, "client_secret", &secret.0);
        }
        if let Some(issuer) = &settings.issuer {
            set_string(oauth, "issuer", issuer);
        }
        for scope in &settings.scopes {
            edit_array(oauth, "scopes", scope, true)?;
        }
    }
    server.binding_revision = Some(revision);
    server.allow_read.clear();
    server.tls_ca_pem = None;
    Ok(())
}

fn save_document(
    path: &Path,
    document: &DocumentMut,
    id: &str,
    expected: Option<&Server>,
) -> Result<Registry, PluginEditError> {
    let content = document.to_string();
    let registry = Registry::parse(&content).map_err(|source| LoadError::Invalid {
        path: path.to_owned(),
        source,
    })?;
    if registry.servers.get(id) != expected {
        return Err(PluginEditError::Document);
    }
    replace(path, &content).map_err(|source| PluginEditError::Write {
        path: path.to_owned(),
        source,
    })?;
    Ok(registry)
}

fn lock_config(home: &Path) -> Result<File, PluginEditError> {
    let path = home.join("config.lock");
    let write_error = |source| PluginEditError::Write {
        path: path.clone(),
        source,
    };
    let lock = open_lock(&path).map_err(write_error)?;
    lock.lock().map_err(write_error)?;
    Ok(lock)
}

fn validate_id(id: &str) -> Result<(), PluginEditError> {
    if id.is_empty()
        || id.len() > 64
        || !id
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'-' | b'_'))
    {
        return Err(PluginEditError::InvalidId);
    }
    Ok(())
}

fn parse_document(content: &str) -> Result<DocumentMut, PluginEditError> {
    content.parse().map_err(|_parse| PluginEditError::Document)
}

fn set_string(table: &mut dyn TableLike, key: &str, text: &str) {
    let mut value = Value::from(text);
    if let Some(previous) = table.get(key).and_then(Item::as_value) {
        *value.decor_mut() = previous.decor().clone();
    }
    table.insert(key, Item::Value(value));
}

fn remove_registration(document: &mut DocumentMut, id: &str) -> Result<(), PluginEditError> {
    let mcp = table(document.as_table_mut(), "mcp")?;
    table(mcp, "servers")?.remove(id);
    edit_array(mcp, "default", id, false)?;
    if let Some(projects) = mcp.get_mut("projects").and_then(Item::as_table_like_mut) {
        let keys: Vec<_> = projects.iter().map(|(key, _)| key.to_owned()).collect();
        for key in keys {
            let defaults = table(projects, &key)?;
            edit_array(defaults, "enable", id, false)?;
            edit_array(defaults, "disable", id, false)?;
        }
    }
    Ok(())
}

fn set_member(set: &mut std::collections::BTreeSet<String>, id: &str, present: bool) {
    if present {
        set.insert(id.to_owned());
    } else {
        set.remove(id);
    }
}

fn edit_default(
    document: &mut DocumentMut,
    project: &Path,
    id: &str,
    change: PluginChange,
) -> Result<(), PluginEditError> {
    let mcp = table(document.as_table_mut(), "mcp")?;
    match change {
        PluginChange::Global(on) => edit_array(mcp, "default", id, on),
        PluginChange::Project(choice) => {
            let key = project.to_str().ok_or(PluginEditError::ProjectKey)?;
            let defaults = table(table(mcp, "projects")?, key)?;
            edit_array(defaults, "enable", id, choice == Some(SessionOverride::On))?;
            edit_array(
                defaults,
                "disable",
                id,
                choice == Some(SessionOverride::Off),
            )
        }
        PluginChange::Session(_) => Ok(()),
    }
}

fn table<'a>(
    parent: &'a mut dyn TableLike,
    key: &str,
) -> Result<&'a mut dyn TableLike, PluginEditError> {
    if !parent.contains_key(key) {
        let mut child = Table::new();
        child.set_implicit(true);
        parent.insert(key, Item::Table(child));
    }
    parent
        .get_mut(key)
        .and_then(Item::as_table_like_mut)
        .ok_or(PluginEditError::Document)
}

fn edit_array(
    table: &mut dyn TableLike,
    key: &str,
    id: &str,
    present: bool,
) -> Result<(), PluginEditError> {
    if !present && !table.contains_key(key) {
        return Ok(());
    }
    let array = table
        .entry(key)
        .or_insert_with(|| Item::Value(Value::Array(Array::new())))
        .as_array_mut()
        .ok_or(PluginEditError::Document)?;
    if present {
        if !array.iter().any(|value| value.as_str() == Some(id)) {
            array.push(id);
        }
    } else {
        for index in (0..array.len()).rev() {
            if array.get(index).and_then(Value::as_str) == Some(id) {
                array.remove(index);
            }
        }
    }
    Ok(())
}

fn open_lock(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600).custom_flags(
            (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK)
                .bits()
                .cast_signed(),
        );
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("config lock is not a regular file"));
    }
    Ok(file)
}

fn replace(path: &Path, content: &str) -> io::Result<()> {
    let nonce = getrandom::u64()
        .map_err(|_random| io::Error::other("cannot name temporary config file"))?;
    let temp = path.with_file_name(format!(".config-{nonce:016x}.tmp"));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(&temp)?;
    let saved = file
        .write_all(content.as_bytes())
        .and_then(|()| file.sync_all());
    drop(file);
    let saved = saved.and_then(|()| fs::rename(&temp, path));
    if saved.is_err() {
        let _ = fs::remove_file(temp);
    }
    saved
}

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Component, Path, PathBuf};

use reqwest::Url;
use serde::Deserialize;
use serde::de::IgnoredAny;
use thiserror::Error;

mod account;
mod artifacts;
mod broker;
mod catalog;
mod dispatch;
mod events;
mod grants;
mod http;
mod outcomes;
mod plugins;
mod session;
mod skills;
mod stdio;
pub(crate) mod worker;

#[cfg(test)]
mod tests;

pub use account::{AccountAction, AccountError};
pub use artifacts::ArtifactExportError;
pub(crate) use artifacts::ArtifactStore;
pub use broker::{BrokerError, serve_broker};
pub use events::state::{EventSubscription, EventSubscriptionEdit};
pub use events::turn::EventTurn;
pub use events::{DeliveryMode, EventCatalog, EventError, EventType};
pub use grants::{Grant as WriteGrant, GrantError};
pub use plugins::{
    AccountStatus, PluginChange, PluginEdit, PluginEditError, PluginRow, PluginView, Plugins,
    ReadGrant, SessionOverrides, register_server,
};
pub use session::event_service::serve_events;
pub use session::{EventPollNotice, EventPollReview, ServerStatus};
pub(crate) use session::{McpSession, StartupError};
pub(crate) use skills::{SkillPolicy, is_remote_skill_result};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AuthMethod {
    None,
    Broker,
    #[serde(rename = "oauth")]
    OAuth,
    Bearer,
    XApiKey,
    #[serde(rename = "authorization-apikey")]
    AuthorizationApiKey,
}

impl AuthMethod {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Broker => "broker",
            Self::OAuth => "oauth",
            Self::Bearer => "bearer",
            Self::XApiKey => "x-api-key",
            Self::AuthorizationApiKey => "authorization-apikey",
        }
    }

    fn uses_credentials(self) -> bool {
        !matches!(self, Self::None | Self::Broker)
    }
}

pub struct DiscoveredTool {
    pub name: String,
    pub declared_read: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ToolPolicy {
    ReadOnly,
    ReadWrite,
    Custom(BTreeSet<String>),
}

impl ToolPolicy {
    #[must_use]
    pub fn label(&self) -> &'static str {
        match self {
            Self::ReadOnly => "Read only",
            Self::ReadWrite => "Read & write",
            Self::Custom(_) => "Custom",
        }
    }

    #[must_use]
    pub fn permits(&self, name: &str, read: bool) -> bool {
        match self {
            Self::ReadOnly => read,
            Self::ReadWrite => true,
            Self::Custom(names) => names.contains(name),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Server {
    transport: Transport,
    permissions: Option<ToolPolicy>,
    auth: AuthMethod,
    all_tools: bool,
    events: bool,
    bearer_token_env_var: Option<String>,
    allow_read: BTreeSet<String>,
    binding_revision: Option<String>,
    oauth: Option<Box<OAuthSettings>>,
    tls_ca_pem: Option<Box<str>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Transport {
    Https(Url),
    Stdio { command: String, args: Vec<String> },
}

impl Server {
    pub fn registration(url: &str, auth: AuthMethod) -> Result<Self, PluginEditError> {
        let url = parse_endpoint(url).map_err(PluginEditError::InvalidEndpoint)?;
        Ok(Self::new(Transport::Https(url), auth))
    }

    fn new(transport: Transport, auth: AuthMethod) -> Self {
        Self {
            transport,
            permissions: None,
            auth,
            all_tools: false,
            events: false,
            bearer_token_env_var: None,
            allow_read: BTreeSet::new(),
            binding_revision: None,
            oauth: None,
            tls_ca_pem: None,
        }
    }

    pub fn stdio_registration(command: String, args: Vec<String>) -> Result<Self, PluginEditError> {
        if command.trim().is_empty()
            || command.contains('\0')
            || args.iter().any(|arg| arg.contains('\0'))
        {
            return Err(PluginEditError::InvalidCommand);
        }
        Ok(Self::new(
            Transport::Stdio { command, args },
            AuthMethod::None,
        ))
    }

    pub fn with_permissions(mut self, policy: ToolPolicy) -> Result<Self, PluginEditError> {
        if self.auth == AuthMethod::Broker {
            return Err(PluginEditError::BrokerAllTools);
        }
        self.permissions = Some(policy);
        Ok(self)
    }

    #[must_use]
    pub fn permissions(&self) -> Option<&ToolPolicy> {
        self.permissions.as_ref()
    }

    fn direct_tools(&self) -> bool {
        self.permissions.is_some() || self.all_tools()
    }

    fn permits(&self, tool: &http::WireTool) -> bool {
        self.permissions
            .as_ref()
            .is_none_or(|policy| policy.permits(&tool.name, tool.declared_read()))
    }

    pub fn with_all_tools(mut self) -> Result<Self, PluginEditError> {
        if self.auth == AuthMethod::Broker {
            return Err(PluginEditError::BrokerAllTools);
        }
        self.all_tools = self.url().is_some();
        Ok(self)
    }

    #[must_use]
    pub fn all_tools(&self) -> bool {
        self.all_tools || self.stdio().is_some()
    }

    #[must_use]
    pub fn url(&self) -> Option<&Url> {
        match &self.transport {
            Transport::Https(url) => Some(url),
            Transport::Stdio { .. } => None,
        }
    }

    #[must_use]
    pub fn stdio(&self) -> Option<(&str, &[String])> {
        match &self.transport {
            Transport::Https(_) => None,
            Transport::Stdio { command, args } => Some((command, args)),
        }
    }

    #[must_use]
    pub fn display_target(&self) -> String {
        match &self.transport {
            Transport::Https(url) => url.to_string(),
            Transport::Stdio { command, args } => std::iter::once(command)
                .chain(args)
                .map(|arg| serde_json::Value::from(arg.as_str()).to_string())
                .collect::<Vec<_>>()
                .join(" "),
        }
    }

    /// Register a preconfigured OAuth client. The secret never goes in the browser URL.
    pub fn oauth_registration(
        url: &str,
        client_id: String,
        client_secret: Option<String>,
    ) -> Result<Self, PluginEditError> {
        let mut server = Self::registration(url, AuthMethod::OAuth)?;
        let oauth = OAuthSettings {
            client_id: Some(client_id),
            client_secret: client_secret.map(ClientSecret),
            ..OAuthSettings::default()
        };
        if !oauth.valid() {
            return Err(PluginEditError::InvalidOAuth);
        }
        server.oauth = Some(Box::new(oauth));
        Ok(server)
    }

    pub fn bearer_registration(url: &str, variable: String) -> Result<Self, PluginEditError> {
        let mut server = Self::registration(url, AuthMethod::Bearer)?;
        server.bearer_token_env_var = Some(variable);
        Ok(server)
    }

    #[must_use]
    pub fn auth(&self) -> AuthMethod {
        self.auth
    }

    #[must_use]
    pub fn bearer_token_env_var(&self) -> Option<&str> {
        self.bearer_token_env_var.as_deref()
    }

    #[must_use]
    pub fn has_managed_account(&self) -> bool {
        self.auth.uses_credentials() && self.bearer_token_env_var.is_none()
    }

    fn same_binding(&self, other: &Self) -> bool {
        self.binding_revision == other.binding_revision
            && self.permissions == other.permissions
            && self.all_tools == other.all_tools
            && self.events == other.events
            && self.same_destination(other)
            && self.bearer_token_env_var == other.bearer_token_env_var
            && self.oauth == other.oauth
            && self.tls_ca_pem == other.tls_ca_pem
    }

    pub(super) fn same_destination(&self, other: &Self) -> bool {
        self.transport == other.transport && self.auth == other.auth
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionOverride {
    On,
    Off,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectionSource {
    Session,
    Project,
    ProjectSettings,
    Global,
    DefaultOff,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Selection<'registry> {
    pub id: &'registry str,
    pub server: &'registry Server,
    pub enabled: bool,
    pub source: SelectionSource,
}

#[derive(Debug, Error)]
pub enum LoadError {
    #[error("cannot read MCP registry at {}", .path.display())]
    Read {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("invalid MCP registry at {}: {source}", .path.display())]
    Invalid {
        path: PathBuf,
        #[source]
        source: ConfigError,
    },
}

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("invalid TOML or unsupported MCP fields near line {line}")]
    InvalidToml { line: usize },
    #[error(
        "unsupported MCP table [{table}]; use [mcp.servers.<id>] with a local `command` or an HTTPS `url` and `auth` method"
    )]
    UnsupportedMcpTable { table: &'static str },
    #[error("invalid endpoint for MCP server {id:?}: {reason}")]
    InvalidEndpoint { id: String, reason: &'static str },
    #[error("MCP server {id:?} requires a nonempty command and NUL-free arguments")]
    InvalidCommand { id: String },
    #[error("MCP broker registration {id:?} cannot enable all_tools")]
    BrokerAllTools { id: String },
    #[error("invalid binding revision for MCP server {id:?}")]
    InvalidBindingRevision { id: String },
    #[error(
        "tls_ca_pem for MCP server {id:?} requires none or broker auth and a nonempty PEM of at most 16 KiB"
    )]
    InvalidTlsCa { id: String },
    #[error(
        "bearer_token_env_var for MCP server {id:?} requires bearer auth and a valid environment variable name"
    )]
    InvalidBearerEnv { id: String },
    #[error(
        "invalid OAuth settings for MCP server {id:?}: use oauth auth, a nonempty client ID and a nonempty secret if supplied"
    )]
    InvalidOAuth { id: String },
    #[error("unknown MCP registration in {scope}")]
    UnknownServer { scope: &'static str },
    #[error("MCP project key {project:?} must use the exact canonical session directory")]
    InvalidProjectKey { project: String },
    #[error("MCP project {project:?} both enables and disables server {id:?}")]
    ConflictingProjectDefaults { project: String, id: String },
    #[error("MCP event_poll_floor_ms must be between 100 and 60000")]
    InvalidEventPollFloor,
}

#[derive(Debug, Default, Clone)]
pub struct Registry {
    servers: BTreeMap<String, Server>,
    global_defaults: BTreeSet<String>,
    project_defaults: BTreeMap<String, ProjectDefaults>,
    event_poll_floor_ms: Option<u64>,
    event_worker: Option<events::WorkerConfig>,
}

#[derive(Clone)]
struct PluginConfig {
    registry: Registry,
    project: PathBuf,
    project_settings: Option<BTreeSet<String>>,
    home: Option<PathBuf>,
    overrides: SessionOverrides,
}

#[derive(Deserialize)]
struct HomeConfig {
    #[serde(default)]
    mcp: RegistryConfig,
    #[serde(rename = "mcp_servers")]
    foreign_snake_case: Option<IgnoredAny>,
    #[serde(rename = "mcpServers")]
    foreign_camel_case: Option<IgnoredAny>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RegistryConfig {
    default: BTreeSet<String>,
    servers: BTreeMap<String, ServerConfig>,
    projects: BTreeMap<String, ProjectDefaults>,
    event_poll_floor_ms: Option<u64>,
    event_worker: Option<events::WorkerConfig>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ServerConfig {
    Https(HttpsConfig),
    Stdio(StdioConfig),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StdioConfig {
    command: String,
    permissions: Option<ToolPolicy>,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    events: bool,
    binding_revision: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HttpsConfig {
    url: String,
    permissions: Option<ToolPolicy>,
    auth: AuthMethod,
    bearer_token_env_var: Option<String>,
    binding_revision: Option<String>,
    oauth: Option<Box<OAuthSettings>>,
    tls_ca_pem: Option<Box<str>>,
    #[serde(default)]
    allow_read: BTreeSet<String>,
    #[serde(default)]
    all_tools: bool,
    #[serde(default)]
    events: bool,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct OAuthSettings {
    issuer: Option<String>,
    client_id: Option<String>,
    client_secret: Option<ClientSecret>,
    #[serde(default)]
    scopes: BTreeSet<String>,
}

#[derive(Clone, Deserialize, PartialEq, Eq)]
struct ClientSecret(String);

impl std::fmt::Debug for ClientSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[redacted]")
    }
}

impl OAuthSettings {
    fn valid(&self) -> bool {
        self.client_id
            .as_ref()
            .is_none_or(|id| !id.trim().is_empty())
            && self
                .client_secret
                .as_ref()
                .is_none_or(|secret| self.client_id.is_some() && !secret.0.trim().is_empty())
    }

    fn registration(&self, id: &str) -> crate::auth::mcp::ClientRegistration {
        crate::auth::mcp::ClientRegistration::new(
            id.to_owned(),
            self.client_secret.as_ref().map(|secret| secret.0.clone()),
        )
    }
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ProjectDefaults {
    enable: BTreeSet<String>,
    disable: BTreeSet<String>,
}

impl Registry {
    pub fn load(cupel_home: Option<&Path>) -> Result<Self, LoadError> {
        let Some(home) = cupel_home else {
            return Ok(Self::default());
        };
        let path = home.join("config.toml");
        Self::read(&path).map(|(_, registry)| registry)
    }

    fn read(path: &Path) -> Result<(String, Self), LoadError> {
        let content = match std::fs::read_to_string(path) {
            Ok(content) => content,
            Err(source) if source.kind() == io::ErrorKind::NotFound => String::new(),
            Err(source) => {
                return Err(LoadError::Read {
                    path: path.to_owned(),
                    source,
                });
            }
        };
        let registry = Self::parse(&content).map_err(|source| LoadError::Invalid {
            path: path.to_owned(),
            source,
        })?;
        Ok((content, registry))
    }

    pub fn resolve<'registry>(
        &'registry self,
        canonical_project: &Path,
        session: &BTreeMap<String, SessionOverride>,
    ) -> Result<Vec<Selection<'registry>>, ConfigError> {
        self.resolve_with_project_settings(canonical_project, session, None)
    }

    /// Preview startup defaults without opening a session or contacting any server.
    pub fn defaults_for_project(
        &self,
        canonical_project: &Path,
    ) -> Result<Vec<Selection<'_>>, ConfigError> {
        let (settings, _) = crate::settings::load_project_settings(canonical_project);
        // As at startup, malformed project settings do not override the registry.
        let defaults = settings.project_mcp_defaults().ok().flatten();
        self.resolve_with_project_settings(canonical_project, &BTreeMap::new(), defaults.as_ref())
    }

    fn resolve_with_project_settings<'registry>(
        &'registry self,
        canonical_project: &Path,
        session: &BTreeMap<String, SessionOverride>,
        project_settings: Option<&BTreeSet<String>>,
    ) -> Result<Vec<Selection<'registry>>, ConfigError> {
        self.validate_ids(session.keys(), "session overrides")?;
        let mut selections = Vec::with_capacity(self.servers.len());
        for (id, server) in &self.servers {
            let (enabled, source) =
                self.selection(id, canonical_project, session, project_settings);
            selections.push(Selection {
                id,
                server,
                enabled,
                source,
            });
        }
        Ok(selections)
    }

    fn selection(
        &self,
        id: &str,
        project: &Path,
        session: &BTreeMap<String, SessionOverride>,
        project_settings: Option<&BTreeSet<String>>,
    ) -> (bool, SelectionSource) {
        let project_choice = project
            .to_str()
            .and_then(|key| self.project_defaults.get(key))
            .and_then(|defaults| defaults.choice(id));
        if let Some(choice) = session.get(id) {
            (*choice == SessionOverride::On, SelectionSource::Session)
        } else if let Some(choice) = project_choice {
            (choice == SessionOverride::On, SelectionSource::Project)
        } else if let Some(defaults) = project_settings {
            (defaults.contains(id), SelectionSource::ProjectSettings)
        } else if self.global_defaults.contains(id) {
            (true, SelectionSource::Global)
        } else {
            (false, SelectionSource::DefaultOff)
        }
    }

    fn parse(content: &str) -> Result<Self, ConfigError> {
        let home: HomeConfig = toml::from_str(content).map_err(|error: toml::de::Error| {
            let offset = error.span().map_or(0, |span| span.start);
            let line = content
                .bytes()
                .take(offset)
                .filter(|&byte| byte == b'\n')
                .count()
                + 1;
            ConfigError::InvalidToml { line }
        })?;
        if home.foreign_snake_case.is_some() {
            return Err(ConfigError::UnsupportedMcpTable {
                table: "mcp_servers",
            });
        }
        if home.foreign_camel_case.is_some() {
            return Err(ConfigError::UnsupportedMcpTable {
                table: "mcpServers",
            });
        }

        let mcp = home.mcp;
        if mcp
            .event_poll_floor_ms
            .is_some_and(|floor| !(100..=60_000).contains(&floor))
        {
            return Err(ConfigError::InvalidEventPollFloor);
        }
        let mut registry = Self {
            servers: BTreeMap::new(),
            global_defaults: mcp.default,
            project_defaults: mcp.projects,
            event_poll_floor_ms: mcp.event_poll_floor_ms,
            event_worker: mcp.event_worker,
        };
        for (id, config) in mcp.servers {
            let server = match config {
                ServerConfig::Stdio(local) => {
                    let mut server = Server::stdio_registration(local.command, local.args)
                        .map_err(|_invalid| ConfigError::InvalidCommand { id: id.clone() })?;
                    server.binding_revision = local.binding_revision;
                    server.permissions = local.permissions;
                    server.events = local.events;
                    server
                }
                ServerConfig::Https(remote) => {
                    let url = parse_endpoint(&remote.url).map_err(|reason| {
                        ConfigError::InvalidEndpoint {
                            id: id.clone(),
                            reason,
                        }
                    })?;
                    if (remote.all_tools || remote.permissions.is_some())
                        && remote.auth == AuthMethod::Broker
                    {
                        return Err(ConfigError::BrokerAllTools { id });
                    }
                    Server {
                        transport: Transport::Https(url),
                        permissions: remote.permissions,
                        auth: remote.auth,
                        all_tools: remote.all_tools,
                        events: remote.events && remote.auth != AuthMethod::Broker,
                        bearer_token_env_var: remote.bearer_token_env_var,
                        allow_read: remote.allow_read,
                        binding_revision: remote.binding_revision,
                        oauth: remote.oauth,
                        tls_ca_pem: remote.tls_ca_pem,
                    }
                }
            };
            if server.binding_revision.as_ref().is_some_and(|revision| {
                revision.len() != 16
                    || !revision
                        .bytes()
                        .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
            }) {
                return Err(ConfigError::InvalidBindingRevision { id });
            }
            if server.tls_ca_pem.as_ref().is_some_and(|pem| {
                server.auth.uses_credentials() || pem.trim().is_empty() || pem.len() > 16 * 1024
            }) {
                return Err(ConfigError::InvalidTlsCa { id });
            }
            if server.bearer_token_env_var.as_deref().is_some_and(|name| {
                server.auth != AuthMethod::Bearer
                    || name.is_empty()
                    || !name.bytes().enumerate().all(|(i, b)| {
                        b == b'_' || b.is_ascii_alphabetic() || (i > 0 && b.is_ascii_digit())
                    })
            }) {
                return Err(ConfigError::InvalidBearerEnv { id });
            }
            if server
                .oauth
                .as_ref()
                .is_some_and(|oauth| server.auth != AuthMethod::OAuth || !oauth.valid())
            {
                return Err(ConfigError::InvalidOAuth { id });
            }
            registry.servers.insert(id, server);
        }
        registry.validate_ids(registry.global_defaults.iter(), "global defaults")?;
        for (project, defaults) in &registry.project_defaults {
            if !has_canonical_spelling(Path::new(project)) {
                return Err(ConfigError::InvalidProjectKey {
                    project: project.clone(),
                });
            }
            registry.validate_ids(defaults.enable.union(&defaults.disable), "project defaults")?;
            if let Some(id) = defaults.enable.intersection(&defaults.disable).next() {
                return Err(ConfigError::ConflictingProjectDefaults {
                    project: project.clone(),
                    id: id.clone(),
                });
            }
        }
        Ok(registry)
    }

    fn validate_ids<'ids>(
        &self,
        mut ids: impl Iterator<Item = &'ids String>,
        scope: &'static str,
    ) -> Result<(), ConfigError> {
        if ids.any(|id| !self.servers.contains_key(id)) {
            return Err(ConfigError::UnknownServer { scope });
        }
        Ok(())
    }
}

impl ProjectDefaults {
    fn choice(&self, id: &str) -> Option<SessionOverride> {
        if self.enable.contains(id) {
            Some(SessionOverride::On)
        } else if self.disable.contains(id) {
            Some(SessionOverride::Off)
        } else {
            None
        }
    }
}

fn has_canonical_spelling(path: &Path) -> bool {
    path.is_absolute()
        && path
            .components()
            .all(|component| !matches!(component, Component::CurDir | Component::ParentDir))
        && path.components().collect::<PathBuf>().as_os_str() == path.as_os_str()
}

pub(crate) fn parse_endpoint(input: &str) -> Result<Url, &'static str> {
    let Some((scheme, rest)) = input.split_once("://") else {
        return Err("expected an absolute HTTPS URL");
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if !scheme.eq_ignore_ascii_case("https") || authority.is_empty() {
        return Err("expected an absolute HTTPS URL");
    }
    if input.contains('$') {
        return Err("use a literal endpoint URL and percent-encode any dollar signs");
    }
    if input.contains('\\')
        || input
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return Err("whitespace, control characters, and backslashes must be percent-encoded");
    }
    let Ok(url) = Url::parse(input) else {
        return Err("expected a valid HTTPS URL");
    };
    if authority.contains('@') || url.fragment().is_some() {
        return Err("userinfo and fragments are not allowed");
    }
    let mut seen = BTreeSet::new();
    for (key, value) in url.query_pairs() {
        let valid = match key.as_ref() {
            "project_ref" => {
                !value.is_empty()
                    && value
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
            }
            "read_only" => matches!(value.as_ref(), "true" | "false"),
            _ => false,
        };
        if !valid || !seen.insert(key) {
            return Err(
                "only single project_ref and read_only selectors with valid values are allowed",
            );
        }
    }
    if url.query().is_some() && seen.is_empty() {
        return Err("empty query strings are not allowed");
    }
    Ok(url)
}

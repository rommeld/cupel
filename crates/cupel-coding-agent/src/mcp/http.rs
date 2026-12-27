use std::borrow::Cow;
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use reqwest::header::{ACCEPT, CONTENT_TYPE, HeaderMap, HeaderValue};
use reqwest::{Client, Request, Response, StatusCode, Url};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;

use cupel_core::sse::{ServerSentEvent, SseDecoder};

use crate::auth::mcp::AuthError;
use crate::mcp::account::Account;
use crate::mcp::events::{self, Capability, EventError};
use crate::mcp::grants::{GrantAccount, fingerprint};
use crate::mcp::outcomes::CallOutcomes;
use crate::mcp::stdio::StdioConnection;
use crate::mcp::worker::RunError;

pub(super) const MODERN_VERSION: &str = "2026-07-28";
pub(super) const BROKER_EXTENSION: &str = "com.cupel/approval-broker";
pub(super) const CATALOG_REVISION_EXTENSION: &str = "com.cupel/catalog-revision";
pub(super) const LEGACY_VERSIONS: [&str; 3] = ["2025-11-25", "2025-06-18", "2025-03-26"];
pub(super) const MAX_REPLY_BYTES: usize = 256 * 1024;
const MAX_PAGES: usize = 8;
const MAX_TOOL_CATALOG_BYTES: usize = MAX_PAGES * MAX_REPLY_BYTES;
const MAX_TOOLS: usize = 128;
const MAX_CURSOR_BYTES: usize = 1024;
const MAX_TITLE_CHARS: usize = 96;
const SESSION_ID: &str = "mcp-session-id";
const PROTOCOL_VERSION: &str = "mcp-protocol-version";

#[derive(Debug, Error)]
pub(super) enum DiscoveryError {
    #[error("the MCP endpoint requires sign-in")]
    AuthenticationRequired,
    #[error("authenticated MCP request failed: {0}")]
    Account(#[source] AuthError),
    #[error("cannot reach the MCP endpoint")]
    Transport(#[source] reqwest::Error),
    #[error("local MCP process I/O failed: {0}")]
    Stdio(#[from] std::io::Error),
    #[error("MCP endpoint returned HTTP {0}")]
    Status(StatusCode),
    #[error("MCP endpoint does not advertise Cupel broker approval")]
    BrokerRequired,
    #[error("MCP server rejected the request (JSON-RPC code {0})")]
    Rpc(i64),
    #[error("MCP server does not support a compatible protocol version")]
    Version,
    #[error("invalid MCP response")]
    InvalidReply,
    #[error("MCP discovery requires a complete result")]
    UnsupportedResultType,
    #[error("MCP response exceeds the byte limit")]
    ReplyLimit,
    #[error("MCP {method} response exceeds the {limit}-byte limit")]
    DiscoveryReplyLimit { method: &'static str, limit: usize },
    #[error("MCP tool catalog exceeds the pagination limit")]
    CatalogLimit,
    #[error("MCP tools/list catalog exceeds the {MAX_TOOL_CATALOG_BYTES}-byte limit")]
    CatalogByteLimit,
}

impl DiscoveryError {
    fn for_discovery(self, method: &'static str, limit: usize) -> Self {
        match self {
            Self::ReplyLimit => Self::DiscoveryReplyLimit { method, limit },
            other => other,
        }
    }
}

fn transport_error(error: reqwest::Error) -> DiscoveryError {
    DiscoveryError::Transport(error.without_url())
}

pub(super) fn client(tls_ca_pem: Option<&str>) -> Result<Client, reqwest::Error> {
    let mut builder = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never());
    if let Some(pem) = tls_ca_pem {
        let ca = reqwest::Certificate::from_pem(pem.as_bytes())?;
        builder = builder.tls_certs_only([ca]);
    }
    builder.build().map_err(reqwest::Error::without_url)
}

#[derive(Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct WireTool {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub input_schema: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<Value>,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub annotations: Value,
    #[serde(skip)]
    pub definition: String,
}

impl WireTool {
    pub(super) fn declared_read(&self) -> bool {
        self.read_only()
            && self
                .annotations
                .get("destructiveHint")
                .is_none_or(|value| value == false)
    }

    pub(super) fn read_only(&self) -> bool {
        self.annotations["readOnlyHint"] == true
            && self.name.bytes().all(|byte| byte.is_ascii_graphic())
    }

    fn from_definition(definition: Value) -> Option<Self> {
        let input = definition.get("inputSchema")?;
        if !is_schema_object(input)
            || input["type"] != "object"
            || definition
                .get("outputSchema")
                .is_some_and(|output| !is_schema_object(output))
        {
            return None;
        }
        let mut tool = Self::deserialize(&definition).ok()?;
        tool.definition = fingerprint(definition);
        (!tool.name.is_empty() && tool.name.len() <= 128).then_some(tool)
    }
}

fn is_schema_object(schema: &Value) -> bool {
    schema.is_object() && schema.get("$schema").is_none_or(Value::is_string)
}

#[derive(Default)]
pub(super) struct DiscoveredTools {
    pub tools: Vec<WireTool>,
    pub invalid_count: usize,
    pub remote_revision: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ToolPage {
    tools: Vec<Value>,
    next_cursor: Option<String>,
}

enum Protocol {
    Modern,
    Legacy {
        version: &'static str,
        session: Option<HeaderValue>,
    },
}

#[derive(Clone, Copy)]
pub(super) enum HttpAccess {
    Limited,
    AllTools,
    Broker,
}

pub(super) enum Connection {
    Http(Box<HttpConnection>),
    Stdio {
        transport: StdioConnection,
        title: String,
    },
}

pub(super) struct HttpConnection {
    client: Client,
    endpoint: Url,
    account: Option<Account>,
    access: HttpAccess,
    protocol: Protocol,
    next_id: AtomicU32,
    title: Option<String>,
    supports_skills: bool,
    supports_catalog_revision: bool,
    events_opt_in: bool,
    events: Option<Capability>,
}

impl Connection {
    pub(super) fn endpoint(&self) -> Option<&Url> {
        match self {
            Self::Http(http) => Some(&http.endpoint),
            Self::Stdio { .. } => None,
        }
    }

    pub(super) fn supports_skills(&self) -> bool {
        matches!(self, Self::Http(http) if http.supports_skills)
    }

    pub(super) fn events(&self) -> Option<Capability> {
        match self {
            Self::Http(http) => http.events,
            Self::Stdio { transport, .. } => transport.events(),
        }
    }

    pub(super) async fn event_request(
        &self,
        method: &str,
        params: Value,
        headers: HeaderMap,
        permits: impl Fn() -> bool,
    ) -> Result<Value, EventError> {
        if self.events().is_none() {
            return Err(EventError::Unavailable);
        }
        let result = match self {
            Self::Http(http) => {
                let id = http.next_id.fetch_add(1, Ordering::Relaxed);
                let mut request = http.prepare_post(method, Some(id), params)?;
                request.headers_mut().extend(headers);
                let response = http.send(request, permits).await?;
                let status = response.status();
                if matches!(
                    status,
                    StatusCode::UNAUTHORIZED
                        | StatusCode::FORBIDDEN
                        | StatusCode::TOO_MANY_REQUESTS
                ) || !(status.is_success()
                    || status.is_client_error()
                    || status.is_server_error())
                {
                    return Err(DiscoveryError::Status(status).into());
                }
                let result = read_reply_body(response, id, MAX_REPLY_BYTES).await;
                match result {
                    Err(error @ DiscoveryError::Rpc(-32024)) => return Err(error.into()),
                    _ if status.is_server_error() => return Err(EventError::Http(status)),
                    Err(error @ DiscoveryError::Rpc(_)) => return Err(error.into()),
                    _ if !status.is_success() => return Err(EventError::Http(status)),
                    other => other?,
                }
            }
            Self::Stdio { transport, .. } => {
                if !permits() {
                    return Err(EventError::Unavailable);
                }
                transport.request(method, params).await?
            }
        };
        if result["resultType"] != "complete"
            && !(method == "events/unsubscribe" && result == json!({}))
        {
            return Err(DiscoveryError::UnsupportedResultType.into());
        }
        Ok(result)
    }

    pub(super) fn account_current(&self) -> bool {
        match self {
            Self::Http(http) => http.account.as_ref().is_none_or(Account::current),
            Self::Stdio { .. } => true,
        }
    }

    pub(super) fn grant_account(&self) -> Option<GrantAccount<'_>> {
        let Self::Http(http) = self else { return None };
        match &http.account {
            None => Some(GrantAccount::Anonymous),
            Some(account) => account.grant_generation().map(GrantAccount::Authenticated),
        }
    }

    pub(super) fn display_title(&self) -> &str {
        match self {
            Self::Http(http) => http
                .title
                .as_deref()
                .or_else(|| http.endpoint.host_str())
                .unwrap_or("MCP server"),
            Self::Stdio { title, .. } => title,
        }
    }

    pub(super) async fn discover_stdio(
        command: &str,
        args: &[String],
        cwd: &Path,
        events: bool,
    ) -> Result<(Self, DiscoveredTools), DiscoveryError> {
        let (transport, title, has_tools) =
            StdioConnection::connect(command, args, cwd, events).await?;
        let connection = Self::Stdio { transport, title };
        let tools = if has_tools {
            connection.list_tools().await?
        } else {
            DiscoveredTools::default()
        };
        Ok((connection, tools))
    }

    pub(super) async fn discover(
        client: Client,
        endpoint: Url,
        account: Option<Account>,
    ) -> Result<(Self, DiscoveredTools), DiscoveryError> {
        Self::discover_with_access(client, endpoint, account, HttpAccess::Limited, false).await
    }

    pub(super) async fn discover_with_access(
        client: Client,
        endpoint: Url,
        account: Option<Account>,
        access: HttpAccess,
        events_opt_in: bool,
    ) -> Result<(Self, DiscoveredTools), DiscoveryError> {
        let mut connection = HttpConnection::new(client, endpoint, account);
        connection.access = access;
        connection.events_opt_in = events_opt_in && !matches!(access, HttpAccess::Broker);
        let discovery = connection.open().await?;
        let server_info = match connection.protocol {
            Protocol::Modern => &discovery["_meta"]["io.modelcontextprotocol/serverInfo"],
            Protocol::Legacy { .. } => &discovery["serverInfo"],
        };
        connection.title = server_info["title"].as_str().and_then(sanitize_title);
        let Some(capabilities) = discovery.get("capabilities").and_then(Value::as_object) else {
            return Err(DiscoveryError::InvalidReply);
        };
        let supports_broker = matches!(connection.protocol, Protocol::Modern)
            && discovery["capabilities"]["extensions"][BROKER_EXTENSION]["version"] == 1;
        if matches!(access, HttpAccess::Broker) && !supports_broker {
            return Err(DiscoveryError::BrokerRequired);
        }
        if connection.events_opt_in && matches!(connection.protocol, Protocol::Modern) {
            connection.events = Capability::from_discovery(&discovery);
        }
        connection.supports_catalog_revision = matches!(connection.protocol, Protocol::Modern)
            && discovery["capabilities"]["extensions"][CATALOG_REVISION_EXTENSION]["version"] == 1;
        connection.supports_skills = matches!(connection.protocol, Protocol::Modern)
            && discovery["capabilities"]["resources"].is_object()
            && discovery["capabilities"]["extensions"]["io.modelcontextprotocol/skills"]
                .is_object();
        let connection = Self::Http(Box::new(connection));
        let tools = if capabilities.contains_key("tools") {
            connection.list_tools().await?
        } else {
            DiscoveredTools::default()
        };
        Ok((connection, tools))
    }

    #[cfg(test)]
    pub(super) fn new(client: Client, endpoint: Url, account: Option<Account>) -> Self {
        Self::Http(Box::new(HttpConnection::new(client, endpoint, account)))
    }

    pub(super) async fn list_tools(&self) -> Result<DiscoveredTools, DiscoveryError> {
        self.list_tools_if_changed(None)
            .await?
            .ok_or(DiscoveryError::InvalidReply)
    }

    /// `None` confirms that the remote revision still covers the entire pinned catalog.
    pub(super) async fn list_tools_if_changed(
        &self,
        known: Option<&str>,
    ) -> Result<Option<DiscoveredTools>, DiscoveryError> {
        let mut catalog = DiscoveredTools::default();
        let mut names = BTreeSet::new();
        let mut cursors = BTreeSet::new();
        let mut params = json!({});
        let versioned = matches!(self, Self::Http(http) if http.supports_catalog_revision);
        if versioned && let Some(known) = known {
            params["_meta"][CATALOG_REVISION_EXTENSION] = json!({"ifRevision":known});
        }
        let access = match self {
            Self::Http(http) => http.access,
            Self::Stdio { .. } => HttpAccess::AllTools,
        };
        let direct = matches!(access, HttpAccess::AllTools);
        let broker = matches!(access, HttpAccess::Broker);
        // A broker can need more pages to repack a bounded upstream catalog.
        let page_limit = if broker { MAX_TOOLS } else { MAX_PAGES };
        let reply_limit = if direct {
            MAX_TOOL_CATALOG_BYTES
        } else {
            MAX_REPLY_BYTES
        };
        let mut catalog_bytes = MAX_TOOL_CATALOG_BYTES;
        let mut pages = 0;
        loop {
            pages += 1;
            let result = match self {
                Self::Http(http) => {
                    let (id, response) = http.request("tools/list", params).await?;
                    read_reply(response, id, "tools/list", reply_limit).await?
                }
                Self::Stdio { transport, .. } => transport.request("tools/list", params).await?,
            };
            if versioned {
                let metadata = &result["_meta"][CATALOG_REVISION_EXTENSION];
                let revision = metadata["revision"]
                    .as_str()
                    .filter(|revision| {
                        !revision.is_empty()
                            && revision.len() <= 128
                            && revision.bytes().all(|byte| byte.is_ascii_graphic())
                    })
                    .ok_or(DiscoveryError::InvalidReply)?;
                match metadata.get("unchanged").and_then(Value::as_bool) {
                    Some(true)
                        if pages == 1
                            && known == Some(revision)
                            && result.get("tools").is_none()
                            && result.get("nextCursor").is_none() =>
                    {
                        return Ok(None);
                    }
                    Some(false) => {}
                    None if metadata.get("unchanged").is_none() => {}
                    _ => return Err(DiscoveryError::InvalidReply),
                }
                match catalog.remote_revision.as_deref() {
                    None => catalog.remote_revision = Some(revision.to_owned()),
                    Some(initial) if initial == revision => {}
                    Some(_) => return Err(DiscoveryError::InvalidReply),
                }
            }
            if direct || broker {
                // Repacking adds broker envelopes and cursors, not tool data.
                let data = if broker { &result["tools"] } else { &result };
                catalog_bytes = catalog_bytes
                    .checked_sub(data.to_string().len())
                    .ok_or(DiscoveryError::CatalogByteLimit)?;
            }
            let Ok(page) = serde_json::from_value::<ToolPage>(result) else {
                return Err(DiscoveryError::InvalidReply);
            };
            let seen = catalog.tools.len() + catalog.invalid_count;
            if !direct && page.tools.len() > MAX_TOOLS - seen {
                return Err(DiscoveryError::CatalogLimit);
            }
            for definition in page.tools {
                let Some(tool) = WireTool::from_definition(definition) else {
                    catalog.invalid_count += 1;
                    continue;
                };
                if !names.insert(tool.name.clone()) {
                    return Err(DiscoveryError::InvalidReply);
                }
                catalog.tools.push(tool);
            }
            let Some(cursor) = page.next_cursor else {
                catalog
                    .tools
                    .sort_by(|left, right| left.name.cmp(&right.name));
                return Ok(Some(catalog));
            };
            if cursor.is_empty()
                || cursor.len() > MAX_CURSOR_BYTES
                || !cursors.insert(cursor.clone())
            {
                return Err(DiscoveryError::InvalidReply);
            }
            if !direct && pages >= page_limit {
                return Err(DiscoveryError::CatalogLimit);
            }
            params = json!({"cursor": cursor});
        }
    }

    pub(super) async fn skill_request(
        &self,
        method: &str,
        params: Value,
        limit: usize,
    ) -> Result<Value, DiscoveryError> {
        let Self::Http(http) = self else {
            return Err(DiscoveryError::InvalidReply);
        };
        if !http.supports_skills {
            return Err(DiscoveryError::InvalidReply);
        }
        let (id, response) = http.request(method, params).await?;
        let status = response.status();
        if !(status.is_success() || status.is_client_error() || status.is_server_error()) {
            return Err(DiscoveryError::Status(status));
        }
        let result = read_reply_body(response, id, limit).await?;
        if !status.is_success() {
            return Err(DiscoveryError::Status(status));
        }
        if result["resultType"] != "complete" {
            return Err(DiscoveryError::UnsupportedResultType);
        }
        Ok(result)
    }

    #[cfg(test)]
    pub(super) async fn call(
        &self,
        name: &str,
        args: Value,
        outcomes: &CallOutcomes,
    ) -> Result<Value, RunError> {
        self.call_at_revision(name, args, None, outcomes, || true)
            .await
    }

    pub(super) async fn call_at_revision(
        &self,
        name: &str,
        args: Value,
        revision: Option<&str>,
        outcomes: &CallOutcomes,
        permits: impl Fn() -> bool,
    ) -> Result<Value, RunError> {
        let mut params = json!({"name": name, "arguments": args});
        let http = match self {
            Self::Http(http) => http,
            Self::Stdio { transport, .. } => {
                if !permits() {
                    return Err(RunError::RequestNotSent);
                }
                return outcomes
                    .dispatch(async {
                        transport
                            .request("tools/call", params)
                            .await
                            .map_err(|error| match error {
                                DiscoveryError::Rpc(code) => RunError::RemoteRejected(code),
                                _ => RunError::RemoteReply,
                            })
                    })
                    .await;
            }
        };
        if let Some(revision) = revision {
            params["_meta"][CATALOG_REVISION_EXTENSION] = json!({"ifRevision":revision});
        }
        let id = http.next_id.fetch_add(1, Ordering::Relaxed);
        let request = http
            .prepare_post("tools/call", Some(id), params)
            .map_err(|_error| RunError::RequestNotSent)?;
        outcomes
            .dispatch(async {
                let response = http
                    .send(request, permits)
                    .await
                    .map_err(|error| match error {
                        DiscoveryError::AuthenticationRequired => RunError::RequestNotSent,
                        _ => RunError::RemoteReply,
                    })?;
                let status = response.status();
                if !(status.is_success() || status.is_client_error() || status.is_server_error()) {
                    return Err(RunError::RemoteReply);
                }
                match read_reply_body(response, id, MAX_REPLY_BYTES).await {
                    Ok(result) if status.is_success() => Ok(result),
                    Err(DiscoveryError::Rpc(code)) => Err(RunError::RemoteRejected(code)),
                    _ => Err(RunError::RemoteReply),
                }
            })
            .await
    }
}

impl HttpConnection {
    pub(super) async fn open_stream(
        &self,
        params: Value,
        headers: HeaderMap,
        permits: impl Fn() -> bool,
    ) -> Result<(u32, Response), EventError> {
        if self.events.is_none() {
            return Err(EventError::Unavailable);
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut request = self.prepare_post("events/stream", Some(id), params)?;
        request.headers_mut().extend(headers);
        let response = self.send(request, permits).await?;
        let status = response.status();
        if !status.is_success() {
            if status.is_server_error()
                && matches!(
                    read_reply_body(response, id, MAX_REPLY_BYTES).await,
                    Err(DiscoveryError::Rpc(-32024))
                )
            {
                return Err(EventError::Rejected(-32024));
            }
            return Err(EventError::Http(status));
        }
        let mime = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(';').next())
            .map(str::trim);
        if !mime.is_some_and(|s| s.eq_ignore_ascii_case("text/event-stream")) {
            read_reply_body(response, id, MAX_REPLY_BYTES).await?;
            return Err(EventError::InvalidReply);
        }
        Ok((id, response))
    }

    fn new(client: Client, endpoint: Url, account: Option<Account>) -> Self {
        Self {
            client,
            endpoint,
            account,
            access: HttpAccess::Limited,
            protocol: Protocol::Modern,
            next_id: AtomicU32::new(1),
            title: None,
            supports_skills: false,
            supports_catalog_revision: false,
            events_opt_in: false,
            events: None,
        }
    }

    async fn open(&mut self) -> Result<Value, DiscoveryError> {
        let (id, response) = self.request("server/discover", json!({})).await?;
        let status = response.status();
        if status.is_success() {
            let discovery = match read_reply(response, id, "server/discover", MAX_REPLY_BYTES).await
            {
                Err(DiscoveryError::Rpc(-32601)) if status == StatusCode::OK => {
                    return self.initialize(LEGACY_VERSIONS[0]).await;
                }
                reply => reply?,
            };
            let supported = discovery["supportedVersions"].as_array();
            if !supported.is_some_and(|versions| versions.iter().any(|v| v == MODERN_VERSION)) {
                return Err(DiscoveryError::Version);
            }
            return Ok(discovery);
        }
        if !matches!(status, StatusCode::BAD_REQUEST | StatusCode::NOT_FOUND) {
            return Err(DiscoveryError::Status(status));
        }

        let body = read_bytes(response, MAX_REPLY_BYTES)
            .await
            .map_err(|error| error.for_discovery("server/discover", MAX_REPLY_BYTES))?;
        let decoded = serde_json::from_slice::<Value>(&body).ok();
        let error = decoded
            .as_ref()
            .filter(|body| body["jsonrpc"] == "2.0")
            .map(|body| &body["error"]);
        let version = match error.and_then(|error| error["code"].as_i64()) {
            Some(-32022) => {
                let supported = error.and_then(|error| error["data"]["supported"].as_array());
                LEGACY_VERSIONS
                    .iter()
                    .copied()
                    .find(|version| {
                        supported
                            .is_some_and(|versions| versions.iter().any(|entry| entry == *version))
                    })
                    .ok_or(DiscoveryError::Version)?
            }
            Some(code @ (-32020 | -32021)) => return Err(DiscoveryError::Rpc(code)),
            _ => LEGACY_VERSIONS[0],
        };
        self.initialize(version).await
    }

    async fn initialize(&mut self, requested: &'static str) -> Result<Value, DiscoveryError> {
        self.protocol = Protocol::Legacy {
            version: requested,
            session: None,
        };
        let (id, response) = self
            .request(
                "initialize",
                json!({
                    "protocolVersion": requested, "capabilities": {}, "clientInfo": client_info(),
                }),
            )
            .await?;
        let session = response
            .headers()
            .get(SESSION_ID)
            .cloned()
            .map(check_session_id)
            .transpose()?;
        let info = read_reply(response, id, "initialize", MAX_REPLY_BYTES).await?;
        let version = LEGACY_VERSIONS
            .iter()
            .copied()
            .find(|version| info["protocolVersion"] == *version)
            .ok_or(DiscoveryError::Version)?;
        self.protocol = Protocol::Legacy { version, session };
        let status = self
            .post("notifications/initialized", None, json!({}))
            .await?
            .status();
        if status != StatusCode::ACCEPTED {
            return Err(DiscoveryError::Status(status));
        }
        Ok(info)
    }

    async fn request(
        &self,
        method: &str,
        params: Value,
    ) -> Result<(u32, Response), DiscoveryError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let response = self.post(method, Some(id), params).await?;
        Ok((id, response))
    }

    async fn post(
        &self,
        method: &str,
        id: Option<u32>,
        params: Value,
    ) -> Result<Response, DiscoveryError> {
        let request = self.prepare_post(method, id, params)?;
        let response = self.send(request, || true).await?;
        if response.status() == StatusCode::UNAUTHORIZED {
            return Err(DiscoveryError::AuthenticationRequired);
        }
        Ok(response)
    }

    async fn send(
        &self,
        request: Request,
        permits: impl Fn() -> bool,
    ) -> Result<Response, DiscoveryError> {
        if let Some(account) = &self.account {
            return account
                .send(request, permits, async |request| {
                    self.client
                        .execute(request)
                        .await
                        .map_err(|_transport| AuthError::ResponseLost)
                })
                .await
                .map_err(|error| match error {
                    AuthError::SignInRequired | AuthError::Changed => {
                        DiscoveryError::AuthenticationRequired
                    }
                    other => DiscoveryError::Account(other),
                });
        }
        if !permits() {
            return Err(DiscoveryError::AuthenticationRequired);
        }
        self.client.execute(request).await.map_err(transport_error)
    }

    fn prepare_post(
        &self,
        method: &str,
        id: Option<u32>,
        mut params: Value,
    ) -> Result<Request, DiscoveryError> {
        let mut request = self
            .client
            .post(self.endpoint.clone())
            .header(ACCEPT, "application/json, text/event-stream");
        match &self.protocol {
            Protocol::Modern => {
                let catalog_revision = params["_meta"][CATALOG_REVISION_EXTENSION].take();
                params["_meta"] = request_metadata(self.events_opt_in);
                if !catalog_revision.is_null() {
                    params["_meta"][CATALOG_REVISION_EXTENSION] = catalog_revision;
                }
                request = request
                    .header(PROTOCOL_VERSION, MODERN_VERSION)
                    .header("mcp-method", method);
                let name_field = match method {
                    "tools/call" | "prompts/get" | "events/poll" | "events/stream"
                    | "events/subscribe" | "events/unsubscribe" => Some("name"),
                    "resources/read" => Some("uri"),
                    _ => None,
                };
                if let Some(field) = name_field {
                    let name = params[field].as_str().ok_or(DiscoveryError::InvalidReply)?;
                    request = request.header("mcp-name", encode_mcp_name(name).as_ref());
                }
            }
            Protocol::Legacy { version, session } => {
                if method != "initialize" {
                    request = request.header(PROTOCOL_VERSION, *version);
                }
                if let Some(session) = session {
                    request = request.header(SESSION_ID, session.clone());
                }
            }
        }
        let mut message = json!({"jsonrpc": "2.0", "method": method, "params": params});
        if let Some(id) = id {
            message["id"] = json!(id);
        }
        request.json(&message).build().map_err(transport_error)
    }
}

pub(super) fn encode_mcp_name(value: &str) -> Cow<'_, str> {
    const PREFIX: &str = "=?base64?";
    const SUFFIX: &str = "?=";

    let matches_sentinel = value.starts_with(PREFIX) && value.ends_with(SUFFIX);
    let plain_ascii = value.trim_matches([' ', '\t']) == value
        && value
            .bytes()
            .all(|byte| matches!(byte, b'\t' | b' '..=b'~'));
    if plain_ascii && !matches_sentinel {
        Cow::Borrowed(value)
    } else {
        Cow::Owned(format!("{PREFIX}{}{SUFFIX}", STANDARD.encode(value)))
    }
}

pub(super) fn sanitize_title(title: &str) -> Option<String> {
    let title: String = title.chars().take(MAX_TITLE_CHARS)
        .filter(|ch| !matches!(ch, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
        .map(|ch| if ch.is_control() || ch.is_whitespace() { ' ' } else { ch })
        .collect();
    let title = title.trim();
    (!title.is_empty()).then(|| title.to_owned())
}

pub(super) fn request_metadata(events_opt_in: bool) -> Value {
    let mut metadata = json!({
        "io.modelcontextprotocol/protocolVersion": MODERN_VERSION,
        "io.modelcontextprotocol/clientInfo": client_info(),
        "io.modelcontextprotocol/clientCapabilities": {},
    });
    if events_opt_in {
        metadata["io.modelcontextprotocol/clientCapabilities"]["extensions"][events::EXTENSION] =
            json!({});
    }
    metadata
}

pub(super) fn client_info() -> Value {
    json!({"name": "cupel", "version": env!("CARGO_PKG_VERSION")})
}

fn check_session_id(mut session: HeaderValue) -> Result<HeaderValue, DiscoveryError> {
    let id = session.as_bytes();
    if id.is_empty() || id.len() > 256 || !id.iter().all(u8::is_ascii_graphic) {
        return Err(DiscoveryError::InvalidReply);
    }
    session.set_sensitive(true);
    Ok(session)
}

async fn read_bytes(mut response: Response, limit: usize) -> Result<Vec<u8>, DiscoveryError> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(transport_error)? {
        if chunk.len() > limit - bytes.len() {
            return Err(DiscoveryError::ReplyLimit);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

async fn read_reply(
    response: Response,
    id: u32,
    method: &'static str,
    limit: usize,
) -> Result<Value, DiscoveryError> {
    if !response.status().is_success() {
        return Err(DiscoveryError::Status(response.status()));
    }
    read_reply_body(response, id, limit)
        .await
        .map_err(|error| error.for_discovery(method, limit))
}

async fn read_reply_body(
    response: Response,
    id: u32,
    limit: usize,
) -> Result<Value, DiscoveryError> {
    let mime = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .map(str::trim);
    match mime {
        Some(mime) if mime.eq_ignore_ascii_case("application/json") => {
            decode_reply(&read_bytes(response, limit).await?, id, false)?
                .ok_or(DiscoveryError::InvalidReply)
        }
        Some(mime) if mime.eq_ignore_ascii_case("text/event-stream") => {
            read_sse(response, id, limit).await
        }
        _ => Err(DiscoveryError::InvalidReply),
    }
}

async fn read_sse(mut response: Response, id: u32, limit: usize) -> Result<Value, DiscoveryError> {
    let mut decoder = SseDecoder::new();
    let mut events = Vec::new();
    let mut remaining = limit;
    while let Some(chunk) = response.chunk().await.map_err(transport_error)? {
        if chunk.len() > remaining {
            return Err(DiscoveryError::ReplyLimit);
        }
        remaining -= chunk.len();
        for part in chunk.chunks(4096) {
            decoder.push(part, &mut events);
            if let Some(result) = decode_events(events.drain(..), id)? {
                return Ok(result);
            }
        }
    }
    decoder.finish(&mut events);
    decode_events(events.into_iter(), id)?.ok_or(DiscoveryError::InvalidReply)
}

fn decode_events(
    events: impl Iterator<Item = ServerSentEvent>,
    id: u32,
) -> Result<Option<Value>, DiscoveryError> {
    for event in events {
        if !event.data.is_empty()
            && let Some(result) = decode_reply(event.data.as_bytes(), id, true)?
        {
            return Ok(Some(result));
        }
    }
    Ok(None)
}

fn decode_reply(body: &[u8], id: u32, streamed: bool) -> Result<Option<Value>, DiscoveryError> {
    let Ok(envelope) = serde_json::from_slice::<Value>(body) else {
        return Err(DiscoveryError::InvalidReply);
    };
    decode_envelope(envelope, id, streamed)
}

pub(super) fn decode_envelope(
    mut envelope: Value,
    id: u32,
    streamed: bool,
) -> Result<Option<Value>, DiscoveryError> {
    if envelope["jsonrpc"] != "2.0" {
        return Err(DiscoveryError::InvalidReply);
    }
    if streamed
        && envelope.get("id").is_none()
        && envelope["method"]
            .as_str()
            .is_some_and(|method| method.starts_with("notifications/"))
    {
        return Ok(None);
    }
    if envelope["id"].as_u64() != Some(u64::from(id)) || envelope.get("method").is_some() {
        return Err(DiscoveryError::InvalidReply);
    }
    match (envelope.get("result"), envelope.get("error")) {
        (Some(result), None) if result.is_object() => {
            if result
                .get("resultType")
                .is_some_and(|kind| kind != "complete")
            {
                return Err(DiscoveryError::UnsupportedResultType);
            }
            if result.get("inputRequests").is_some() {
                return Err(DiscoveryError::InvalidReply);
            }
            Ok(Some(envelope["result"].take()))
        }
        (None, Some(error)) if error["message"].is_string() => Err(DiscoveryError::Rpc(
            error["code"].as_i64().ok_or(DiscoveryError::InvalidReply)?,
        )),
        _ => Err(DiscoveryError::InvalidReply),
    }
}

#[cfg(test)]
mod tests {
    use super::encode_mcp_name;

    #[test]
    fn mcp_name_encodes_unsafe_ascii_unicode_and_literal_sentinels() {
        for (value, expected) in [
            ("a\tb c", "a\tb c"),
            (" padded ", "=?base64?IHBhZGRlZCA=?="),
            ("Hello, 世界", "=?base64?SGVsbG8sIOS4lueVjA==?="),
            ("line1\nline2", "=?base64?bGluZTEKbGluZTI=?="),
            ("=?base64?literal?=", "=?base64?PT9iYXNlNjQ/bGl0ZXJhbD89?="),
        ] {
            assert_eq!(encode_mcp_name(value), expected, "source: {value:?}");
        }
    }
}

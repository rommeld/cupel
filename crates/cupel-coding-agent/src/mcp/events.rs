//! Wire validation for the MCP Events beta at ext-events revision 537c03d0815f422ce2b347651185164d53abbd32.

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::time::Duration;

use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;
use tokio::time;

use crate::mcp::dispatch;
use crate::mcp::http::{self, Connection, DiscoveryError};

pub(in crate::mcp) mod poll;
pub(in crate::mcp) mod push;
pub(in crate::mcp) mod state;
pub(in crate::mcp) mod turn;
pub(in crate::mcp) mod webhook;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct WorkerConfig {
    pub project: String,
    pub origin: String,
    pub model: String,
}

impl WorkerConfig {
    pub(super) fn valid(&self, project: &std::path::Path) -> bool {
        project.to_str() == Some(&self.project)
            && !self.model.is_empty()
            && reqwest::Url::parse(&self.origin).is_ok_and(|url| {
                url.scheme() == "https" && url.origin().ascii_serialization() == self.origin
            })
    }
}

pub(super) const EXTENSION: &str = "io.modelcontextprotocol/events";
const MAX_PAGES: usize = 8;
const MAX_DESCRIPTORS: usize = 128;
const MAX_CURSOR_BYTES: usize = 1024;
const MAX_ARGUMENT_BYTES: usize = 16 * 1024;
const MAX_SCHEMA_BYTES: usize = 32 * 1024;
const PAGE_TIMEOUT: Duration = Duration::from_secs(3);

// Leave space under the JSON decoder's recursion limit for the enclosing
// subscription, queue and turn. An accepted value must remain readable on restart.
fn fits_state(value: &Value, bytes: usize) -> bool {
    fn within_depth(value: &Value, depth: usize) -> bool {
        if depth == 0 {
            return false;
        }
        match value {
            Value::Object(map) => map.values().all(|v| within_depth(v, depth - 1)),
            Value::Array(items) => items.iter().all(|v| within_depth(v, depth - 1)),
            _ => true,
        }
    }
    value.is_object() && within_depth(value, 64) && value.to_string().len() <= bytes
}

#[derive(Clone, Copy)]
pub(super) struct Capability {
    list_changed: bool,
}

impl Capability {
    pub(super) fn from_discovery(result: &Value) -> Option<Self> {
        let settings = result["capabilities"]["extensions"][EXTENSION].as_object()?;
        let list_changed = match settings.get("listChanged") {
            Some(flag) => flag.as_bool()?,
            None => false,
        };
        Some(Self { list_changed })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DeliveryMode {
    Poll,
    Push,
    Webhook,
}

impl DeliveryMode {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Poll => "poll",
            Self::Push => "push",
            Self::Webhook => "webhook",
        }
    }
}

#[derive(Debug, Error)]
pub enum EventError {
    #[error("MCP Events is unavailable on this connection")]
    Unavailable,
    #[error("MCP event catalog exceeds the pagination limit")]
    CatalogLimit,
    #[error("invalid MCP event response")]
    InvalidReply,
    #[error("the event does not offer the selected delivery mode")]
    DeliveryMode,
    #[error("event arguments do not match the input schema or routing header limits")]
    Arguments,
    #[error("MCP event request timed out")]
    Timeout,
    #[error("MCP event endpoint returned HTTP {0}")]
    Http(reqwest::StatusCode),
    #[error("MCP event request was rejected (JSON-RPC code {0})")]
    Rejected(i64),
    #[error("MCP event connection failed")]
    Transport,
    #[error("the server terminated event delivery")]
    Terminated,
    #[error("invalid or unavailable MCP event worker configuration")]
    Worker,
    #[error("MCP event state requires a private Cupel home outside the project")]
    PrivateHome,
    #[error("could not read or write private MCP event state")]
    Storage,
    #[error("the MCP event subscription is no longer available")]
    Changed,
    #[error("the project has reached its MCP event subscription limit")]
    SubscriptionLimit,
}

impl From<DiscoveryError> for EventError {
    fn from(error: DiscoveryError) -> Self {
        match error {
            DiscoveryError::Status(status) => Self::Http(status),
            DiscoveryError::Rpc(code) => Self::Rejected(code),
            DiscoveryError::AuthenticationRequired => Self::Unavailable,
            DiscoveryError::Stdio(_)
            | DiscoveryError::Transport(_)
            | DiscoveryError::Account(_) => Self::Transport,
            _ => Self::InvalidReply,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Descriptor {
    name: String,
    title: Option<String>,
    description: Option<String>,
    delivery: Vec<DeliveryMode>,
    input_schema: Value,
    payload_schema: Value,
}

pub struct EventType {
    descriptor: Descriptor,
    input: jsonschema::Validator,
    payload: jsonschema::Validator,
    headers: Vec<RoutingHeader>,
}

impl EventType {
    fn parse(definition: Value) -> Option<Self> {
        let mut descriptor: Descriptor = serde_json::from_value(definition).ok()?;
        if descriptor.name.is_empty()
            || descriptor.name.len() > 128
            || descriptor.delivery.is_empty()
            || descriptor.delivery.len() > 3
            || descriptor
                .delivery
                .iter()
                .enumerate()
                .any(|(i, mode)| descriptor.delivery[..i].contains(mode))
            || !fits_state(&descriptor.payload_schema, MAX_SCHEMA_BYTES)
            || !fits_state(&descriptor.input_schema, MAX_SCHEMA_BYTES)
        {
            return None;
        }
        let mut schema = descriptor.input_schema.clone();
        let mut headers = Vec::new();
        let mut names = BTreeSet::new();
        extract_headers(&mut schema, Some(&mut Vec::new()), &mut headers, &mut names)?;
        let input = dispatch::validator(&schema).ok()?;
        let payload = dispatch::validator(&descriptor.payload_schema).ok()?;
        descriptor.title = descriptor.title.as_deref().and_then(http::sanitize_title);
        Some(Self {
            descriptor,
            input,
            payload,
            headers,
        })
    }

    #[must_use]
    pub fn name(&self) -> &str {
        &self.descriptor.name
    }

    #[must_use]
    pub fn title(&self) -> Option<&str> {
        self.descriptor.title.as_deref()
    }

    #[must_use]
    pub fn description(&self) -> Option<&str> {
        self.descriptor.description.as_deref()
    }

    #[must_use]
    pub fn delivery(&self) -> &[DeliveryMode] {
        &self.descriptor.delivery
    }

    #[must_use]
    pub fn input_schema(&self) -> &Value {
        &self.descriptor.input_schema
    }

    #[must_use]
    pub fn payload_schema(&self) -> &Value {
        &self.descriptor.payload_schema
    }

    pub(super) fn request_headers(
        &self,
        mode: DeliveryMode,
        arguments: &Value,
    ) -> Result<HeaderMap, EventError> {
        if !self.delivery().contains(&mode) {
            return Err(EventError::DeliveryMode);
        }
        if !fits_state(arguments, MAX_ARGUMENT_BYTES) || !self.input.is_valid(arguments) {
            return Err(EventError::Arguments);
        }
        let mut headers = HeaderMap::new();
        for header in &self.headers {
            let value = header
                .path
                .iter()
                .try_fold(arguments, |parent, key| parent.get(key));
            let Some(value) = value else { continue };
            let plain = header.kind.stringify(value).ok_or(EventError::Arguments)?;
            let encoded = http::encode_mcp_name(&plain);
            let mut value =
                HeaderValue::from_str(&encoded).map_err(|_header| EventError::Arguments)?;
            value.set_sensitive(true);
            headers.insert(header.name.clone(), value);
        }
        Ok(headers)
    }

    pub fn validate_arguments(
        &self,
        mode: DeliveryMode,
        arguments: &Value,
    ) -> Result<(), EventError> {
        self.request_headers(mode, arguments).map(|_| ())
    }
}

struct RoutingHeader {
    name: HeaderName,
    path: Vec<String>,
    kind: HeaderKind,
}

enum HeaderKind {
    Boolean,
    Integer,
    Text,
}

impl HeaderKind {
    fn stringify<'a>(&self, value: &'a Value) -> Option<Cow<'a, str>> {
        const JS_SAFE: u64 = (1 << 53) - 1;
        match self {
            Self::Boolean => value.as_bool().map(|value| Cow::Owned(value.to_string())),
            Self::Integer => value
                .as_i64()
                .filter(|value| value.unsigned_abs() <= JS_SAFE)
                .map(|value| Cow::Owned(value.to_string())),
            Self::Text => value.as_str().map(Cow::Borrowed),
        }
    }
}

fn extract_headers(
    schema: &mut Value,
    mut path: Option<&mut Vec<String>>,
    headers: &mut Vec<RoutingHeader>,
    names: &mut BTreeSet<String>,
) -> Option<()> {
    match schema {
        Value::Object(object) => {
            if let Some(annotation) = object.remove("x-mcp-header") {
                let path = path.as_deref().filter(|path| !path.is_empty())?;
                let suffix = annotation.as_str().filter(|name| !name.is_empty())?;
                let field =
                    HeaderName::from_bytes(format!("mcp-param-{suffix}").as_bytes()).ok()?;
                if !names.insert(field.as_str().to_owned()) {
                    return None;
                }
                let kind = match object.get("type").and_then(Value::as_str) {
                    Some("boolean") => HeaderKind::Boolean,
                    Some("integer") => HeaderKind::Integer,
                    Some("string") => HeaderKind::Text,
                    _ => return None,
                };
                headers.push(RoutingHeader {
                    name: field,
                    path: path.clone(),
                    kind,
                });
            }
            for (key, node) in object {
                if key == "properties"
                    && let Some(properties) = node.as_object_mut()
                {
                    for (key, property) in properties {
                        if let Some(path) = path.as_deref_mut() {
                            path.push(key.to_owned());
                            extract_headers(property, Some(path), headers, names)?;
                            path.pop();
                        } else {
                            extract_headers(property, None, headers, names)?;
                        }
                    }
                } else {
                    extract_headers(node, None, headers, names)?;
                }
            }
        }
        Value::Array(items) => {
            for node in items {
                extract_headers(node, None, headers, names)?;
            }
        }
        _ => {}
    }
    Some(())
}

pub struct EventCatalog {
    pub events: Vec<EventType>,
    pub invalid_count: usize,
    pub advertises_list_changes: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Page {
    events: Vec<Value>,
    next_cursor: Option<String>,
}

impl EventCatalog {
    pub(super) async fn list(
        connection: &Connection,
        permits: impl Fn() -> bool,
    ) -> Result<Self, EventError> {
        let capability = connection.events().ok_or(EventError::Unavailable)?;
        let mut catalog = Self {
            events: Vec::new(),
            invalid_count: 0,
            advertises_list_changes: capability.list_changed,
        };
        let mut cursors = BTreeSet::new();
        let mut names = BTreeSet::new();
        let mut params = json!({});
        for _ in 0..MAX_PAGES {
            let request =
                connection.event_request("events/list", params, HeaderMap::new(), &permits);
            let result = time::timeout(PAGE_TIMEOUT, request)
                .await
                .map_err(|_elapsed| EventError::Timeout)??;
            if !permits() {
                return Err(EventError::Unavailable);
            }
            let page: Page =
                serde_json::from_value(result).map_err(|_malformed| EventError::InvalidReply)?;
            if catalog.events.len() + catalog.invalid_count + page.events.len() > MAX_DESCRIPTORS {
                return Err(EventError::CatalogLimit);
            }
            for definition in page.events {
                if let Some(event) = EventType::parse(definition) {
                    if !names.insert(event.name().to_owned()) {
                        return Err(EventError::InvalidReply);
                    }
                    catalog.events.push(event);
                } else {
                    catalog.invalid_count += 1;
                }
            }
            let Some(cursor) = page.next_cursor else {
                catalog
                    .events
                    .sort_by(|left, right| left.name().cmp(right.name()));
                return Ok(catalog);
            };
            if cursor.is_empty()
                || cursor.len() > MAX_CURSOR_BYTES
                || !cursors.insert(cursor.clone())
            {
                return Err(EventError::InvalidReply);
            }
            params = json!({"cursor": cursor});
        }
        Err(EventError::CatalogLimit)
    }
}

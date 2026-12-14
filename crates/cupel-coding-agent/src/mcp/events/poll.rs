use std::time::Duration;

use jiff::Timestamp;
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::time;

use crate::mcp::events::state::Subscription;
use crate::mcp::events::{DeliveryMode, EventError, EventType, MAX_CURSOR_BYTES};
use crate::mcp::http::Connection;

const MAX_EVENTS: usize = 16;
const MAX_EVENT_BYTES: usize = 8 * 1024;
const MAX_ID_BYTES: usize = 256;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(in crate::mcp) struct Occurrence {
    pub event_id: String,
    pub name: String,
    pub timestamp: String,
    pub data: Value,
}

impl Occurrence {
    pub(in crate::mcp) fn valid(&self, name: &str, schema: &jsonschema::Validator) -> bool {
        !self.event_id.is_empty()
            && self.event_id.len() <= MAX_ID_BYTES
            && self.name == name
            && self.timestamp.len() <= 64
            && self.timestamp.parse::<Timestamp>().is_ok()
            && crate::mcp::events::fits_state(&self.data, MAX_EVENT_BYTES)
            && schema.is_valid(&self.data)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(in crate::mcp) struct Batch {
    pub events: Vec<Occurrence>,
    pub cursor: Option<String>,
    pub truncated: bool,
    pub has_more: bool,
    pub next_poll_ms: u64,
}

pub(in crate::mcp) async fn receive(
    connection: &Connection,
    event: &EventType,
    subscription: &Subscription,
    permits: impl Fn() -> bool,
) -> Result<Batch, EventError> {
    let headers = event.request_headers(DeliveryMode::Poll, &subscription.arguments)?;
    let request = connection.event_request("events/poll", json!({
        "name": event.name(), "arguments": subscription.arguments,
        "cursor": subscription.cursor, "maxAgeMs": subscription.max_age_ms, "maxEvents": MAX_EVENTS,
    }), headers, &permits);
    let result = time::timeout(REQUEST_TIMEOUT, request)
        .await
        .map_err(|_elapsed| EventError::Timeout)??;
    if !permits() {
        return Err(EventError::Unavailable);
    }
    if result.get("cursor").is_none() {
        return Err(EventError::InvalidReply);
    }
    let batch: Batch =
        serde_json::from_value(result).map_err(|_malformed| EventError::InvalidReply)?;
    if batch.events.len() > MAX_EVENTS
        || batch
            .cursor
            .as_ref()
            .is_some_and(|cursor| cursor.len() > MAX_CURSOR_BYTES)
        || (batch.has_more && (batch.cursor.is_none() || batch.cursor == subscription.cursor))
        || batch
            .events
            .iter()
            .any(|entry| !entry.valid(event.name(), &event.payload))
    {
        return Err(EventError::InvalidReply);
    }
    Ok(batch)
}

pub(in crate::mcp) fn transient(error: &EventError) -> bool {
    match error {
        EventError::Timeout | EventError::Transport | EventError::Rejected(-32025) => true,
        EventError::Http(status) => {
            *status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error()
        }
        _ => false,
    }
}

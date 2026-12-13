//! Standard Webhooks verification and durable intake. No model or tool dispatch here.
use std::collections::VecDeque;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use hmac::{Hmac, KeyInit as _, Mac as _};
use reqwest::header::HeaderMap;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::Sha256;

use crate::mcp::dispatch;
use crate::mcp::events::poll::{Batch, Occurrence};
use crate::mcp::events::state::{PendingNotice, Store, Subscription};
use crate::mcp::events::turn::EventTurn;
use crate::mcp::events::{EventError, WorkerConfig, push};
use crate::mcp::grants;

#[derive(Serialize, Deserialize)]
pub(in crate::mcp) struct SigningSecret([u8; 32]);

#[derive(Serialize, Deserialize)]
pub(in crate::mcp) struct Lease {
    pub worker: WorkerConfig,
    pub secret: SigningSecret,
    pub remote: Option<String>,
    pub expires: u64,
    pub refresh: u64,
    pub payload_schema: Value,
    pub removing: bool,
    pub summary: Option<String>,
    #[serde(default)]
    pub running: Option<EventTurn>,
    pub received: VecDeque<String>,
}

impl Lease {
    pub(in crate::mcp) fn new(worker: WorkerConfig) -> Result<Self, EventError> {
        let mut secret = [0; 32];
        getrandom::fill(&mut secret).map_err(|_random| EventError::Storage)?;
        Ok(Self {
            worker,
            secret: SigningSecret(secret),
            remote: None,
            expires: 0,
            refresh: 0,
            removing: false,
            payload_schema: Value::Null,
            summary: None,
            running: None,
            received: VecDeque::new(),
        })
    }

    pub(in crate::mcp) fn params(&self, id: &str, sub: &Subscription) -> Value {
        let url = format!("{}/events/{id}", self.worker.origin);
        if self.removing {
            return json!({"name":sub.event,"arguments":sub.arguments,"delivery":{"url":url}});
        }
        let secret = format!("whsec_{}", STANDARD.encode(self.secret.0));
        json!({"name":sub.event,"arguments":sub.arguments,"cursor":sub.cursor,
            "maxAgeMs":sub.max_age_ms,"ttlMs":3_600_000,
            "delivery":{"mode":"webhook","url":url,"secret":secret}})
    }

    fn authenticate(
        &self,
        headers: &HeaderMap,
        body: &[u8],
        now: u64,
    ) -> Result<String, EventError> {
        let field = |key: &str| {
            let mut values = headers.get_all(key).iter();
            let value = values
                .next()
                .and_then(|v| v.to_str().ok())
                .ok_or(EventError::Unavailable)?;
            if values.next().is_some() {
                return Err(EventError::Unavailable);
            }
            Ok(value)
        };
        let id = field("webhook-id")?;
        let timestamp = field("webhook-timestamp")?;
        if id.is_empty()
            || id.len() > 256
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            || !timestamp.bytes().all(|b| b.is_ascii_digit())
            || timestamp
                .parse::<u64>()
                .map_or(true, |s| s.abs_diff(now / 1000) > 300)
        {
            return Err(EventError::Unavailable);
        }
        let mut mac =
            Hmac::<Sha256>::new_from_slice(&self.secret.0).map_err(|_key| EventError::Storage)?;
        mac.update(format!("{id}.{timestamp}.").as_bytes());
        mac.update(body);
        let verified = field("webhook-signature")?
            .split_ascii_whitespace()
            .filter_map(|s| s.strip_prefix("v1,"))
            .filter_map(|s| STANDARD.decode(s).ok())
            .any(|tag| mac.clone().verify_slice(&tag).is_ok());
        if !verified {
            return Err(EventError::Unavailable);
        }
        Ok(grants::fingerprint(json!(id)))
    }
}

pub(in crate::mcp) fn receive(
    store: &Store,
    id: &str,
    headers: &HeaderMap,
    body: &[u8],
    now: u64,
    permits: impl Fn(&Subscription) -> bool,
) -> Result<Value, EventError> {
    let sub = store.subscription(id)?.ok_or(EventError::Changed)?;
    let lease = sub
        .lease
        .as_ref()
        .filter(|l| !l.removing && sub.enabled)
        .ok_or(EventError::Changed)?;
    let key = lease.authenticate(headers, body, now)?;
    let remote = headers
        .get("x-mcp-subscription-id")
        .and_then(|v| v.to_str().ok())
        .filter(|s| {
            !s.is_empty()
                && s.len() <= 256
                && headers.get_all("x-mcp-subscription-id").iter().count() == 1
        })
        .ok_or(EventError::Unavailable)?;
    if !permits(&sub) || lease.remote.as_deref().is_some_and(|known| known != remote) {
        return Err(EventError::Changed);
    }
    let message: Value = serde_json::from_slice(body).map_err(|_json| EventError::InvalidReply)?;
    if message["type"] == "verification" {
        let challenge = message["challenge"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 1024)
            .ok_or(EventError::InvalidReply)?;
        return Ok(json!({"challenge":challenge}));
    }
    if lease.remote.is_none() || now >= lease.expires {
        return Err(EventError::Transport);
    }
    if lease.received.contains(&key) {
        return Ok(json!({}));
    }
    let cursor = if message["type"] == "terminated" {
        None
    } else {
        push::cursor(&message)?
    };
    let mut events = Vec::new();
    match message.get("type") {
        Some(kind) if kind == "gap" && cursor.is_some() || kind == "terminated" => (),
        Some(_) => return Err(EventError::InvalidReply),
        None => {
            let entry: Occurrence = serde_json::from_value(message.clone())
                .map_err(|_json| EventError::InvalidReply)?;
            let validator = dispatch::validator(&lease.payload_schema)
                .map_err(|_schema| EventError::Storage)?;
            if !entry.valid(&sub.event, &validator) {
                return Err(EventError::InvalidReply);
            }
            events.push(entry);
        }
    }
    store.change_hook(id, &sub.epoch, |current| {
        if !permits(current) {
            return Err(EventError::Changed);
        }
        if events
            .first()
            .is_some_and(|entry| current.queue_full_for(entry))
        {
            return Err(EventError::Storage);
        }
        let hook = current.lease.as_mut().ok_or(EventError::Changed)?;
        if hook.remote.as_deref() != Some(remote) || hook.payload_schema != lease.payload_schema {
            return Err(EventError::Transport);
        }
        if hook.received.contains(&key) {
            return Ok(());
        }
        if hook.received.len() >= 256 {
            hook.received.pop_front();
        }
        hook.received.push_back(key);
        if message["type"] == "terminated" {
            hook.running = None;
            current.enabled = false;
            current.pending = PendingNotice::default();
            current.turns = 0;
            current.error = Some(EventError::Terminated.to_string());
        } else {
            current.accept(Batch {
                events,
                cursor,
                truncated: message["type"] == "gap",
                has_more: false,
                next_poll_ms: 0,
            });
        }
        Ok(())
    })?;
    Ok(json!({}))
}

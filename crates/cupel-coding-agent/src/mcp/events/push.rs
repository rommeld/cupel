//! Long-lived subscriptions have their own deadlines, independent of tool calls.
use std::time::Duration;

use cupel_core::sse::SseDecoder;
use serde_json::{Value, json};
use tokio::time::{self, Instant};

use crate::mcp::events::poll::{Batch, Occurrence};
use crate::mcp::events::state::Subscription;
use crate::mcp::events::{DeliveryMode, EventError, EventType, MAX_CURSOR_BYTES};
use crate::mcp::http::{self, Connection};

const START: Duration = Duration::from_secs(10);
const FRAME_LIMIT: usize = 64 * 1024;

pub(in crate::mcp) async fn receive(
    connection: &Connection,
    event: &EventType,
    subscription: &Subscription,
    permits: impl Fn() -> bool,
    mut accept: impl FnMut(Result<Batch, EventError>) -> Result<(), EventError>,
) -> Result<(), EventError> {
    let headers = event.request_headers(DeliveryMode::Push, &subscription.arguments)?;
    let params = json!({"name":event.name(), "arguments":subscription.arguments,
        "cursor":subscription.cursor, "maxAgeMs":subscription.max_age_ms});
    if !permits() {
        return Err(EventError::Changed);
    }
    let mut heartbeat = None;
    let mut on_frame = |message: Value| {
        if !permits() {
            return Err(EventError::Changed);
        }
        let frame = parse(message, event, &mut heartbeat);
        match frame {
            Ok(batch) => accept(Ok(batch))?,
            Err(error @ EventError::Rejected(_)) => accept(Err(error))?,
            Err(error) => return Err(error),
        }
        heartbeat.ok_or(EventError::InvalidReply)
    };
    match connection {
        Connection::Stdio { transport, .. } => {
            let mut frames = time::timeout(START, transport.stream(params))
                .await
                .map_err(|_elapsed| EventError::Timeout)??;
            let first = time::timeout(START, frames.recv())
                .await
                .map_err(|_elapsed| EventError::Timeout)?;
            on_frame(first.ok_or(EventError::Transport)??)?;
            while let Some(frame) = frames.recv().await {
                on_frame(frame?)?;
            }
            Err(EventError::Transport)
        }
        Connection::Http(http) => {
            let (id, mut response) =
                time::timeout(START, http.open_stream(params, headers, &permits))
                    .await
                    .map_err(|_elapsed| EventError::Timeout)??;
            let mut deadline = Instant::now() + START;
            let mut decoder = SseDecoder::new();
            let mut frames = Vec::new();
            let mut bytes = 0;
            loop {
                let chunk = time::timeout_at(deadline, response.chunk())
                    .await
                    .map_err(|_elapsed| EventError::Timeout)?
                    .map_err(|_read| EventError::Transport)?
                    .ok_or(EventError::Transport)?;
                for part in chunk.split_inclusive(|b| *b == b'\n') {
                    bytes += part.len();
                    if bytes > FRAME_LIMIT {
                        return Err(EventError::InvalidReply);
                    }
                    decoder.push(part, &mut frames);
                    for frame in frames.drain(..) {
                        bytes = 0;
                        if frame.data.is_empty() {
                            continue;
                        }
                        let message: Value = serde_json::from_str(&frame.data)
                            .map_err(|_json| EventError::InvalidReply)?;
                        if message.get("id").is_some() {
                            http::decode_envelope(message, id, false)?;
                            return Err(EventError::Transport);
                        }
                        if message["params"]["_meta"]["io.modelcontextprotocol/subscriptionId"]
                            != id
                        {
                            return Err(EventError::InvalidReply);
                        }
                        deadline = Instant::now() + on_frame(message)?;
                    }
                }
            }
        }
    }
}

fn parse(
    message: Value,
    event: &EventType,
    heartbeat: &mut Option<Duration>,
) -> Result<Batch, EventError> {
    if message["jsonrpc"] != "2.0" {
        return Err(EventError::InvalidReply);
    }
    let params = &message["params"];
    let mut events = Vec::new();
    let mut truncated = false;
    match message["method"].as_str() {
        Some("notifications/events/terminated") => return Err(EventError::Terminated),
        Some("notifications/events/active") => {
            let ms = params["heartbeatMs"]
                .as_u64()
                .filter(|n| (1..=86_400_000).contains(n))
                .ok_or(EventError::InvalidReply)?;
            *heartbeat = Some(Duration::from_millis(ms * 3));
            truncated = params["truncated"]
                .as_bool()
                .ok_or(EventError::InvalidReply)?;
        }
        _ if heartbeat.is_none() => return Err(EventError::InvalidReply),
        Some("notifications/events/heartbeat") => (),
        Some("notifications/events/error") => {
            return Err(EventError::Rejected(
                params["error"]["code"]
                    .as_i64()
                    .ok_or(EventError::InvalidReply)?,
            ));
        }
        Some("notifications/events/event") => {
            let entry: Occurrence =
                serde_json::from_value(params.clone()).map_err(|_json| EventError::InvalidReply)?;
            if !entry.valid(event.name(), &event.payload) {
                return Err(EventError::InvalidReply);
            }
            events.push(entry);
        }
        _ => return Err(EventError::InvalidReply),
    }
    let cursor = cursor(params)?;
    Ok(Batch {
        events,
        truncated,
        cursor,
        has_more: false,
        next_poll_ms: 0,
    })
}

pub(in crate::mcp) fn cursor(params: &Value) -> Result<Option<String>, EventError> {
    match params.get("cursor") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.len() <= MAX_CURSOR_BYTES => Ok(Some(s.clone())),
        _ => Err(EventError::InvalidReply),
    }
}

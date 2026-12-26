use std::io::{self, BufWriter, Write as _};
use std::path::Path;

use cupel_agent::{AgentEvent, AgentMessage};
use cupel_core::types::{
    AssistantContent, Message, StopReason, ToolResultContent, Usage, UserContent, UserContentBody,
};
use serde::Serialize;
use serde_json::{Value, json};

#[derive(Serialize)]
pub(super) struct Trajectory {
    schema_version: &'static str,
    session_id: String,
    agent: Value,
    steps: Vec<Step>,
    extra: BenchmarkMetrics,
}

#[derive(Default, Serialize)]
struct BenchmarkMetrics {
    requests: Vec<Value>,
    checkpoints: Vec<Option<Usage>>,
    failed_checkpoints: usize,
    retries: usize,
}

#[derive(Serialize)]
struct Step {
    #[serde(rename = "step_id")]
    id: usize,
    source: &'static str,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    timestamp: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tool_calls: Vec<ToolCall>,
    #[serde(skip_serializing_if = "Option::is_none")]
    observation: Option<Observation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    metrics: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    extra: Option<Value>,
}

#[derive(Serialize)]
struct ToolCall {
    #[serde(rename = "tool_call_id")]
    id: String,
    function_name: String,
    arguments: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    extra: Option<Value>,
}

#[derive(Default, Serialize)]
struct Observation {
    results: Vec<Value>,
}

impl Trajectory {
    pub(super) fn new(session_id: &str, model: &str) -> Self {
        Self {
            schema_version: "ATIF-v1.7",
            session_id: session_id.into(),
            agent: json!({"name": "cupel", "version": env!("CARGO_PKG_VERSION"), "model_name": model}),
            steps: Vec::new(),
            extra: BenchmarkMetrics::default(),
        }
    }

    pub(super) fn record(&mut self, event: &AgentEvent) {
        match event {
            AgentEvent::RequestMetrics {
                context_tokens,
                fixed_prefix_bytes,
                request_bytes,
                tail_tokens,
            } => {
                self.extra.requests.push(json!({"context_tokens": context_tokens, "fixed_prefix_bytes": fixed_prefix_bytes, "request_bytes": request_bytes, "tail_tokens": tail_tokens}));
            }
            AgentEvent::CompactionEnd { error, usage, .. } => {
                self.extra.failed_checkpoints += usize::from(error.is_some());
                self.extra.checkpoints.push(usage.clone());
            }
            AgentEvent::AutoRetry { .. } => self.extra.retries += 1,
            AgentEvent::MessageEnd {
                message: AgentMessage::Llm(message),
            } => self.record_message(message),
            AgentEvent::ToolExecutionEnd {
                tool_call_id,
                result,
                is_error,
                ..
            } => {
                if let Some(step) = self.steps.last_mut()
                    && step.tool_calls.iter().any(|call| call.id == *tool_call_id)
                {
                    let content = result
                        .content
                        .iter()
                        .map(|block| match block {
                            ToolResultContent::Text(text) => text.text.as_str(),
                            ToolResultContent::Image(_) => "[image omitted]",
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    let observation = step.observation.get_or_insert_with(Observation::default);
                    observation.results.push(json!({
                        "source_call_id": tool_call_id,
                        "content": content,
                        "extra": {"is_error": is_error}
                    }));
                }
            }
            _ => {}
        }
    }

    fn record_message(&mut self, message: &Message) {
        let (source, message, timestamp, tool_calls, metrics, extra) = match message {
            Message::User(user) => {
                let text = match &user.content {
                    UserContentBody::Text(text) => text.clone(),
                    UserContentBody::Blocks(blocks) => blocks
                        .iter()
                        .map(|block| match block {
                            UserContent::Text(text) => text.text.as_str(),
                            UserContent::Image(_) => "[image omitted]",
                        })
                        .collect::<Vec<_>>()
                        .join("\n"),
                };
                ("user", text, user.timestamp, Vec::new(), None, None)
            }
            Message::Assistant(assistant) => {
                let mut text = String::new();
                let mut calls = Vec::new();
                for block in &assistant.content {
                    match block {
                        AssistantContent::Text(block) => text.push_str(&block.text),
                        AssistantContent::ToolCall(call) => {
                            let (arguments, extra) = if call.arguments.is_object() {
                                (call.arguments.clone(), None)
                            } else {
                                (
                                    json!({}),
                                    Some(json!({"invalid_arguments": call.arguments})),
                                )
                            };
                            calls.push(ToolCall {
                                id: call.id.clone(),
                                function_name: call.name.clone(),
                                arguments,
                                extra,
                            });
                        }
                        AssistantContent::Thinking(_) => {}
                    }
                }
                let extra = match assistant.stop_reason {
                    StopReason::Error | StopReason::Aborted | StopReason::Length => {
                        Some(json!({"stop_reason": assistant.stop_reason}))
                    }
                    StopReason::Stop | StopReason::ToolUse => None,
                };
                let mut extra = extra.unwrap_or_else(|| json!({}));
                extra["reported_usage"] = json!(assistant.usage);
                extra["response_model"] = json!(assistant.response_model);
                (
                    "agent",
                    text,
                    assistant.timestamp,
                    calls,
                    token_metrics(&assistant.usage),
                    Some(extra),
                )
            }
            Message::ToolResult(_) => return,
        };
        self.steps.push(Step {
            id: self.steps.len() + 1,
            source,
            message,
            timestamp: i64::try_from(timestamp)
                .ok()
                .and_then(|ms| jiff::Timestamp::from_millisecond(ms).ok())
                .map(|timestamp| timestamp.to_string()),
            tool_calls,
            observation: None,
            metrics,
            extra,
        });
    }

    pub(super) fn write(&self, path: &Path) -> io::Result<()> {
        let parent = path.parent().filter(|dir| !dir.as_os_str().is_empty());
        let mut file = tempfile::NamedTempFile::new_in(parent.unwrap_or_else(|| Path::new(".")))?;
        let mut out = BufWriter::new(file.as_file_mut());
        serde_json::to_writer(&mut out, self)?;
        out.write_all(b"\n")?;
        out.flush()?;
        drop(out);
        file.persist_noclobber(path).map_err(|error| error.error)?;
        Ok(())
    }
}

fn token_metrics(usage: &Usage) -> Option<Value> {
    let prompt = usage
        .input
        .saturating_add(usage.cache_read)
        .saturating_add(usage.cache_write);
    let metrics: serde_json::Map<_, _> = [
        ("prompt_tokens", prompt),
        ("completion_tokens", usage.output),
        ("cached_tokens", usage.cache_read),
    ]
    .into_iter()
    .filter(|&(_, count)| count > 0)
    .map(|(key, count)| (key.into(), Value::from(count)))
    .collect();
    (!metrics.is_empty()).then_some(Value::Object(metrics))
}

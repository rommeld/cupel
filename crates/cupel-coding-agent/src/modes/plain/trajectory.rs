use std::io::{self, BufRead as _, BufReader, BufWriter, Read as _, Write as _};
use std::path::Path;

use cupel_agent::{Agent, AgentEvent, AgentMessage};
use cupel_core::types::{
    AssistantContent, Message, StopReason, ThinkingLevel, ToolResultContent, Usage, UserContent,
    UserContentBody,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use crate::modes::SessionMeta;
use crate::session::SessionRecorder;

#[derive(Serialize)]
pub(super) struct Trajectory {
    schema_version: &'static str,
    session_id: String,
    agent: Value,
    steps: Vec<Step>,
    extra: BenchmarkMetrics,
}

#[derive(Serialize)]
struct BenchmarkMetrics {
    configuration: Configuration,
    requests: Vec<Value>,
    checkpoints: Vec<Option<Usage>>,
    failed_checkpoints: usize,
    retries: usize,
}

#[derive(Serialize)]
struct Configuration {
    trial_id: Option<String>,
    protected: bool,
    fresh: bool,
    direct_openai_responses: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    direct_codex_responses: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    wire_model_matches_catalog: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    benchmark_environment: Option<BenchmarkEnvironment>,
    thinking: Option<ThinkingLevel>,
    descriptive_prompt: bool,
    resource_meter: bool,
    tools: Vec<String>,
    tool_schema_sha256: String,
    bash_foreground_only: bool,
}

impl Configuration {
    fn capture(
        agent: &Agent,
        model: &cupel_core::types::Model,
        meta: &SessionMeta,
        recorder: &SessionRecorder,
        path: &Path,
        benchmark_environment: Option<BenchmarkEnvironment>,
    ) -> Self {
        let mut tools = agent
            .tools()
            .iter()
            .map(|tool| {
                (
                    tool.name().to_owned(),
                    tool.description(),
                    tool.parameters(),
                )
            })
            .collect::<Vec<_>>();
        tools.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        let direct_openai_responses = model.provider.as_str() == "openai"
            && model.api.as_str() == "openai-responses"
            && model.base_url.trim_end_matches('/') == "https://api.openai.com/v1";
        let direct_codex_responses = model.provider.as_str() == "openai-codex"
            && model.api.as_str() == "openai-codex-responses"
            && model.base_url.trim_end_matches('/') == "https://chatgpt.com/backend-api";
        let bash_foreground_only = tools.iter().any(|(name, _, schema)| {
            name == "bash"
                && schema["properties"].get("background").is_none()
                && schema["properties"].get("yield_after_ms").is_none()
        });
        Self {
            trial_id: trial_id(path).map(str::to_owned),
            protected: recorder.worker().is_some(),
            fresh: agent
                .with_messages(<[AgentMessage]>::is_empty)
                .unwrap_or(false),
            direct_openai_responses,
            direct_codex_responses: benchmark_environment
                .as_ref()
                .map(|_| direct_codex_responses),
            wire_model_matches_catalog: benchmark_environment.as_ref().map(|_| {
                (direct_openai_responses || direct_codex_responses)
                    && cupel_core::providers::openai_responses::wire_model_matches_catalog(model)
            }),
            benchmark_environment,
            thinking: agent.effective_thinking_level(),
            descriptive_prompt: bash_foreground_only
                || tools.iter().any(|(name, ..)| name == "code")
                || meta.settings.experiment("descriptivePrompt"),
            resource_meter: meta.settings.experiment("resourceMeter"),
            tool_schema_sha256: crate::source_observations::hex(&Sha256::digest(
                serde_json::to_string(&tools).expect("serialize tool schemas"),
            )),
            tools: tools.into_iter().map(|(name, ..)| name).collect(),
            bash_foreground_only,
        }
    }
}

fn trial_id(path: &Path) -> Option<&str> {
    let stem = path.file_stem()?.to_str()?;
    stem.strip_prefix("trial-")
        .is_some_and(|id| id.len() == 3 && id.bytes().all(|byte| byte.is_ascii_digit()))
        .then_some(stem)
}

#[derive(Serialize)]
pub(super) struct BenchmarkEnvironment {
    revision: String,
    sha256: String,
}

#[derive(Deserialize)]
struct EnvironmentManifest {
    revision: String,
    cupel_sha256: String,
}

impl BenchmarkEnvironment {
    pub(super) fn for_session(
        recorder: &SessionRecorder,
        export: Option<&Path>,
    ) -> Result<Option<Self>, String> {
        if recorder.worker().is_none()
            || std::env::var("CUPEL_BENCHMARK_BATCH").as_deref() != Ok("1")
        {
            return Ok(None);
        }
        if export.and_then(trial_id).is_none() {
            return Err("benchmark batch requires --trajectory with a trial-NNN filename".into());
        }
        Self::load()
            .map(Some)
            .map_err(|error| format!("benchmark environment: {error}"))
    }

    fn load() -> io::Result<Self> {
        let path = Path::new("/usr/lib/cupel-protected/benchmark-environment.json");
        let metadata = path.symlink_metadata()?;
        if !metadata.file_type().is_file() {
            return Err(io::Error::other("manifest must be a regular file"));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            if metadata.uid() != 0 || metadata.mode() & 0o022 != 0 {
                return Err(io::Error::other(
                    "manifest must be root-owned and not writable by other users",
                ));
            }
        }
        let mut bytes = Vec::new();
        let size = std::fs::File::open(path)?
            .take(65_537)
            .read_to_end(&mut bytes)?;
        if size > 65_536 {
            return Err(io::Error::other("manifest exceeds 64 KiB"));
        }
        Self::validate(&bytes, &std::env::current_exe()?)
    }

    fn validate(bytes: &[u8], executable: &Path) -> io::Result<Self> {
        let manifest: EnvironmentManifest = serde_json::from_slice(bytes)?;
        if manifest.revision.len() != 40
            || !manifest
                .revision
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(io::Error::other(
                "manifest must specify the full lowercase Git revision",
            ));
        }
        let mut executable = BufReader::new(std::fs::File::open(executable)?);
        let mut digest = Sha256::new();
        loop {
            let chunk = executable.fill_buf()?;
            if chunk.is_empty() {
                break;
            }
            digest.update(chunk);
            let len = chunk.len();
            executable.consume(len);
        }
        if crate::source_observations::hex(&digest.finalize()) != manifest.cupel_sha256 {
            return Err(io::Error::other(
                "running Cupel binary differs from the manifest",
            ));
        }
        Ok(Self {
            revision: manifest.revision,
            sha256: crate::source_observations::hex(&Sha256::digest(bytes)),
        })
    }
}

fn job_evidence(tool_name: &str, details: Option<&Value>) -> Option<Value> {
    let details = details.filter(|_| matches!(tool_name, "bash" | "jobs"))?;
    let id = details["id"].as_str()?;
    Some(json!({
        "id": id,
        "state": details["state"],
        "exit_code": details["exit"]["exitCode"],
        "complete_capture": details["captureIncomplete"] == false,
    }))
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
    pub(super) fn new(
        agent: &Agent,
        meta: &SessionMeta,
        recorder: &SessionRecorder,
        path: &Path,
        benchmark: Option<BenchmarkEnvironment>,
    ) -> Result<Self, String> {
        let model = agent.state().model;
        let configuration = Configuration::capture(agent, &model, meta, recorder, path, benchmark);
        if configuration.wire_model_matches_catalog == Some(false) {
            return Err(
                "benchmark requires a direct Responses endpoint with the planned model on the wire"
                    .into(),
            );
        }
        Ok(Self {
            schema_version: "ATIF-v1.7",
            session_id: recorder.session_id().into(),
            agent: json!({"name": "cupel", "version": env!("CARGO_PKG_VERSION"), "model_name": model.id}),
            steps: Vec::new(),
            extra: BenchmarkMetrics {
                configuration,
                requests: Vec::new(),
                checkpoints: Vec::new(),
                failed_checkpoints: 0,
                retries: 0,
            },
        })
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
                tool_name,
                result,
                is_error,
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
                    let mut extra = json!({"is_error": is_error});
                    let categories =
                        crate::modes::tool_failure_categories(tool_name, !is_error, &content);
                    if !categories.is_empty() {
                        extra["failure_categories"] = json!(categories);
                    }
                    if let Some(job) = job_evidence(tool_name, result.details.as_ref()) {
                        extra["job"] = job;
                    }
                    if tool_name == "code"
                        && let Some(details) = &result.details
                    {
                        extra["host_operations"] = details["codeOperations"].clone();
                        extra["script_failed"] = details["scriptFailed"].clone();
                        extra["script_failure_kind"] = details["scriptFailureKind"].clone();
                    }
                    observation.results.push(json!({
                        "source_call_id": tool_call_id,
                        "content": content,
                        "extra": extra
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn benchmark_environment_binds_manifest_bytes_to_the_binary() {
        let binary = tempfile::NamedTempFile::new().unwrap();
        let bytes = b"pinned executable";
        std::fs::write(binary.path(), bytes).unwrap();
        let revision = "a".repeat(40);
        let manifest = serde_json::to_vec(&json!({
            "revision": revision,
            "cupel_sha256": crate::source_observations::hex(&Sha256::digest(bytes)),
        }))
        .unwrap();
        let environment = BenchmarkEnvironment::validate(&manifest, binary.path()).unwrap();
        assert_eq!(environment.revision, revision);
        assert_eq!(
            environment.sha256,
            crate::source_observations::hex(&Sha256::digest(&manifest))
        );

        std::fs::write(binary.path(), b"different executable").unwrap();
        assert!(
            matches!(BenchmarkEnvironment::validate(&manifest, binary.path()), Err(error)
            if error.to_string().contains("running Cupel binary differs"))
        );
    }
}

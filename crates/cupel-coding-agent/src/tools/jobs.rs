//! The model-facing interface for a session's managed shell commands.

use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use cupel_agent::types::{AgentTool, AgentToolResult, ToolError, ToolUpdateFn};

use crate::jobs::Jobs;

const DEFAULT_WAIT_MS: u64 = 30_000;
const MAX_WAIT_MS: u64 = 60_000;

pub(crate) struct JobsTool(Arc<Jobs>);

impl JobsTool {
    pub(crate) fn new(jobs: Arc<Jobs>) -> Self {
        Self(jobs)
    }
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Args {
    #[expect(
        clippy::empty_enum_variants_with_brackets,
        reason = "Serde ignores extra fields on internally tagged unit variants"
    )]
    List {},
    Status {
        id: String,
    },
    Output {
        id: String,
    },
    Wait {
        id: String,
        wait_ms: Option<u64>,
    },
    Stop {
        id: String,
    },
}

#[async_trait::async_trait]
impl AgentTool for JobsTool {
    fn name(&self) -> &str {
        "jobs"
    }

    fn description(&self) -> &str {
        "List, inspect, wait for, or stop this session's managed bash jobs. For completion, use \
         wait without wait_ms instead of polling. Wait returns as soon as the job completes, or \
         returns a snapshot at its deadline. Expiring or canceling a wait does not stop the job. \
         Output is a combined stdout/stderr tail (64 KiB), with truncation and incomplete capture \
         reported separately. The result includes cleanupError if Cupel could not complete cleanup. \
         Completed jobs can be evicted; handles do not survive session reset, reload, or restart."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["list", "status", "output", "wait", "stop"]},
                "id": {"type": "string", "description": "Job ID from bash or jobs list; required except for list"},
                "wait_ms": {
                    "type": "integer",
                    "minimum": 0,
                    "maximum": MAX_WAIT_MS,
                    "default": DEFAULT_WAIT_MS,
                    "description": "For wait only. Omit for the default completion wait. Set milliseconds only for an earlier snapshot or a longer deadline (0 returns immediately)."
                }
            },
            "additionalProperties": false,
            "required": ["action"]
        })
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        args: Value,
        cancel: CancellationToken,
        _on_update: Option<ToolUpdateFn>,
    ) -> Result<AgentToolResult, ToolError> {
        if cancel.is_cancelled() {
            return Err("Operation aborted".into());
        }
        let args: Args = serde_json::from_value(args)?;
        let short_wait =
            matches!(args, Args::Wait { wait_ms: Some(ms), .. } if ms < DEFAULT_WAIT_MS);
        let (details, output) = match args {
            Args::List {} => (self.0.list()?, None),
            Args::Status { id } => self.0.inspect(&id, false)?,
            Args::Output { id } => self.0.inspect(&id, true)?,
            Args::Wait { id, wait_ms } => {
                let wait_ms = wait_ms.unwrap_or(DEFAULT_WAIT_MS);
                if wait_ms > MAX_WAIT_MS {
                    return Err(format!("wait_ms cannot exceed {MAX_WAIT_MS} milliseconds").into());
                }
                self.0
                    .wait(&id, Duration::from_millis(wait_ms), &cancel)
                    .await?
            }
            Args::Stop { id } => {
                self.0.stop(&id).await?;
                return Ok(AgentToolResult::text(format!(
                    "Job {id} is no longer running. Use jobs status or output to inspect the retained result."
                )));
            }
        };
        let mut text = details.to_string();
        if short_wait && details["state"] == "running" {
            text.push_str(
                "\nIf you need completion, use jobs wait and omit wait_ms instead of polling.",
            );
        }
        if let Some(output) = output.as_deref() {
            text.push_str("\n\n");
            text.push_str(if output.is_empty() {
                "(no output captured)"
            } else {
                output
            });
        }
        let mut result = AgentToolResult::text(text);
        result.details = Some(details);
        Ok(result)
    }
}

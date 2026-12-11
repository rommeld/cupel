//! Restore a recorded preview or turn without invoking any workspace tools.

use std::path::{Path, PathBuf};

use cupel_agent::refold;
use cupel_agent::types::{AgentTool, AgentToolResult, ToolError, ToolUpdateFn};
use cupel_core::types::{TextContent, ToolResultContent};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

pub(crate) struct RestoreHistoryTool {
    path: PathBuf,
    session_id: String,
    cwd: String,
}

impl RestoreHistoryTool {
    pub(crate) fn new(path: &Path, session_id: &str, cwd: &Path) -> Self {
        Self {
            path: path.to_owned(),
            session_id: session_id.into(),
            cwd: cwd.display().to_string(),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RestoreArgs {
    id: String,
}

#[async_trait::async_trait]
impl AgentTool for RestoreHistoryTool {
    fn name(&self) -> &str {
        refold::RESTORE_TOOL
    }

    fn description(&self) -> &str {
        "Recover a recorded preview or archived turn in this session by O or T ID. This is historical output; it never runs the old call or refreshes an edit revision."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {"id": {"type": "string", "pattern": "^[OT][0-9a-f]{64}$"}},
            "required": ["id"],
            "additionalProperties": false
        })
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        args: Value,
        cancel: CancellationToken,
        _on_update: Option<ToolUpdateFn>,
    ) -> Result<AgentToolResult, ToolError> {
        let RestoreArgs { id } = serde_json::from_value(args)?;
        let unavailable = format!("recorded history {id:.65} is unavailable in this session");
        let path = self.path.clone();
        let session_id = self.session_id.clone();
        let cwd = self.cwd.clone();
        let task = tokio::task::spawn_blocking(move || {
            let (header, messages) = crate::session::load_transcript(&path).ok()?;
            (header.session_id == session_id && header.cwd == cwd)
                .then(|| refold::restore(&messages, &id))?
        });
        let restored = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err("history restore cancelled".into()),
            result = task => result?.ok_or(unavailable)?,
        };
        let mut content = vec![ToolResultContent::Text(TextContent::plain(
            "[Historical record. For edits, read the current file to obtain a live observation.]",
        ))];
        content.extend(restored);
        Ok(AgentToolResult {
            content,
            ..AgentToolResult::default()
        })
    }
}

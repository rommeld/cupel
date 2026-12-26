use std::sync::Arc;

use cupel_agent::types::{AgentTool, AgentToolResult, ToolError};
use cupel_core::types::{TextContent, ToolResultContent};
use serde_json::{Value, json};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use super::Sources;
use crate::mcp::worker::RunError;

pub(super) const NAMES: &[&str] = &[
    "grep",
    "read",
    "bash",
    "jobs",
    "apply_patch",
    "skills",
    "mcp_describe",
    "read_skill",
    "mcp_read",
];
pub(super) const DESCRIPTION: &str = "Stateless Monty Python. Call grep({pattern,...}), read({path,...}), bash({command,timeout,...}), jobs({action,id,...}), apply_patch({input,expectedObservations}), or skills({query}), each with one dict. Return the final expression. Read returns text and the live observation ID as observation; grep returns hits. Shell and patch return {ok,text,details}. Patches require observed existing files. Do not edit for review or advice. Shell effects cannot be undone.";
pub(super) const MCP_DESCRIPTION: &str = "Stateless Monty Python. Use grep({pattern,...}), read({path,...}), bash({command,timeout,...}), jobs({action,id,...}), apply_patch({input,expectedObservations}), skills({query}), mcp_describe({query}), or read_skill({name}), each with one dict. Return the final expression. Read returns text and a live observation ID as observation. Patches require observed existing files. Shell effects cannot be undone. Remote skills require approval. For a granted MCP read, use mcp_read({server,name,revision,arguments}) as the only host call in its script. Remote writes are unavailable in scripts.";
pub(super) const STUBS: &str = "
from typing import Any
def bash(args: dict[str, Any], /) -> dict[str, Any]: ...
def jobs(args: dict[str, Any], /) -> dict[str, Any]: ...
def apply_patch(args: dict[str, Any], /) -> dict[str, Any]: ...
def skills(args: dict[str, str], /) -> list[dict[str, str]]: ...
def mcp_describe(args: dict[str, Any], /) -> dict[str, Any]: ...
def read_skill(args: dict[str, str], /) -> dict[str, Any]: ...
def mcp_read(args: dict[str, Any], /) -> Any: ...
";

pub(crate) struct Actions {
    pub tools: Vec<Arc<dyn AgentTool>>,
    pub guard: Arc<crate::guard::BashGuard>,
    pub skills: Vec<crate::skills::Skill>,
    pub skill_policy: Option<Arc<crate::mcp::SkillPolicy>>,
    pub plugins: Option<Arc<std::sync::RwLock<crate::mcp::Plugins>>>,
}

impl Actions {
    pub(super) fn has_mcp(&self) -> bool {
        self.mcp_tool().is_some()
    }

    fn mcp_tool(&self) -> Option<Arc<dyn AgentTool>> {
        self.plugins.as_ref()?.read().ok()?.tool()
    }

    pub(super) async fn dispatch(
        &self,
        sources: &Mutex<Sources>,
        name: &str,
        mut args: Value,
        cancel: CancellationToken,
    ) -> Result<Value, RunError> {
        if cancel.is_cancelled() {
            return Err(RunError::Cancelled);
        }
        if name == "mcp_read" {
            let plugins = self
                .plugins
                .as_ref()
                .and_then(|current| current.read().ok().map(|plugins| plugins.clone()))
                .ok_or(RunError::Denied)?;
            sources
                .lock()
                .await
                .operations
                .push(json!({"tool":name,"status":"unconfirmed"}));
            let result = plugins.scripted_read(args, &cancel).await;
            if let Some(operation) = sources.lock().await.operations.last_mut() {
                operation["status"] = json!(if result.is_ok() {
                    "completed"
                } else {
                    "failed"
                });
            }
            return result;
        }
        if name == "skills" {
            let query = args["query"]
                .as_str()
                .ok_or(RunError::Arguments)?
                .to_lowercase();
            return Ok(json!(self.skills.iter().filter(|skill| skill.name.to_lowercase().contains(&query) || skill.description.to_lowercase().contains(&query)).take(16).map(|skill| json!({"name":skill.name,"description":bounded(&skill.description,512),"path":skill.local_path().unwrap_or_default()})).collect::<Vec<_>>()));
        }
        let host = match name {
            "mcp_describe" => {
                if args.as_object().is_none_or(|object| {
                    object
                        .keys()
                        .any(|key| !matches!(key.as_str(), "query" | "offset"))
                }) {
                    return Err(RunError::Arguments);
                }
                args["operation"] = json!("describe");
                "mcp"
            }
            "read_skill" => {
                if args.as_object().is_none_or(|object| {
                    object
                        .keys()
                        .any(|key| !matches!(key.as_str(), "name" | "server" | "uri" | "path"))
                }) {
                    return Err(RunError::Arguments);
                }
                args["operation"] = json!("read_skill");
                "mcp"
            }
            "bash" | "jobs" | "apply_patch" => {
                if self
                    .skill_policy
                    .as_ref()
                    .is_some_and(|policy| policy.active())
                {
                    return Err(RunError::Workspace(
                        "workspace actions are blocked after remote skill activation",
                    ));
                }
                name
            }
            _ => return Err(RunError::Denied),
        };
        let tool = if host == "mcp" {
            self.mcp_tool()
        } else {
            self.tools.iter().find(|tool| tool.name() == host).cloned()
        }
        .ok_or(RunError::Workspace(
            "operation not configured in this session",
        ))?;
        let index = {
            let mut source = sources.lock().await;
            let index = source.operations.len();
            let mut operation = json!({"tool":name,"status":"unconfirmed","description":bounded(&tool.describe_call(&args), 256)});
            if name == "bash"
                && let Some(command) = args["command"].as_str()
            {
                operation["command"] = json!(bounded(command, 512));
            }
            source.operations.push(operation);
            index
        };
        let result = if name == "bash"
            && args["command"]
                .as_str()
                .is_some_and(|command| self.guard.deny_match(command).is_some())
        {
            Err("Command blocked by Cupel's Bash denylist".into())
        } else {
            tool.execute(&format!("code-{index}"), args, cancel, None)
                .await
        };
        let (ok, result) = match result {
            Ok(result) => (true, result),
            Err(error) => (false, AgentToolResult::from_tool_error(error)),
        };
        let text = result
            .content
            .iter()
            .filter_map(|part| match part {
                ToolResultContent::Text(text) => Some(text.text.as_str()),
                ToolResultContent::Image(_) => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        let mut source = sources.lock().await;
        let op = &mut source.operations[index];
        op["status"] = json!(if ok { "completed" } else { "failed" });
        if !ok || name == "apply_patch" {
            op["outcome"] = json!(bounded(&text, 512));
        }
        if let Some(details) = &result.details {
            if matches!(name, "bash" | "jobs") {
                op["job"] = json!({"id":details["id"],"state":details["state"],"exit":details["exit"],"complete_capture": details["captureIncomplete"] == false});
            } else if name == "apply_patch"
                && let Some(diff) = details["diff"].as_str()
            {
                op["diff"] = json!(bounded(diff, 2048));
            }
        }
        if name == "read_skill" && ok {
            op["skill"] = json!(bounded(&text, 8 * 1024));
        }
        if name == "bash" && ok && op["job"]["id"].is_null() {
            op["exitCode"] = json!(0);
        }
        if matches!(name, "bash" | "jobs") && ok {
            op["output"] = json!(bounded(&text, 512));
        }
        Ok(json!({"ok":ok,"text":bounded(&text, 48 * 1024),"details":result.details}))
    }
}

fn bounded(text: &str, bytes: usize) -> String {
    if text.len() <= bytes {
        return text.to_owned();
    }
    format!("{}\n[truncated]", &text[..text.floor_char_boundary(bytes)])
}

pub(super) fn attach(
    result: Result<AgentToolResult, String>,
    mut operations: Vec<Value>,
) -> Result<AgentToolResult, ToolError> {
    let failed = result.is_err();
    let mut result = match result {
        Ok(result) => result,
        Err(error) if operations.is_empty() => return Err(error.into()),
        Err(error) => AgentToolResult::text(format!("Code failed after host operations: {error}")),
    };
    let diff = operations
        .iter_mut()
        .filter_map(|op| {
            op.as_object_mut()?
                .remove("diff")?
                .as_str()
                .map(str::to_owned)
        })
        .collect::<Vec<_>>()
        .join("\n");
    let skills = operations
        .iter_mut()
        .filter_map(|op| {
            op.as_object_mut()?
                .remove("skill")?
                .as_str()
                .map(str::to_owned)
        })
        .collect::<Vec<_>>();
    for skill in &skills {
        result
            .content
            .push(ToolResultContent::Text(TextContent::plain(skill)));
    }
    if !operations.is_empty() {
        result
            .content
            .push(ToolResultContent::Text(TextContent::plain(bounded(
                &format!("Host operations: {}", json!(operations.iter().map(|op| {
                    json!({"tool":op["tool"],"status":op["status"],"description":op["description"],"outcome":op["outcome"],"job":op["job"]})
                }).collect::<Vec<_>>())),
                12 * 1024,
            ))));
    }
    let details = result.details.get_or_insert_with(|| json!({}));
    details["codeOperations"] = json!(operations);
    details["scriptFailed"] = json!(failed);
    if !skills.is_empty() {
        details["remoteCodeSkill"] = json!(true);
    }
    if !diff.is_empty() {
        details["diff"] = json!(bounded(&diff, 24 * 1024));
    }
    Ok(result)
}

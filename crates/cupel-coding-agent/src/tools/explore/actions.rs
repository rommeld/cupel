use std::sync::Arc;

use cupel_agent::types::{AgentTool, AgentToolResult};
use cupel_core::types::{TextContent, ToolResultContent};
use serde_json::{Value, json};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use super::Sources;
use crate::mcp::worker::RunError;

pub(super) const WORKSPACE_NAMES: &[&str] =
    &["grep", "read", "bash", "jobs", "apply_patch", "skills"];
pub(super) const MCP_NAMES: &[&str] = &["mcp_describe", "read_skill", "mcp_read"];
pub(super) const DESCRIPTION: &str = "Stateless Monty Python. Call grep({pattern,...}), read({path,...}), bash({command,timeout,...}), jobs({action,id,...}), apply_patch({input,expectedObservations}), or skills({query}), each with one dict. Return the final expression. Read returns text and the live observation ID as observation; grep returns hits. Shell and patch return {ok,text,details}. Patches require observed existing files. Do not edit for review or advice. Shell effects cannot be undone.";
pub(super) const MCP_DESCRIPTION: &str = "Stateless Monty Python. Default workspace scope supports grep, read, bash, jobs, apply_patch, and skills. Pass scope: mcp for one remote operation: mcp_describe({query}), read_skill({name,path?}), or mcp_read({server,name,revision,arguments}). Remote skills must be listed and approved. MCP scope has no workspace operations. Return the final expression. Patches require current observations. Shell effects cannot be undone.";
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
                if args["name"].as_str().is_none_or(str::is_empty)
                    || args.as_object().is_none_or(|object| {
                        object
                            .keys()
                            .any(|key| !matches!(key.as_str(), "name" | "path"))
                    })
                {
                    return Err(RunError::Workspace(
                        "read_skill requires a listed skill name, not a server or URI",
                    ));
                }
                args["operation"] = json!("read_listed_skill");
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
            if name == "jobs" {
                operation["action"] = args["action"].clone();
                operation["wait_ms"] = args["wait_ms"].clone();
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
        let mut details = result.details;
        let command = matches!(name, "bash" | "jobs");
        let mut command_ok = None;
        let mut started = false;
        if command {
            let details = details.get_or_insert_with(|| json!({}));
            let state = details["state"].as_str();
            let has_job = details["id"].is_string();
            started = ok
                && name == "bash"
                && has_job
                && matches!(state, None | Some("running" | "stopping"));
            command_ok = match state {
                Some("exited") => Some(details["exit"]["exitCode"].as_i64() == Some(0)),
                Some("timedOut" | "stopped" | "failed") => Some(false),
                _ if name == "bash" && !started && !has_job => Some(ok),
                _ => None,
            };
            if has_job {
                op["job"] = json!({"id":details["id"],"state":details["state"],"exit":details["exit"],"complete_capture":details["captureIncomplete"] == false});
            }
            if name == "bash" && !has_job {
                op["exitCode"] = if ok {
                    json!(0)
                } else {
                    details["exitCode"].clone()
                };
            }
            op["timedOut"] = json!(state == Some("timedOut") || details["timedOut"] == true);
            op["commandOk"] = json!(command_ok);
        }
        op["status"] = json!(if !ok {
            "failed"
        } else if started {
            "started"
        } else {
            "completed"
        });
        if !ok || name == "apply_patch" {
            op["outcome"] = json!(bounded(&text, 512));
        }
        op["categories"] = json!(crate::modes::tool_failure_categories(name, ok, &text));
        if name == "apply_patch"
            && let Some(diff) = details
                .as_ref()
                .and_then(|details| details["diff"].as_str())
        {
            op["diff"] = json!(bounded(diff, 2048));
        }
        if name == "read_skill" && ok {
            op["skill"] = json!(text);
        }
        if command && ok {
            op["output"] = json!(bounded(&text, 512));
        }
        const TEXT_BYTES: usize = 48 * 1024;
        let selected = if command {
            let clipped = text.len() > TEXT_BYTES;
            let details = details.get_or_insert_with(|| json!({}));
            details["truncated"] = json!(clipped || details["truncated"] == true);
            op["truncated"] = details["truncated"].clone();
            if clipped {
                let keep = TEXT_BYTES - "[truncated]\n".len();
                format!(
                    "[truncated]\n{}",
                    &text[text.ceil_char_boundary(text.len() - keep)..]
                )
            } else {
                text
            }
        } else {
            bounded(&text, TEXT_BYTES)
        };
        Ok(json!({"ok":ok,"commandOk":command_ok,"text":selected,"details":details}))
    }
}

fn bounded(text: &str, bytes: usize) -> String {
    if text.len() <= bytes {
        return text.to_owned();
    }
    format!("{}\n[truncated]", &text[..text.floor_char_boundary(bytes)])
}

pub(super) fn attach(
    result: Result<AgentToolResult, (String, &'static str)>,
    mut operations: Vec<Value>,
) -> AgentToolResult {
    let (mut result, failure) = match result {
        Ok(result) => (result, None),
        Err((error, category)) => (
            AgentToolResult::text(format!("Code failed: {error}")),
            Some(category),
        ),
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
    let details = result.details.get_or_insert_with(|| json!({}));
    details["codeOperations"] = json!(operations);
    details["scriptFailed"] = json!(failure.is_some());
    if let Some(category) = failure {
        details["scriptFailureKind"] = json!(category);
    }
    if !skills.is_empty() {
        details["remoteCodeSkill"] = json!(true);
    }
    if !diff.is_empty() {
        details["diff"] = json!(bounded(&diff, 24 * 1024));
    }
    result
}

use std::sync::{Arc, LazyLock};

use cupel_agent::types::{AgentTool, AgentToolResult, ToolError};
use cupel_core::types::{TextContent, ToolResultContent};
use serde_json::{Value, json};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use super::Sources;
use crate::mcp::worker::RunError;

pub(super) const WORKSPACE_NAMES: &[&str] =
    &["grep", "read", "bash", "jobs", "apply_patch", "skills"];
pub(super) const MCP_NAMES: &[&str] = &["mcp_describe", "read_skill", "mcp_read"];
pub(super) const DESCRIPTION: &str = "Stateless Monty Python. Pass one positional dict per host function, \
    no keyword arguments. Use True, False, None. Return the final expression. \
    Default workspace: grep({'pattern':'TODO'}), read({'path':'src/lib.rs'}), \
    bash({'command':'git status', 'timeout':10, 'background':False}), \
    jobs({'action':'wait','id':job_id}), apply_patch({'input':patch,'expectedObservations':[obs]}), \
    skills({'query':'review'}). Bash timeout is in seconds. Shell and patch return {ok,text,details}. \
    grep returns hits; read returns text and the current observation ID as observation for patches. \
    Existing files require current observations. \
    Do not edit for review or advice. Shell effects cannot be undone.";

pub(super) static MCP_DESCRIPTION: LazyLock<String> = LazyLock::new(|| {
    [
        DESCRIPTION,
        " For MCP, pass scope: mcp (no workspace operations). Use one host function per script: \
         mcp_describe({'query':'issue'}), read_skill({'name':'mcp:tracker/review'}), or for granted reads \
         mcp_read({'server':'tracker','name':'tracker_issue__...','revision':'abc','arguments':{'id':1}}). \
         Replace example values from discovery; use python_name if present, otherwise name, \
         as the mcp_read name string, never as a function. Remote skills must be listed and approved; \
         read_skill accepts an optional path after activation. \
         For hosted tools marked call: approval or read, pass call: {server,name,arguments} \
         with the exact discovered name and omit code. Cupel prompts for approval when required.",
    ]
    .concat()
});

pub(super) const STUBS: &str = "
from typing import Any
def bash(args: dict[str, Any], /) -> dict[str, Any]: ...
def jobs(args: dict[str, Any], /) -> dict[str, Any]: ...
def apply_patch(args: dict[str, Any], /) -> dict[str, Any]: ...
def skills(args: dict[str, str], /) -> list[dict[str, str]]: ...
";
pub(super) const MCP_STUBS: &str = "
from typing import Any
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

    fn current_plugins(&self) -> Result<crate::mcp::Plugins, RunError> {
        self.plugins
            .as_ref()
            .and_then(|current| current.read().ok().map(|plugins| plugins.clone()))
            .ok_or(RunError::Denied)
    }

    pub(super) async fn hosted_call(
        &self,
        args: Value,
        cancel: &CancellationToken,
    ) -> Result<AgentToolResult, ToolError> {
        self.current_plugins()?.hosted_call(args, cancel).await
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
            let plugins = self.current_plugins()?;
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
                args["operation"] = json!("describe_for_code");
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
        if command && (!ok || command_ok == Some(false)) {
            let tail = clipped_tail(&text, 512);
            op["outcome"] = json!(tail.as_deref().unwrap_or(&text));
        } else if !ok || name == "apply_patch" {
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
            clipped_tail(&text, TEXT_BYTES).unwrap_or(text)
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

fn clipped_tail(text: &str, bytes: usize) -> Option<String> {
    const MARKER: &str = "[truncated]\n";
    if text.len() <= bytes {
        return None;
    }
    let start = text.ceil_char_boundary(text.len() - (bytes - MARKER.len()));
    Some(format!("{MARKER}{}", &text[start..]))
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

#[cfg(test)]
mod tests {
    use super::clipped_tail;

    proptest::proptest! {
        #[test]
        fn prop_diagnostic_is_longest_utf8_suffix_in_budget(
            part in "[aé界🙂\\n]{1,14}", repeats in 1_usize..100, budget in 12_usize..512,
        ) {
            let text = part.repeat(repeats);
            for limit in [budget, 512] {
                let clipped = clipped_tail(&text, limit);
                assert_eq!(clipped.is_some(), text.len() > limit);
                if let Some(output) = clipped {
                    let tail = output.strip_prefix("[truncated]\n").unwrap();
                    let lost = text.strip_suffix(tail).unwrap();
                    assert!(output.len() <= limit);
                    assert!(output.len() + lost.chars().next_back().unwrap().len_utf8() > limit);
                }
            }
        }
    }
}

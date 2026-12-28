use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use cupel_agent::types::{AgentTool, AgentToolResult, ToolError, ToolExecutionMode, ToolUpdateFn};
use cupel_core::types::{ImageContent, ToolResultContent};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use super::grep::GrepTool;
use super::read::{ReadOutput, ReadTool};
use crate::mcp::worker::{self, Budget, RunError};

const BUDGET: Budget = Budget {
    calls: 32,
    result_bytes: 64 * 1024,
};
const STUBS: &str = "from typing import Literal, NotRequired, TypedDict
Query = TypedDict('Query', {'pattern': str, 'path': NotRequired[str], 'glob': NotRequired[str], 'ignoreCase': NotRequired[bool], 'literal': NotRequired[bool], 'context': NotRequired[int], 'limit': NotRequired[int], 'outputMode': NotRequired[Literal['content', 'files']]})
Hit = TypedDict('Hit', {'path': str, 'line': int, 'text': str, 'context': bool, 'truncated': bool, 'more': NotRequired[bool]})
Window = TypedDict('Window', {'path': str, 'offset': NotRequired[int], 'limit': NotRequired[int]})
Source = TypedDict('Source', {'path': str, 'text': str, 'totalLines': int, 'truncated': bool, 'image': NotRequired[str]})
def grep(query: Query, /) -> list[Hit]: ...
def read(window: Window, /) -> Source: ...
";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    code: Option<String>,
    call: Option<Value>,
    #[serde(default)]
    scope: Scope,
}

#[derive(Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Scope {
    #[default]
    Workspace,
    Mcp,
}

pub(crate) fn remote_scope(args: &Value) -> Result<bool, ToolError> {
    Ok(serde_json::from_value::<Args>(args.clone())?.scope == Scope::Mcp)
}

pub(crate) struct ExploreTool {
    cwd: PathBuf,
    reader: Arc<ReadTool>,
    grep: Arc<GrepTool>,
    worker: PathBuf,
    code: bool,
    actions: Option<actions::Actions>,
}

mod actions;
pub(crate) use actions::Actions;

#[derive(Default)]
struct Sources {
    searches: Vec<String>,
    reads: Vec<Value>,
    headers: Vec<String>,
    image: Option<(Value, ImageContent)>,
    operations: Vec<Value>,
    callbacks: usize,
}

impl ExploreTool {
    pub(crate) fn new(
        cwd: &Path,
        reader: Arc<ReadTool>,
        grep: Arc<GrepTool>,
        worker: PathBuf,
    ) -> Self {
        Self {
            cwd: cwd.to_owned(),
            reader,
            grep,
            worker,
            code: false,
            actions: None,
        }
    }

    pub(crate) fn with_actions(mut self, actions: Actions) -> Self {
        self.code = true;
        self.actions = Some(actions);
        self
    }

    async fn dispatch(
        &self,
        root: &Path,
        sources: &Mutex<Sources>,
        name: String,
        args: Value,
        cancel: CancellationToken,
    ) -> Result<Value, RunError> {
        match name.as_str() {
            "grep" => {
                let (hits, identity) =
                    self.grep.hits(args, root, cancel).await.map_err(|_error| {
                        RunError::Workspace(
                            "grep failed; check the workspace path, pattern and result size",
                        )
                    })?;
                sources.lock().await.searches.push(identity);
                Ok(hits)
            }
            "read" => {
                let path = args["path"].clone();
                let output =
                    ReadOutput::fetch_scoped(&self.reader, args, cancel, Some(root), self.code)
                        .await
                        .map_err(|_error| {
                            RunError::Workspace("read failed; check the workspace path and range")
                        })?;
                let mut sources = sources.lock().await;
                match output {
                    ReadOutput::Image(image) => {
                        if sources.image.is_some() {
                            return Err(RunError::Workspace("read one image per explore call"));
                        }
                        let handle = json!({"path":path,"text":"","totalLines":0,"truncated":false,"image":image.mime_type});
                        sources.image = Some((handle.clone(), image));
                        Ok(handle)
                    }
                    ReadOutput::Text {
                        path,
                        text,
                        header,
                        snapshot,
                        details,
                        ..
                    } => {
                        let mut value = json!({"path":path,"text":text,"totalLines":details["totalLines"],"truncated":details["truncated"]});
                        if self.code
                            && let Some(id) = details.get("observation")
                        {
                            value["observation"] = id.clone();
                        }
                        sources.reads.push(details);
                        sources.headers.push(header);
                        sources.headers.extend(snapshot);
                        Ok(value)
                    }
                }
            }
            _ => {
                self.actions
                    .as_ref()
                    .ok_or(RunError::Denied)?
                    .dispatch(sources, &name, args, cancel)
                    .await
            }
        }
    }
}

impl Sources {
    fn finish(self, root: &Path, selection: &Value) -> Result<AgentToolResult, ToolError> {
        let mut text = selection.to_string();
        if !self.headers.is_empty() {
            text.push_str("\n\nScript read ranges (selection may be smaller):\n");
            text.push_str(&self.headers.join("\n"));
        }
        if text.len() > BUDGET.result_bytes {
            return Err("explore result with source metadata exceeds 64 KiB".into());
        }
        let mut result = AgentToolResult::text(text);
        if let Some((handle, image)) = self.image
            && selection == &handle
        {
            result.content.push(ToolResultContent::Image(image));
        }
        let skills: Vec<_> = self
            .reads
            .iter()
            .filter_map(|read| read["skill"].as_str())
            .collect();
        let mut details = json!({"checkout":root,"reads":self.reads,"searches":self.searches});
        if !skills.is_empty() {
            details["skill"] = json!(skills.join(", "));
        }
        result.details = Some(details);
        Ok(result)
    }
}

#[async_trait::async_trait]
impl AgentTool for ExploreTool {
    fn name(&self) -> &str {
        if self.code { "code" } else { "explore" }
    }

    fn description(&self) -> &str {
        if let Some(actions) = &self.actions {
            return if actions.has_mcp() {
                &actions::MCP_DESCRIPTION
            } else {
                actions::DESCRIPTION
            };
        }
        "Chain workspace grep and read in typed Monty Python. Use their usual argument dicts. \
         grep returns a list of {path,line,text,context,truncated} (last hit may have more=true). \
         read returns {path,text,totalLines,truncated}. Return the image read directly to attach it. \
         Only the final JSON expression and read observation metadata reach you. No other tools or direct I/O. \
         32 calls, 64 KiB output. Example: [read({'path':h['path'],'offset':h['line'],'limit':5})['text'] for h in grep({'pattern':'struct Foo'})]"
    }

    fn parameters(&self) -> Value {
        if self.actions.as_ref().is_some_and(Actions::has_mcp) {
            return json!({
                "type":"object",
                "properties":{
                    "scope":{"type":"string","enum":["workspace","mcp"]},
                    "code":{
                        "type":"string",
                        "description":"Monty Python; omit when passing call. For r = mcp_read(...), prefer structured data via r.get('data') when present. \
                            r['blocks'] contains descriptors with type, handle and optional text. \
                            Text over 1 KiB or beyond the inline budget is omitted. \
                            Use b.get('text', '') for each block."
                    },
                    "call":{
                        "type":"object",
                        "description":"One direct hosted MCP call; requires scope: mcp, without code",
                        "properties":{
                            "server":{"type":"string"},
                            "name":{"type":"string","description":"Exact name from mcp_describe"},
                            "arguments":{"type":"object"},
                        },
                        "required":["server","name","arguments"],
                        "additionalProperties":false,
                    },
                },
                "additionalProperties":false,
            });
        }
        json!({"type":"object","properties":{"code":{"type":"string"}},"required":["code"],"additionalProperties":false})
    }

    fn execution_mode(&self) -> Option<ToolExecutionMode> {
        self.code.then_some(ToolExecutionMode::Sequential)
    }

    async fn execute(
        &self,
        _: &str,
        args: Value,
        cancel: CancellationToken,
        on_update: Option<ToolUpdateFn>,
    ) -> Result<AgentToolResult, ToolError> {
        let Args { code, call, scope } = match serde_json::from_value::<Args>(args) {
            Ok(args) => args,
            Err(error) if self.code => {
                return Ok(actions::attach(
                    Err((error.to_string(), "arguments")),
                    Vec::new(),
                ));
            }
            Err(error) => return Err(error.into()),
        };
        let remote = scope == Scope::Mcp;
        let mcp = self
            .actions
            .as_ref()
            .filter(|actions| remote && actions.has_mcp());
        if remote && mcp.is_none() {
            return Ok(actions::attach(
                Err(("MCP scope is unavailable".into(), "host_operation")),
                Vec::new(),
            ));
        }
        let code = match (code, call, mcp) {
            (Some(code), None, _) => code,
            (None, Some(call), Some(actions)) => return actions.hosted_call(call, &cancel).await,
            _ if self.code => {
                let message = "Provide either code or call, not both. call requires scope: mcp";
                return Ok(actions::attach(
                    Err((message.into(), "arguments")),
                    Vec::new(),
                ));
            }
            _ => return Err("explore requires code".into()),
        };
        let root = if remote {
            self.cwd.clone()
        } else {
            tokio::fs::canonicalize(&self.cwd).await?
        };
        let sources = Mutex::new(Sources::default());
        let token = cancel.child_token();
        let _guard = token.drop_guard_ref();
        let (names, declarations, limit): (&[&str], _, _) = if remote {
            (
                actions::MCP_NAMES,
                actions::MCP_STUBS.to_owned(),
                Duration::from_secs(240),
            )
        } else if self.actions.is_some() {
            (
                actions::WORKSPACE_NAMES,
                format!(
                    "{}{extra}",
                    STUBS.replace(
                        "'image': NotRequired[str]",
                        "'image': NotRequired[str], 'observation': NotRequired[str]"
                    ),
                    extra = actions::STUBS
                ),
                Duration::from_secs(240),
            )
        } else {
            (&["grep", "read"], STUBS.into(), Duration::from_secs(10))
        };
        let dispatch = |name: String, args: Value| {
            if self.code
                && let Some(update) = &on_update
            {
                let path = args.get("path").and_then(Value::as_str).unwrap_or(".");
                update(AgentToolResult::text(format!("{name} {path:?}")));
            }
            let token = &token;
            let sources = &sources;
            let root = &root;
            async move {
                if token.is_cancelled() {
                    return Err(RunError::Cancelled);
                }
                if remote {
                    let mut source = sources.lock().await;
                    if source.callbacks != 0 {
                        return Err(RunError::Workspace(
                            "MCP scope permits only one host call per script",
                        ));
                    }
                    source.callbacks += 1;
                }
                let trace_read = self.code && matches!(name.as_str(), "read" | "grep" | "skills");
                let result = self
                    .dispatch(root, sources, name.clone(), args, token.clone())
                    .await;
                if trace_read {
                    sources.lock().await.operations.push(json!({"tool":name,"status":if result.is_ok() {"completed"} else {"failed"}}));
                }
                if token.is_cancelled() {
                    return Err(RunError::Cancelled);
                }
                result
            }
        };
        let selection = if self.code && !remote {
            worker::run_draining_host(
                &self.worker,
                BUDGET,
                code,
                names,
                declarations,
                token.clone(),
                limit,
                dispatch,
            )
            .await
        } else {
            worker::run_with_deadline(
                &self.worker,
                BUDGET,
                code,
                names,
                declarations,
                &token,
                limit,
                dispatch,
            )
            .await
        }
        .map_err(|error| {
            let category = error.category();
            let message = match error {
                RunError::ScriptFailure(failure) => failure.to_string(),
                RunError::Workspace(message) | RunError::UnsupportedJson(message) => message.into(),
                RunError::Cancelled => "explore cancelled".into(),
                RunError::Timeout => "explore timed out".into(),
                RunError::WorkerUnavailable => "explore requires a compatible Monty worker".into(),
                RunError::CallLimit => "explore exceeded the host call limit".into(),
                RunError::CodeLimit => "explore code exceeds 16 KiB".into(),
                RunError::IntegerRange => "integer is outside the supported JSON range".into(),
                RunError::JsonValue | RunError::ResultLimit => {
                    "explore value exceeds the JSON budget".into()
                }
                other if self.code => other.to_string(),
                _ => "explore failed; use only grep and read with one positional dict each".into(),
            };
            (message, category)
        });
        let mut sources = sources.into_inner();
        let operations = std::mem::take(&mut sources.operations);
        let result = selection.and_then(|selected| {
            sources
                .finish(&root, &selected)
                .map_err(|error| (error.to_string(), "limit"))
        });
        if self.code {
            Ok(actions::attach(result, operations))
        } else {
            result.map_err(|(error, _)| error.into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::instruction_cache::InstructionCache;
    use crate::search::GrepSearch;
    use crate::tools::apply_patch::ApplyPatchTool;

    fn explore(cwd: &Path, reader: Arc<ReadTool>) -> ExploreTool {
        ExploreTool::new(
            cwd,
            reader,
            Arc::new(GrepTool::new(cwd, Arc::new(GrepSearch::new(cwd)))),
            std::env::var_os("CUPEL_TEST_MONTY").unwrap().into(),
        )
    }

    async fn execute(tool: &ExploreTool, code: &str) -> Result<AgentToolResult, ToolError> {
        tool.execute(
            "explore",
            json!({"code":code}),
            CancellationToken::new(),
            None,
        )
        .await
    }

    fn code_tool(cwd: &Path) -> ExploreTool {
        let recorder = crate::session::SessionRecorder::new(None, cwd, "code-json", "fixture");
        explore(cwd, Arc::new(ReadTool::new(cwd))).with_actions(crate::bootstrap::code_actions(
            cwd,
            &recorder.source_observations(),
            &recorder.jobs(),
            &recorder.undo(),
            Arc::new(crate::guard::BashGuard::new(&[]).0),
        ))
    }

    #[tokio::test]
    #[ignore = "requires CUPEL_TEST_MONTY"]
    async fn code_json_tuple_results_are_arrays() {
        let project = tempfile::tempdir().unwrap();
        let tool = code_tool(project.path());
        for (code, expected) in [
            ("('ok', 1)", json!(["ok", 1])),
            (
                "{'nested': ((), (True, None))}",
                json!({"nested": [[], [true, null]]}),
            ),
        ] {
            let output = execute(&tool, code).await.unwrap();
            let ToolResultContent::Text(selected) = &output.content[0] else {
                panic!("expected a JSON selection")
            };
            assert_eq!(selected.text, expected.to_string(), "{code}");
            assert_eq!(output.details.unwrap()["scriptFailed"], false);
        }
    }

    #[tokio::test]
    #[ignore = "requires CUPEL_TEST_MONTY"]
    async fn code_json_unsupported_values_are_not_budget_errors() {
        let project = tempfile::tempdir().unwrap();
        let tool = code_tool(project.path());
        for (code, diagnostic, category) in [
            ("{1, 2}", "unsupported JSON type: set", "runtime"),
            (
                "{1: 'value'}",
                "JSON object keys must be strings",
                "runtime",
            ),
            (
                "18446744073709551616",
                "outside the supported JSON range",
                "limit",
            ),
            ("('x' * 65536,)", "exceeds the JSON budget", "limit"),
        ] {
            let output = execute(&tool, code).await.unwrap();
            let ToolResultContent::Text(error) = &output.content[0] else {
                panic!("expected a diagnostic")
            };
            assert!(error.text.contains(diagnostic), "{code}: {}", error.text);
            let details = output.details.unwrap();
            assert_eq!(details["scriptFailed"], true);
            assert_eq!(details["scriptFailureKind"], category);
        }
    }

    #[tokio::test]
    #[ignore = "requires CUPEL_TEST_MONTY"]
    async fn code_records_observed_patches_even_if_the_script_fails() {
        let project = tempfile::tempdir().unwrap();
        let cwd = project.path();
        let file = cwd.join("example.txt");
        std::fs::write(&file, "before\n").unwrap();
        let recorder = crate::session::SessionRecorder::new(
            Some(cwd.join("home")),
            cwd,
            "code-audit",
            "fixture",
        );
        let undo = recorder.undo();
        undo.begin_turn().await;
        let observations = recorder.source_observations();
        let guard = Arc::new(crate::guard::BashGuard::new(&["blocked-marker".into()]).0);
        let tool = explore(
            cwd,
            Arc::new(ReadTool::new(cwd).with_observations(Arc::clone(&observations))),
        )
        .with_actions(crate::bootstrap::code_actions(
            cwd,
            &observations,
            &recorder.jobs(),
            &undo,
            guard,
        ));
        let denied = execute(
            &tool,
            "bash({'command':'printf blocked-marker > forbidden'})",
        )
        .await
        .unwrap();
        assert_eq!(
            denied.details.unwrap()["codeOperations"][0]["status"],
            "failed"
        );
        assert!(!cwd.join("forbidden").exists());
        let script = "source = read({'path':'example.txt'})\napply_patch({'input':'*** Begin Patch\\n*** Update File: example.txt\\n@@\\n-before\\n+after\\n*** End Patch','expectedObservations':[source['observation']]})\n1 // 0";
        let output = execute(&tool, script).await.unwrap();
        let details = output.details.unwrap();
        assert_eq!(details["scriptFailed"], true);
        assert_eq!(details["codeOperations"][0]["tool"], "read");
        assert_eq!(details["codeOperations"][1]["tool"], "apply_patch");
        assert_eq!(details["codeOperations"][1]["status"], "completed");
        assert!(details["diff"].as_str().unwrap().contains("after"));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "after\n");
        undo.undo().await.unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "before\n");
    }

    #[tokio::test]
    #[ignore = "requires CUPEL_TEST_MONTY"]
    async fn code_records_a_bounded_failure_tail_when_the_script_returns_something_else() {
        let project = tempfile::tempdir().unwrap();
        let tool = code_tool(project.path());
        let result = execute(
            &tool,
            "bash({'command': 'printf %0600d 0; echo; echo fixture-failure-tail; exit 7'})\nTrue",
        )
        .await
        .unwrap();
        assert!(matches!(&result.content[0], ToolResultContent::Text(t) if t.text == "true"));
        let details = result.details.unwrap();
        let command = &details["codeOperations"][0];
        assert_eq!(command["commandOk"], false);
        let diagnostic = command["outcome"].as_str().unwrap();
        assert!(diagnostic.contains("fixture-failure-tail"), "{diagnostic}");
        assert!(diagnostic.starts_with("[truncated]\n"), "{diagnostic}");
        assert!(diagnostic.len() <= 512);
    }

    #[tokio::test]
    #[ignore = "requires CUPEL_TEST_MONTY"]
    async fn code_waits_for_a_long_command_and_selects_failure_evidence() {
        let project = tempfile::tempdir().unwrap();
        let cwd = project.path();
        let recorder = crate::session::SessionRecorder::new(None, cwd, "code-wait", "fixture");
        let guard = Arc::new(crate::guard::BashGuard::new(&[]).0);
        let tool = explore(cwd, Arc::new(ReadTool::new(cwd))).with_actions(
            crate::bootstrap::code_actions(
                cwd,
                &recorder.source_observations(),
                &recorder.jobs(),
                &recorder.undo(),
                guard,
            ),
        );
        let result = execute(&tool, "r = bash({'command':'sleep 11; printf \\\"setup\\\\nFAILED example_test\\\\ncleanup\\\\n\\\"; exit 1','timeout':18})\n[line for line in r['text'].splitlines() if line.startswith('FAILED ')]").await.unwrap();
        let ToolResultContent::Text(selected) = &result.content[0] else {
            panic!("expected selected text")
        };
        assert_eq!(selected.text, r#"["FAILED example_test"]"#);
        assert_eq!(
            result.details.unwrap()["codeOperations"][0]["status"],
            "failed"
        );
    }

    #[tokio::test]
    #[ignore = "requires CUPEL_TEST_MONTY"]
    async fn workspace_selection_and_patch_preconditions() {
        let cwd = std::env::temp_dir().join(format!("cupel-explore-{}", getrandom::u64().unwrap()));
        std::fs::create_dir_all(cwd.join(".git")).unwrap();
        let write = |path, text| std::fs::write(cwd.join(path), text).unwrap();
        write(".gitignore", "ignored.rs\n");
        write("ignored.rs", "struct Widget;\n");
        write("caller.rs", "use crate::Widget;\n");
        write("widget.rs", "private\nstruct Widget;\n");
        let observations = Arc::default();
        let patcher = ApplyPatchTool::new(&cwd).with_observations(Arc::clone(&observations));
        let tool = explore(
            &cwd,
            Arc::new(ReadTool::new(&cwd).with_observations(observations)),
        );
        let search = "hits = grep({'pattern':'Widget', 'glob':'*.rs', 'outputMode':'files'})";
        let result = execute(&tool, &format!("{search}\n[h['path'] for h in hits]"))
            .await
            .unwrap();
        assert_eq!(result.details.unwrap()["reads"], json!([]));
        assert!(
            matches!(result.content.as_slice(), [ToolResultContent::Text(t)] if t.text == r#"["widget.rs","caller.rs"]"#)
        );
        let result = execute(&tool, &format!("{search}\nprint(hits)\n\
            [read({{'path':h['path'], 'limit':h['line']}})['text'].splitlines()[-1] for h in hits[:1]]"))
            .await.unwrap();
        let details = result.details.unwrap();
        let id = details["reads"][0]["observation"].as_str().unwrap();
        let visible = serde_json::to_string(&result.content).unwrap();
        assert!(visible.contains(id) && visible.contains("struct Widget;"));
        assert!(!visible.contains("private") && !visible.contains("caller.rs"));
        let input = "*** Begin Patch\n*** Update File: widget.rs\n@@\n-struct Widget;\n+struct New;\n*** End Patch";
        let patch = || {
            patcher.execute(
                "patch",
                json!({"expectedObservations":[id],"input":input}),
                CancellationToken::new(),
                None,
            )
        };
        write("widget.rs", "changed\nstruct Widget;\n");
        assert!(
            patch()
                .await
                .unwrap_err()
                .to_string()
                .contains("Stale source")
        );
        write("widget.rs", "private\nstruct Widget;\n");
        patch().await.unwrap();
        assert_eq!(
            std::fs::read_to_string(cwd.join("widget.rs")).unwrap(),
            "private\nstruct New;\n"
        );
        std::fs::remove_dir_all(cwd).unwrap();
    }

    #[tokio::test]
    #[ignore = "requires CUPEL_TEST_MONTY"]
    async fn workspace_capabilities_and_limits() {
        let root =
            std::env::temp_dir().join(format!("cupel-explore-{}", getrandom::u64().unwrap()));
        let cwd = root.join("workspace");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::write(root.join("outside"), "private").unwrap();
        std::fs::write(cwd.join("widget.rs"), "x".repeat(20000)).unwrap();
        let tool = explore(&cwd, Arc::new(ReadTool::new(&cwd)));
        let read = "read({'path':'widget.rs'})['text']";
        let result = execute(&tool, read).await.unwrap();
        assert!(
            matches!(&result.content[0], ToolResultContent::Text(t) if t.text.contains(&"x".repeat(20000)))
        );
        let token = CancellationToken::new();
        token.cancel();
        let error = tool
            .execute("cancel", json!({"code":read}), token, None)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("cancelled"));
        for code in [
            "open('new', 'w')",
            "open('widget.rs').read()",
            "bash({})",
            "mcp({})",
            "read({'path':'../outside'})",
            "read({'path':'widget.rs','offset':'1'})",
            "grep({'path':'..','pattern':'private'})",
            "'x' * 65537",
        ] {
            assert!(execute(&tool, code).await.is_err(), "{code}");
        }
        let error = execute(
            &tool,
            "[len(read({'path':'widget.rs'})['text']) for _ in range(33)]",
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("host call limit"), "{error}");
        assert!(!cwd.join("new").exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    #[ignore = "requires CUPEL_TEST_MONTY"]
    async fn workspace_shares_snapshots_and_attaches_only_selected_images() {
        let cwd = std::env::temp_dir().join(format!("cupel-explore-{}", getrandom::u64().unwrap()));
        let skill = ".cupel/skills/check/SKILL.md";
        std::fs::create_dir_all(cwd.join(".cupel/skills/check")).unwrap();
        std::fs::write(
            cwd.join(skill),
            "---\nname: check\ndescription: Check work.\n---\nsnapshot body",
        )
        .unwrap();
        std::fs::write(cwd.join("icon.gif"), b"GIF89a").unwrap();
        let (skills, _) = crate::skills::discover(None, &cwd);
        let (cache, _, _) = InstructionCache::load(std::slice::from_ref(&cwd), &skills).await;
        let reader = Arc::new(ReadTool::new(&cwd).with_instructions(Arc::new(Mutex::new(cache))));
        reader
            .execute(
                "direct",
                json!({"path":skill}),
                CancellationToken::new(),
                None,
            )
            .await
            .unwrap();
        std::fs::write(cwd.join(skill), "changed").unwrap();
        let tool = explore(&cwd, reader);
        let image = "read({'path':'icon.gif'})";
        let result = execute(
            &tool,
            &format!("{image}\nread({{'path':'{skill}'}})['text']"),
        )
        .await
        .unwrap();
        assert_eq!(result.details.unwrap()["skill"], "check");
        assert!(
            matches!(result.content.as_slice(), [ToolResultContent::Text(t)] if t.text.contains("snapshot body") && t.text.contains("Session instruction snapshot"))
        );
        let selected = execute(&tool, image).await.unwrap();
        assert!(
            matches!(selected.content.last(), Some(ToolResultContent::Image(i)) if i.mime_type == "image/gif")
        );
        std::fs::remove_dir_all(cwd).unwrap();
    }
}

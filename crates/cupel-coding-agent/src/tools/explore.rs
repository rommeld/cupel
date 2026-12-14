use std::path::{Path, PathBuf};
use std::sync::Arc;

use cupel_agent::types::{AgentTool, AgentToolResult, ToolError, ToolUpdateFn};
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
    code: String,
}

pub(crate) struct ExploreTool {
    cwd: PathBuf,
    reader: Arc<ReadTool>,
    grep: Arc<GrepTool>,
    worker: PathBuf,
}

#[derive(Default)]
struct Sources {
    searches: Vec<String>,
    reads: Vec<Value>,
    headers: Vec<String>,
    image: Option<(Value, ImageContent)>,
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
        }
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
                let output = ReadOutput::fetch(&self.reader, args, cancel, Some(root))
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
                        let value = json!({"path":path,"text":text,"totalLines":details["totalLines"],"truncated":details["truncated"]});
                        sources.reads.push(details);
                        sources.headers.push(header);
                        sources.headers.extend(snapshot);
                        Ok(value)
                    }
                }
            }
            _ => Err(RunError::Denied),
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
        "explore"
    }

    fn description(&self) -> &str {
        "Chain workspace grep and read in typed Monty Python. Use their usual argument dicts. \
         grep returns a list of {path,line,text,context,truncated} (last hit may have more=true). \
         read returns {path,text,totalLines,truncated}. Return the image read directly to attach it. \
         Only the final JSON expression and read observation metadata reach you. No other tools or direct I/O. \
         32 calls, 64 KiB output. Example: [read({'path':h['path'],'offset':h['line'],'limit':5})['text'] for h in grep({'pattern':'struct Foo'})]"
    }

    fn parameters(&self) -> Value {
        json!({"type":"object","properties":{"code":{"type":"string"}},"required":["code"],"additionalProperties":false})
    }

    async fn execute(
        &self,
        _: &str,
        args: Value,
        cancel: CancellationToken,
        _: Option<ToolUpdateFn>,
    ) -> Result<AgentToolResult, ToolError> {
        let Args { code } = serde_json::from_value(args)?;
        let root = tokio::fs::canonicalize(&self.cwd).await?;
        let sources = Mutex::new(Sources::default());
        let token = cancel.child_token();
        let _guard = token.drop_guard_ref();
        let selection = worker::run_script(
            &self.worker,
            BUDGET,
            code,
            &["grep", "read"],
            STUBS.into(),
            &token,
            |name, args| self.dispatch(&root, &sources, name, args, token.clone()),
        )
        .await
        .map_err(|error| match error {
            RunError::ScriptFailure(failure) => failure.to_string(),
            RunError::Workspace(message) => message.into(),
            RunError::Cancelled => "explore cancelled".into(),
            RunError::Timeout => "explore timed out".into(),
            RunError::WorkerUnavailable => "explore requires a compatible Monty worker".into(),
            RunError::CallLimit => "explore exceeded the host call limit".into(),
            RunError::CodeLimit => "explore code exceeds 16 KiB".into(),
            RunError::JsonValue | RunError::IntegerRange | RunError::ResultLimit => {
                "explore value exceeds the JSON budget".into()
            }
            _ => "explore failed; use only grep and read with one positional dict each".into(),
        })?;
        sources.into_inner().finish(&root, &selection)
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

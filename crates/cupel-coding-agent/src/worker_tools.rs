//! ACP worker tools are restricted to a dedicated checkout. The caller must
//! still provide a filesystem and process sandbox.

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use cupel_agent::types::{AgentTool, AgentToolResult, ToolError, ToolUpdateFn};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::tools::patch_parser::{Hunk, parse_patch};

#[must_use]
pub fn tools(cwd: &Path, edit: bool) -> Vec<Arc<dyn AgentTool>> {
    crate::bootstrap::coding_tools(cwd)
        .into_iter()
        .filter(|tool| {
            matches!(tool.name(), "read" | "grep") || (edit && tool.name() == "apply_patch")
        })
        .map(|inner| {
            Arc::new(Scoped {
                inner,
                root: cwd.to_path_buf(),
            }) as Arc<dyn AgentTool>
        })
        .collect()
}

struct Scoped {
    inner: Arc<dyn AgentTool>,
    root: PathBuf,
}

impl Scoped {
    async fn path(&self, name: &str, write: bool, file_only: bool) -> Result<(), ToolError> {
        let path = crate::search::resolve_to_root(name, &self.root);
        let Ok(relative) = path.strip_prefix(&self.root) else {
            return Err("path outside worker checkout".into());
        };
        if write && relative.as_os_str().is_empty() {
            return Err("expected a checkout file".into());
        }
        let mut current = self.root.clone();
        for component in relative.components() {
            let Component::Normal(part) = component else {
                if component == Component::CurDir {
                    continue;
                }
                return Err("path outside worker checkout".into());
            };
            if write
                && part.to_str().is_none_or(|part| {
                    matches!(
                        part.to_ascii_lowercase().as_str(),
                        ".git" | ".github" | ".cupel" | ".gitmodules" | ".gitattributes"
                    )
                })
            {
                return Err("protected repository metadata".into());
            }
            current.push(part);
            match tokio::fs::symlink_metadata(&current).await {
                Ok(meta) if !meta.is_dir() && !meta.is_file() => {
                    return Err("expected a regular checkout path".into());
                }
                Ok(_) => {}
                Err(error) if write && error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        if file_only && !tokio::fs::metadata(current).await?.is_file() {
            return Err("expected a regular checkout file".into());
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl AgentTool for Scoped {
    fn name(&self) -> &str {
        self.inner.name()
    }
    fn description(&self) -> &str {
        self.inner.description()
    }
    fn parameters(&self) -> Value {
        self.inner.parameters()
    }

    async fn execute(
        &self,
        tool_call_id: &str,
        args: Value,
        cancel: CancellationToken,
        on_update: Option<ToolUpdateFn>,
    ) -> Result<AgentToolResult, ToolError> {
        match self.name() {
            "read" => {
                self.path(
                    args["path"].as_str().ok_or("read requires path")?,
                    false,
                    true,
                )
                .await?;
            }
            "grep" => {
                self.path(args["path"].as_str().unwrap_or("."), false, false)
                    .await?;
            }
            "apply_patch" => {
                for hunk in parse_patch(args["input"].as_str().ok_or("patch requires input")?)
                    .map_err(|error| error.to_string())?
                {
                    match hunk {
                        Hunk::AddFile { path, .. } | Hunk::DeleteFile { path } => {
                            self.path(&path, true, false).await?;
                        }
                        Hunk::UpdateFile {
                            path, move_path, ..
                        } => {
                            self.path(&path, true, false).await?;
                            if let Some(path) = move_path {
                                self.path(&path, true, false).await?;
                            }
                        }
                    }
                }
            }
            _ => return Err("tool unavailable in worker".into()),
        }
        self.inner
            .execute(tool_call_id, args, cancel, on_update)
            .await
    }
}

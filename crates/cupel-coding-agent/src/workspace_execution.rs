use thiserror::Error;

/// The installation's workspace execution boundary, independent of MCP selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceExecution {
    /// Native tools run without workspace isolation. The session cannot use authenticated MCP.
    Unsupported(UnsupportedWorkspace),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("this installation does not isolate native tools, hooks, and sibling sessions")]
pub struct UnsupportedWorkspace;

impl WorkspaceExecution {
    pub(crate) fn open() -> Self {
        Self::Unsupported(UnsupportedWorkspace)
    }
}

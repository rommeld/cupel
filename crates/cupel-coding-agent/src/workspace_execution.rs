use thiserror::Error;

/// The installation's workspace execution boundary, independent of MCP selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceExecution {
    /// Native tools run without workspace isolation. MCP mutations are unavailable.
    Unsupported(UnsupportedWorkspace),
    Protected(ProtectedCredentials),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("this installation does not isolate native tools, hooks, and sibling sessions")]
pub struct UnsupportedWorkspace;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProtectedCredentials {
    _verified_installation: (),
}

impl Default for WorkspaceExecution {
    fn default() -> Self {
        Self::open()
    }
}

impl WorkspaceExecution {
    #[must_use]
    pub fn open() -> Self {
        Self::Unsupported(UnsupportedWorkspace)
    }

    #[must_use]
    pub fn is_protected(self) -> bool {
        matches!(self, Self::Protected(_))
    }

    #[cfg(test)]
    pub(crate) fn synthetic() -> Self {
        Self::Protected(ProtectedCredentials {
            _verified_installation: (),
        })
    }
}

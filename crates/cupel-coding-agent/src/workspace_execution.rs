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

pub(crate) struct ProtectedCredentials {
    #[cfg(target_os = "macos")]
    keychain_access_group: String,
    _verified_installation: (),
}

#[cfg(target_os = "macos")]
impl ProtectedCredentials {
    pub(crate) fn keychain_access_group(&self) -> &str {
        &self.keychain_access_group
    }
}

impl WorkspaceExecution {
    #[must_use]
    pub fn open() -> Self {
        Self::Unsupported(UnsupportedWorkspace)
    }

    pub(crate) fn credential_access(self) -> Result<ProtectedCredentials, UnsupportedWorkspace> {
        match self {
            Self::Unsupported(reason) => Err(reason),
        }
    }
}

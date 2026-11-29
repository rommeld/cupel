use thiserror::Error;

/// The installation's workspace execution boundary, independent of MCP selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceExecution {
    /// Native tools run without workspace isolation. The session cannot use authenticated MCP.
    Unsupported(UnsupportedWorkspace),
    Protected(ProtectedCredentials),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("this installation does not isolate native tools, hooks, and sibling sessions")]
pub struct UnsupportedWorkspace;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProtectedCredentials {
    #[cfg(target_os = "macos")]
    keychain_access_group: &'static str,
    _verified_installation: (),
}

impl Default for WorkspaceExecution {
    fn default() -> Self {
        Self::open()
    }
}

#[cfg(target_os = "macos")]
impl ProtectedCredentials {
    pub(crate) fn keychain_access_group(&self) -> &str {
        self.keychain_access_group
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
            #[cfg(target_os = "macos")]
            keychain_access_group: "synthetic-not-an-access-group",
            _verified_installation: (),
        })
    }

    pub(crate) fn credential_access(self) -> Result<ProtectedCredentials, UnsupportedWorkspace> {
        match self {
            Self::Unsupported(reason) => Err(reason),
            Self::Protected(protection) => Ok(protection),
        }
    }
}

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
        if Self::requested() && verify_installation().is_ok() {
            return Self::Protected(ProtectedCredentials {
                _verified_installation: (),
            });
        }
        Self::Unsupported(UnsupportedWorkspace)
    }

    #[must_use]
    pub fn requested() -> bool {
        std::env::args_os()
            .nth(1)
            .is_some_and(|arg| arg == "protected")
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

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub fn verify_installation() -> std::io::Result<()> {
    use std::fs;
    use std::io;
    use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};
    use std::path::Path;

    let exe = Path::new("/usr/lib/cupel-protected/bin/cupel");
    let cwd = Path::new("/usr/lib/cupel-protected/project");
    let home = Path::new("/var/lib/cupel-control");
    let uid = rustix::process::getuid();
    let invalid = || io::Error::other("invalid protected installation");
    if uid.is_root()
        || uid != rustix::process::geteuid()
        || std::env::current_exe()? != exe
        || std::env::current_dir()? != cwd
        || crate::resources::config_home().as_deref() != Some(home)
    {
        return Err(io::Error::other(
            "start the protected binary as its control account with its configured home and project",
        ));
    }
    for path in [
        exe,
        cwd,
        home.parent().ok_or_else(invalid)?,
        Path::new("/run"),
    ] {
        for component in path.ancestors() {
            let metadata = fs::symlink_metadata(component)?;
            if metadata.file_type().is_symlink()
                || metadata.uid() != 0
                || metadata.mode() & 0o022 != 0
            {
                return Err(io::Error::other(format!(
                    "{} must be root-owned and not writable by other users",
                    component.display()
                )));
            }
        }
    }
    let host = fs::symlink_metadata(home)?;
    let socket = fs::symlink_metadata(crate::workspace_worker::SOCKET)?;
    if !host.is_dir()
        || host.uid() != uid.as_raw()
        || host.mode() & 0o777 != 0o700
        || !socket.file_type().is_socket()
        || socket.uid() != 0
        || socket.gid() != rustix::process::getegid().as_raw()
        || socket.mode() & 0o777 != 0o660
    {
        return Err(io::Error::other(format!(
            "unexpected control home or workspace socket permissions (home uid {}, mode {:o}; socket uid {}, gid {}, mode {:o})",
            host.uid(),
            host.mode(),
            socket.uid(),
            socket.gid(),
            socket.mode()
        )));
    }
    crate::workspace_worker::connection()?;
    Ok(())
}

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
pub fn verify_installation() -> std::io::Result<()> {
    Err(std::io::Error::other(
        "the protected installation requires Linux x86_64",
    ))
}

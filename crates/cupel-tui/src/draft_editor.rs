//! A private draft file owned for the duration of one user-initiated edit.

use std::io;
use std::path::Path;

use cupel_coding_agent::modes::TerminationSignals;
use tempfile::TempDir;
use tokio::process::Command;

pub(crate) struct DraftEditor {
    directory: TempDir,
    command: Command,
}

impl DraftEditor {
    pub(crate) fn prepare(draft: &str) -> io::Result<Self> {
        let setting = ["VISUAL", "EDITOR"]
            .into_iter()
            .filter_map(|name| std::env::var(name).ok())
            .find(|value| !value.trim().is_empty())
            .ok_or_else(|| io::Error::other("set $VISUAL or $EDITOR to edit the draft"))?;
        let path = Path::new(&setting);
        let words = if path.is_absolute() && path.is_file() {
            vec![setting]
        } else {
            shlex::split(&setting)
                .ok_or_else(|| io::Error::other("invalid quoting in editor command"))?
        };
        let (program, args) = words
            .split_first()
            .ok_or_else(|| io::Error::other("empty editor command"))?;
        let mut builder = tempfile::Builder::new();
        builder.prefix("cupel-draft-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            builder.permissions(std::fs::Permissions::from_mode(0o700));
        }
        let directory = builder.tempdir()?;
        let path = directory.path().join("prompt.md");
        std::fs::write(&path, draft)?;
        let mut command = Command::new(program);
        command.args(args).arg(path).kill_on_drop(true);
        Ok(Self { directory, command })
    }

    /// `None` means Cupel received a termination signal while the editor owned the terminal.
    pub(crate) async fn run(
        mut self,
        signals: &mut TerminationSignals,
    ) -> io::Result<Option<String>> {
        let mut child = self.command.spawn().map_err(|error| {
            io::Error::new(error.kind(), format!("could not launch editor: {error}"))
        })?;
        let status = loop {
            tokio::select! {
                status = child.wait() => break status?,
                signal = signals.recv() => {
                    // The editor shares our foreground process group and handles Ctrl+C itself.
                    if signal != 2 {
                        child.kill().await?;
                        return Ok(None);
                    }
                }
            }
        };
        if !status.success() {
            return Err(io::Error::other(format!("editor exited with {status}")));
        }
        // Editors can replace the file on save; reopen the path, not the original inode.
        std::fs::read_to_string(self.directory.path().join("prompt.md")).map(Some)
    }
}

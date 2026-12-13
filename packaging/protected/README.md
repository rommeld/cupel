# Install the protected coding TUI

Use a Linux x86_64 machine with systemd. The profile supports one workspace and one trusted operator per installation. It does not change ordinary Cupel sessions.

Use a trusted administrator and terminal for these steps. Do not give the workspace account or an ordinary agent passwordless access to the launcher, `sudo`, the system service manager, or the administrator's terminal. Root and processes that control the terminal are outside the isolation boundary.

1. Download the Linux x86_64 release archive and `sha256sums.txt`. Verify its checksum and extract it in a directory that workspace users cannot change. From the extracted directory, run:

	```sh
	sudo sh packaging/protected/install.sh "$PWD"
	```

	The installer requires a fresh installation. It creates two locked system accounts, installs root-owned binaries under `/usr/lib/cupel-protected`, and starts `cupel-workspace.socket`.
2. Put the files you want to edit in `/var/lib/cupel-workspace`. Give `cupel-workspace` ownership of the working copy. Do not put credentials there.
3. From an interactive terminal, run:

	```sh
	sudo /usr/lib/cupel-protected/start
	```

4. Configure your inference provider in this TUI. Register and sign in to your MCP server in `/plugin`. Use a browser outside the workspace for OAuth. The browser must be able to reach the TUI's loopback callback.
5. Before you approve an MCP write, review the registration, endpoint, tool, project, and arguments. Select **Send this operation once** to proceed. Select **Cancel** or press **Esc** to stop without sending.

The host account, `cupel-control`, owns the private Cupel home at `/var/lib/cupel-control`. Never run shells, older Cupel binaries, or workspace programs as this account. The launcher does not inherit your ordinary Cupel configuration or shell credentials.

The workspace worker sees the working copy at `/usr/lib/cupel-protected/project`. The host sees an empty, root-owned directory at that path. Reads, searches, edits, undo, shell jobs, and trusted project hooks run in the worker. The worker has a private temporary directory and loopback network, not host network access. Install build dependencies before starting the session. The host does not load project model settings, prompts, or skills from the working copy. Configure the host through its private Cupel home. Do not share that home with an ordinary installation.

If the worker disconnects, start a new session. Cupel does not run workspace tools in the host as a fallback. Update the root-owned binaries as administrator with sessions stopped. `/update` cannot replace them.

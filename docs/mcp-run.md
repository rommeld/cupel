# MCP code mode preview

`mcp.run` executes a short Python script in a fresh Monty subprocess. Each run can call approved read tools on one selected anonymous MCP server. Cupel validates arguments and structured results against the server's schemas. It rechecks the current home configuration and tool definition before each remote call.

## Authorize read tools

Add exact MCP wire tool names to `allow_read` in the Cupel home `config.toml`:

```toml
[mcp]
default = ["tracker"]

[mcp.servers.tracker]
url = "https://tracker.example/mcp"
auth = "none"
allow_read = ["list_issues", "get_owners"]
```

Use only operations you have verified are read-only. Cupel also requires the server to declare `readOnlyHint: true`, but that claim is not proof. Omitting `allow_read` grants no calls from Python. There is no cross-server dispatch.

For an anonymous server with a private certificate authority, set `tls_ca_pem` in its registration to the trusted CA certificate in PEM format. Use a TOML multiline string. Cupel uses only that CA for this registration and still checks the HTTPS hostname. The setting does not affect other registrations or system trust. Editing the endpoint or authentication method in `/plugin` clears the CA.

## Manage plugins in the TUI

Open `/plugin` and press **Ctrl+R** to register an endpoint. Enter an ID and an HTTPS URL. Use **Tab** to move between fields and the arrow keys to choose an authentication method. Press **Enter** to review the registration, then **Enter** to save it. New registrations start off and Cupel does not contact them until you enable them.

Search by ID or endpoint, select a row, and press **Enter** to open its actions. Choose **Edit registration** to review the current and proposed endpoint and authentication method. A binding change clears read grants and the session override for that ID. Choose **Remove registration** to delete the registration and its defaults after confirmation. Removal stops use in other live sessions without affecting other IDs at the same endpoint.

Choose a scope to change selection without editing the registration. Check the effective selection before applying the change.

- **Session** changes the open session. In-place hot reload keeps the override. A new or resumed session uses saved defaults.
- **Default → This project** saves a choice for the exact project directory shown in the popup. **Inherit** removes the project choice.
- **Default → All projects** changes the global default. Project defaults and session overrides still take precedence.

If a default edit conflicts with a change from another session, reload and review it again. Plain mode and ACP use saved defaults without opening the popup.

## Protected installations

No installation currently verifies the workspace isolation needed for authenticated MCP and mutation approval. These actions stay unavailable on unsupported installations. A setting cannot enable them.

On a protected installation, the registration's popup actions include **Sign in** for OAuth or **Set token** for a static header. Tokens go in a masked field, not into chat or `config.toml`. OAuth uses the registration's approved issuer, public client ID, and optional scopes under `[mcp.servers.<id>.oauth]`. The client must accept a loopback `/oauth/callback` redirect with a dynamic port. **Sign out** removes the local credential in all sessions without changing selection defaults. The TUI reports whether the provider confirmed revocation.

The protected TUI can review a single `mcp.mutate` request outside Python. Check the registration, endpoint, tool, and complete JSON arguments before selecting **Send this operation once**. If the review does not fit, enlarge the terminal or cancel. Cancelling sends nothing. Cupel does not replay a request if its outcome is uncertain. Plain mode and ACP cannot approve a mutation.

## Run the preview

Release archives include the version of Monty that Cupel expects. The installer places the worker beside `cupel` and `cupel-acp`. If your older `/update` replaced only `cupel`, rerun `install.sh` once to install the full bundle. See [release packaging](../packaging/README.md) for platform support.

For source builds, put the trusted Monty runtime beside the Cupel executable. Use the version in `Cargo.lock` and name the file `cupel-monty-<version>`. If the worker is missing or incompatible, `describe` remains available but `run` does not. Cupel never falls back to system Python or `bash`.

The `describe` operation returns Python names and a `revision` for eligible tools. Pass the server ID, that revision, and the script as `server`, `revision`, and `code` in a `run` request. If the catalog changes, describe again before running.

Each remote result has `blocks` and, when present on the wire, `data`. Each block has a `type` and a run-scoped `handle`. A text block also has `text` if it fits the 1 KiB per-block and 4 KiB per-run inline limits. Longer text remains accessible by handle for final selection, up to 16 KiB.

Return bounded JSON as the final expression, or return `{"$block": handle}` to select a block. Cupel returns selected text directly. A selected image with a supported MIME type and matching file signature reaches vision models as an image. Cupel discards stdout and unselected blocks. Cancelled or failed requests are not replayed.

## Activate an MCP skill

In the TUI, ask Cupel to use a skill by its displayed `mcp:` name. For an unlisted skill, provide the registered server ID and its `SKILL.md` URI. Cupel lists skills only for servers that declare the Skills extension and Resources capability. Listing fetches metadata, not files. Use `describe` to search beyond the initial catalog.

Check the origin in the approval pane before choosing **Activate verified skill**. Cupel checks the file size, SHA-256 digest, and all frontmatter before passing the instructions to the model. `read_skill` loads supporting files from the approved manifest on demand. A verification failure clears the affected approval. Loading a nested skill requires its own approval. Plain mode cannot approve a skill, and `read_skill` does not require Monty.

After activation, the session blocks agent-issued local commands and workspace edits. It also stops dispatching lifecycle hooks. Those restrictions remain after compaction. Start a new session to restore local execution or reload configuration. Cupel does not resume transcripts that contain an activated MCP skill.

## Export a selected artifact

Cupel returns an artifact ID for selected audio, embedded resources, resource links, and verified skill supporting files that exceed the 64 KiB text limit or are not UTF-8. In the TUI, run `/mcp-export <id> <path>` to save an artifact. Quote paths that contain spaces. Cupel writes audio and skill files as raw bytes. It writes other resources as MCP block JSON and never fetches resource links. Export refuses to overwrite an existing file.

Cupel keeps up to eight artifacts and 16 MiB in memory per session. A code-mode artifact is limited to 256 KiB. Exporting an artifact does not consume it. Artifacts do not survive session restart or resume.

## Test with the pinned worker

The Linux and macOS CI test jobs install the [hash-pinned Monty runtime](../.github/requirements/mcp-worker.txt), check its version against `Cargo.lock`, and run the MCP tests that require a worker. The jobs fail if the end-to-end test does not run and pass.

To run the loopback test with the pinned binary:

```sh
CUPEL_TEST_MONTY=/absolute/path/to/monty \
	cargo test --locked -p cupel-coding-agent --lib mcp::tests::code_mode_joins_dependent_reads_and_only_returns_the_selection -- --exact --ignored
```

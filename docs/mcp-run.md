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

Use only operations you have verified are read-only. Cupel also requires the server to declare `readOnlyHint: true`, but that claim is not proof. Omitting `allow_read` grants no calls. There is no write approval, authenticated MCP, or cross-server dispatch in this preview.

## Run the preview

Development builds look for the trusted Monty 1.7.0 runtime next to the Cupel executable, named `cupel-monty-1.7.0` with the platform's executable suffix. Without it, only discovery is advertised. A version mismatch stops execution. Release packaging does not install the worker yet. Cupel never falls back to system Python.

The `describe` operation returns Python names and a `revision` for eligible tools. Pass the server ID, that revision, and the script as `server`, `revision`, and `code` in a `run` request. If the catalog changes, describe again before running.

Each remote result has `blocks` and, when present on the wire, `data`. Each block has a `type` and a run-scoped `handle`. A text block also has `text` if it fits the 1 KiB per-block and 4 KiB per-run inline limits. Longer text remains accessible by handle for final selection, up to 16 KiB.

Return bounded JSON as the final expression, or return `{"$block": handle}` to select a block. Cupel returns selected text directly. A selected image with a supported MIME type and matching file signature reaches vision models as an image. Cupel discards stdout and unselected blocks. Cancelled or failed requests are not replayed.

## Export a selected artifact

Cupel returns an artifact ID for selected audio, embedded resources, and resource links. In the TUI, run `/mcp-export <id> <path>` to save it. Quote paths that contain spaces. Cupel writes audio as decoded bytes and resources as MCP block JSON. It never fetches resource links. Export refuses to overwrite an existing file.

Cupel keeps the latest eight artifacts in memory per live session, up to 256 KiB each. The oldest expires when a ninth is added. Exporting an artifact does not consume it. Artifacts survive hot reload but not session restart or resume.

## Test with the pinned worker

The Linux and macOS CI test jobs install the [hash-pinned Monty runtime](../.github/requirements/mcp-worker.txt), check its version against `Cargo.lock`, and run the MCP tests that require a worker. The jobs fail if the end-to-end test does not run and pass.

To run the loopback test with the pinned binary:

```sh
CUPEL_TEST_MONTY=/absolute/path/to/monty \
	cargo test --locked -p cupel-coding-agent --lib mcp::tests::code_mode_joins_dependent_reads_and_only_returns_the_selection -- --exact --ignored
```

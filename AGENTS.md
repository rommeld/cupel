# Cupel

## Boundaries

- Preserve provider-neutral behavior and existing safety boundaries.
- Keep user configuration and tool execution out of `cupel-core`.
- Use `mcp describe` to check tool availability and approval requirements. Do not
  infer upstream account permissions from the catalog. See the [MCP guide](docs/mcp-run.md).

## Where to work

- `crates/cupel-core`: inference types and provider adapters.
- `crates/cupel-agent`: agent loop, state, and compaction.
- `crates/cupel-coding-agent`: tools, MCP, settings, and sessions.
- `crates/cupel-tui`: terminal UI and plain CLI. `crates/cupel-acp`: ACP server.

## Checks

- Follow the [Rust coding guide](docs/coding-guidelines.md). CI rejects new blanket
  lint suppressions.
- For Rust changes, run `cargo fmt --all --check` and test the affected crate with
  `cargo test --locked -p <crate> <filter>`.

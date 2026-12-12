# MCP catalog revision extension

Cupel uses `com.cupel/catalog-revision` version `1` on modern hosted MCP connections.
Without this capability, Cupel downloads and compares the full catalog before each call.
The `listChanged` hint alone cannot confirm that a cached catalog is current.

## Server contract

Advertise `capabilities.extensions["com.cupel/catalog-revision"]` with `{"version": 1}`
in `server/discover`. The capability is independent of Cupel's local approval grants.

- On a full `tools/list` reply, set `result._meta["com.cupel/catalog-revision"]` to
  `{"revision": "<revision>"}` on every page. The revision is a string of 1 to 128
  printable, non-space ASCII bytes. It identifies the entire catalog visible to the
  current caller, not one page. Change it whenever a tool definition or its visibility
  changes. Do not reuse a revision for a different catalog. All pages of one listing
  must refer to the same revision.
- On the first page, Cupel can send `params._meta["com.cupel/catalog-revision"]` with
  `{"ifRevision": "<known revision>"}`. If it equals the current revision, reply with
  `result._meta["com.cupel/catalog-revision"]` set to
  `{"revision": "<known revision>", "unchanged": true}`. Omit `tools` and `nextCursor`.
  Otherwise, return the first page of a full listing for the current revision.
- On `tools/call`, when Cupel sends the same `ifRevision` metadata, enforce the
  precondition as part of choosing the tool definition to execute. If it no longer
  matches, return a JSON-RPC error without executing the tool. A separate check that
  can race with a catalog update is not sufficient. Calls without this metadata keep
  their normal behavior.

Cupel rejects mixed revisions and invalid confirmations before dispatch. When it
verifies a new catalog, Cupel replaces the snapshot and asks for a fresh `describe`.
A call rejected by the server is not replayed. Cupel still checks read grants before
admission and before returning results.

## Benchmark results

The offline ACP benchmark used 50 tools across three pages and selected the same
two-read join result in both configurations. Reply bytes are JSON bodies only.

| Cold code-mode join | Discovery requests | `tools/list` requests | Pages transferred | Catalog reply bytes | Tool calls |
| --- | ---: | ---: | ---: | ---: | ---: |
| Full verification | 1 | 9 | 9 | 68,810 | 2 |
| Conditional verification | 1 | 5 | 3 | 23,419 | 2 |

Run the [offline benchmark](../crates/cupel-acp/examples/mcp_benchmark.py) with an
installed ACP binary and its sibling Monty worker:

```sh
	python3 crates/cupel-acp/examples/mcp_benchmark.py --acp "$acp" --output full.json
	python3 crates/cupel-acp/examples/mcp_benchmark.py --acp "$acp" --output conditional.json --conditional-catalog
```

# MCP code mode for Cupel

**Proposed v1 for review, 2026-11-28.** Cupel connects directly to the provider's remote MCP server. The model writes Python to combine tool calls and returns the answer it needs. The user installs no MCP server, credential service, or Python distribution. Cupel ships the execution workers it needs and starts them as child processes, not listening services.

The user signs in once and keeps local coding tools. Protecting the saved login from the **whole agent** requires restricting those tools even in sessions with no active plugins. See [persistent logins and the `/plugin` popup](mcp-plugins.md) for the storage decision, project defaults, provider examples, and release tests.

**Implementation plan:** [Start with the registry and a two-call fixture](mcp-implementation-plan.md). The plan identifies which work can proceed with synthetic credentials and what must pass before Cupel can save a real login.

## What a session looks like

Cupel loads the endpoint registry from `~/.cupel/config.toml`. A new session selects its global and project defaults. The `/plugin` popup can change that selection or start a login. Cupel reuses a credential only for its bound endpoint and account. No default opens a browser unattended. A disabled server contributes no tools, skills, or network requests. If Cupel cannot enforce the credential boundary, it refuses authenticated MCP; disabling the last plugin is not permission to start an unrestricted shell.

For example, the model asks for the signatures related to issues and owners. It then submits one program:

```python
issues = tracker_list_issues({"state": "open"})["data"]["rows"]
ids = sorted({row["owner_id"] for row in issues})
owners = tracker_get_owners({"ids": ids})["data"]["rows"]
names = {row["id"]: row["name"] for row in owners}
{names[k]: sum(1 for row in issues if row["owner_id"] == k) for k in ids}
```

Cupel returns the final dictionary. The model does not receive the two row sets. Discovering a new function can still cost a model turn. Once its signature is known, later calls in the script can depend on earlier results without another model turn.

## Design diagram

```mermaid
flowchart LR
    User[User and browser]
    Model[Inference provider]
    subgraph Local[Local machine: one Cupel installation]
        Host[Trusted Cupel session host]
        Client[MCP client: grants, schemas, OAuth tokens]
        Registry[config.toml: endpoints and defaults]
        Vault[macOS Keychain or Linux auth.json]
        VM[Monty worker: one Python run]
        Files[Restricted coding worker: read, edit, shell, jobs]
        Workspace[Approved workspace]
        Host -->|describe, read skill, or dispatch| Client
        Registry -->|selected IDs only| Host
        Client <-->|bound credential| Vault
        Host -->|code and permitted functions| VM
        VM -->|named calls and final selection| Host
        Host -->|native coding calls| Files
        Files --> Workspace
    end
    User -->|select endpoint and approve operations| Host
    Model -->|native tool call or MCP request| Host
    Host -->|selected result or verified skill| Model
    User -->|browser login| Auth[Provider authorization server]
    Client -->|code exchange and refresh| Auth
    Client <-->|authenticated HTTPS| Remote[Provider MCP server]
```

`Client` is a module in the trusted Cupel process, **not another service**. Only this module sends the bearer token. Monty has no network, host filesystem, or credential API. The coding worker has the workspace, not access to Cupel's process, login callback, or grant state. A separate process alone does not enforce those rules.

## Decision record

### 1. Compare code mode with the right baseline

The smallest conventional client registers one `AgentTool` per remote function. It is a good control: one known lookup needs no Python, and Cupel already executes independent tool calls in parallel. Its disadvantages are catalog size and *dependent* calls. Replacing native `apply_patch` or `bash` with Python would also discard existing observation, undo, and job behavior without addressing either disadvantage.

Keep native coding tools. Add **one** model-facing tool named `mcp` when a connection is enabled. Give it three operations: `describe(query)` for a bounded set of declarations, `run(code)` for execution, and `read_skill(...)` for activation or a supporting-file read. These are operations of one fixed tool schema, not one schema per remote function. Unlike the earlier `mcp_exec` sketch, search and skill loading do not start a VM. Cupel can label a skill result with its origin without relying on Python to reproduce that label.

**Evidence:** A Monty 1.7.0 probe filtered 1,000 mock issues, used their owner IDs in a second call, and joined five owner records. Compact JSON for the row sets was 36,517 bytes; the script was 316 bytes and the answer was 66 bytes. This demonstrates result selection, not token savings or faster inference. Compare against both eager schemas and searchable direct tools before making either claim.

### 2. Generate types early, disclose them late, validate at the boundary

Putting all declarations in the system instruction would recreate the catalog cost. On connection, page through permitted tools and derive Python declarations from `inputSchema` and optional `outputSchema`. `describe` returns matching signatures **with the types they reference**. Keep the original wire names and schemas. Use stable, collision-safe Python identifiers, not executable text copied from server metadata. Put bounded descriptions in data fields. Pin a catalog revision per run. If a definition or grant changes, stop before dispatching the changed call and ask the model to describe it again.

Use one schema-driven Rust dispatcher, not one binding per tool. Validate arguments before sending them. Validate successful structured results against any declared output schema before resuming Python. Static hints do not replace either check. Bound schema complexity and resolve only supported local references. Widen an imprecise Python type to a JSON value; if the client cannot validate the wire schema, mark that tool unavailable rather than claiming it is typed.

**Counterexample checked:** With Monty's type checker on, indexing an `Issue` result at an undeclared key produced `MontyTypingError` before any host call. But a mock function declared to return a string field actually returned `17`. Monty passed the integer through. The first check helps the model write code; only a runtime validator catches the second problem. A short reproduction of the second result is below.

### 3. Preserve MCP results without sending them all to inference

Return a Python mapping with an optional `data` key and an ordered `blocks` list. `data` holds `structuredContent` directly. An absent key differs from JSON `null`. Without an output schema, a structured result is still usable as JSON, but its shape is unknown. Do not infer a schema by parsing a text block. A declared schema with a missing or invalid successful result is a contract error. Distinguish a server tool error (`isError`) from a protocol failure, denial, cancellation, or uncertain write outcome.

Keep images, audio, text, embedded resources, and resource links alongside the data. Large blocks stay behind per-run handles bound to the account, session, and origin. A resource link is data, not permission to fetch a URI. Let the final expression select bounded JSON or a block to present. Drop unselected handles and captured output when the run ends. Never put intermediate payloads in progress events, errors, `details`, or compaction input.

Cupel's `ToolResultContent` supports text and images today. Send a selected image only when the model supports it. For audio or an unsupported resource, present a labeled, session-local artifact to the user and a short descriptor to the model. This preserves the MCP block but **does not give the model audio input**. Native audio in inference would require a separate change to the core type, provider adapters, replay, and frontends.

### 4. Use Monty's Rust worker, not embedded CPython

PyO3 is a Rust binding to CPython, not a sandbox. It makes sense if the task requires CPython packages or native Python extensions. V1 requires calls, loops, dictionaries, and joins. Monty supports that work without a CPython ABI or a Python installation. **The generic dispatcher avoids rewriting bindings; the runtime choice does not.**

Use the version-matched `monty-pool` worker described in the [Monty Rust quickstart](https://github.com/pydantic/monty/blob/v1.7.0/docs/quickstart/rust.md). Check out a clean interpreter for each run. An external call suspends the script while Rust applies policy and awaits MCP. Start with sequential calls and no mounts, installation of packages, cross-turn Python state, or implicit stdout return. Limit worker time and memory, host response and decode bytes, final output, and call count. Cancel outstanding work and discard the worker after a limit or cancellation.

The worker costs startup time, memory, and a release artifact. The earlier probe used Monty's Python client to exercise the worker; it did not test the Rust integration or the release binaries. Test cold and warm execution on the macOS universal and Linux musl targets. If a worker is missing or incompatible, disable code execution. Never fall back to system Python or `bash`.

### 5. Keep OAuth inside Cupel; restrict everything the agent can run

The earlier design moved credentials into a separate broker because today's `read` and `bash` run with the user's authority. That solves the wrong deployment problem here. Keep Cupel as the client and move **agent-controlled operations** out of the trusted host instead. Merely changing `cwd`, clearing environment variables, using file mode `0600`, or wrapping OAuth in a Rust trait does not establish isolation.

| Owner | V1 contract |
| --- | --- |
| Trusted Cupel host | The user chooses an HTTPS endpoint and account outside the conversation. Repository files cannot supply endpoints, redirects, or grants. For OAuth use protected-resource and issuer discovery, authorization code with PKCE, checked state and redirect, resource-bound tokens, and least-privilege scopes. Use Streamable HTTP and never forward credentials across origins. Persist credentials through a shared storage interface, not through inference provider auth. Signing out invalidates local use across sessions. |
| Workspace worker | Run file reads, search, patch, shell commands, jobs, and their descendants inside an OS-enforced workspace. Provide read-only runtime dependencies and private temporary storage. Deny arbitrary home access, network, host-process inspection, inherited credential handles, and writes to Cupel binaries or policy. Keep journals and observations behind narrow host operations. Prevent workspace edits from becoming trusted configuration on reload. Disable hooks and other host-side command paths until they run under the same restrictions. |
| Session dispatcher | Resolve each nested call against the live account, endpoint, grants, schema revision, and budgets. Tool annotations are hints, not authorization. Default to deny. Approve mutations against the actual tool and arguments in a trusted UI. OAuth scopes do not replace that check. A script that can read from A and write to B can transfer data without seeing a token; require a separate grant for that transfer or refuse it. |

Do not upgrade an already unrestricted session in place. Persistent MCP requires an installation where every agent entry point starts protected, with no inherited unrestricted jobs. A sibling must not be able to read stored credentials, inspect the host, change its executable or policy, or impersonate its approval UI. A same-user lock file is not proof. The scope is agent-directed activity, not protection from a compromised OS, the user acting as administrator, or the approved provider itself.

Give bootstrap one decision: opening a workspace returns either a protected executor or `Unsupported(reason)`. Only the former can create an authenticated client. On Linux, prototype a child with private mount, process, and network namespaces and a restricted system-call set. A namespace alone does not protect the parent from other host processes. Verify the host's process and installation protections separately. On macOS, evaluate a signed sandboxed helper against the same contract rather than assuming Linux results transfer. The user-visible cost is real: repository builds can run, but a shell command that fetches missing dependencies cannot use the network in this mode.

**Release blocker:** No isolation backend is established by this design note. Prototype one platform first. Prove both that normal edit/test jobs work and that the entire agent-facing tool set lacks access to a synthetic login secret, including after reload and with sibling sessions. If this requires an install or service outside the agreed product contract, report the platform as unsupported. Do not silently ship weaker protection.

### 6. Load remote skills by identity, not by local path

Use the [pinned Skills extension specification](https://github.com/modelcontextprotocol/ext-skills/blob/ba23984ab9859c88663d1ce1d93fa81942cae5a2/specification/beta/skills.mdx) with base revision `2026-07-28`. Check the server's Resources capability and `io.modelcontextprotocol/skills` extension before issuing extension calls. A tools-only server remains useful. `skill://` is conventional; Cupel must not resolve its authority through DNS.

1. **Discover.** Call `skills/list` and follow pagination within a catalog budget. Keep each entry's full frontmatter and manifest in the host. Fetch no files. Show only a short name and description in a bounded, quoted catalog in the system instruction. Use a host-qualified display name for collisions, including duplicate names within one server. Make overflow searchable. Preserve local project-over-home precedence without letting a remote skill shadow either.
2. **Select.** Resolve a displayed name to `(server identity, SKILL.md URI)`, or accept that pair directly. If only a URI is known on that server, use `skills/get` to obtain its entry. An empty listing is not proof of absence. `skills/get` returns metadata, **not** the body. Show the user the origin before activation. Decline `resources: "dynamic"` in v1 because it has no stable manifest.
3. **Verify and activate.** Bind consent to the account, server, URI, and complete set of file URIs and digests. Use `resources/read` for `SKILL.md`. Check the raw byte length and SHA-256, then parse the YAML and compare **all** frontmatter fields to the entry. Only then put the origin-tagged instructions into context. On mismatch, discard the content and refresh the entry. A changed manifest revokes the old approval. A matching hash establishes consistency, not authorship.
4. **Read supporting files on demand.** Resolve references against the held skill root on the originating server and require manifest membership. Do not follow directory traversal, execute a bundled script, or treat a nested `SKILL.md` as a new activation. Nested activation requires fresh consent. Deny cross-origin resource reads in v1. Accept manifests up to the extension's 512-file and 16 MiB limits without putting the manifest itself in the prompt.

Start with a session-memory cache. Do not put remote files in `.cupel/skills` or pass a synthetic path to today's `InstructionCache`, which follows local Markdown guide links. If disk caching becomes necessary, separate the account-and-origin lookup from digest-keyed bytes. Store outside skill discovery roots, reverify bytes on access unless storage is immutable to the agent, and retain remote provenance after restart.

Treat skill activation as session policy, not a prompt reminder. While the skill can influence the model, deny host code execution unless the user explicitly approved it for that skill. Ignore `allowed-tools` requests for elevation. Keep the restriction for the rest of the session in v1, including after compaction. Make `mcp` sequential in Cupel's outer tool batch so activation cannot race a sibling coding call. Do not restore remote-skill history into an unrestricted agent on resume or hot reload. If the approved state cannot be re-established, require a fresh context.

## Changes to the current implementation

| Area at `develop@0f75ad4` | Proposed change |
| --- | --- |
| [`bootstrap.rs`](../crates/cupel-coding-agent/src/bootstrap.rs), [`modes.rs`](../crates/cupel-coding-agent/src/modes.rs) | Select the execution boundary before binding tools. Bind one session-owned MCP dispatcher and catalog. Keep startup and reload consistent. A slow or offline server gets a bounded warning, not an unusable editor. |
| [`tools/`](../crates/cupel-coding-agent/src/tools), [`jobs.rs`](../crates/cupel-coding-agent/src/jobs.rs), [`hooks.rs`](../crates/cupel-coding-agent/src/hooks.rs) | These are part of credential isolation, not just existing tools to leave untouched. Preserve native tool contracts; change where I/O and child processes run in authenticated workspaces. Keep the protected MCP client and the Monty adapter in separate coding-agent modules. |
| [`agent_loop.rs`](../crates/cupel-agent/src/agent_loop.rs), [`types.rs`](../crates/cupel-agent/src/types.rs) | Reuse `AgentTool`, cancellation, sequential mode, and redacted progress. The loop's `before_tool_call` sees the outer `mcp` call only; enforce nested grants in the dispatcher. Mark remote runs non-reproducible. Never replay a script after a timeout. |
| [`skills.rs`](../crates/cupel-coding-agent/src/skills.rs), [`instruction_cache.rs`](../crates/cupel-coding-agent/src/instruction_cache.rs), [`system_prompt.rs`](../crates/cupel-coding-agent/src/system_prompt.rs) | Distinguish local path from remote identity. Share the catalog renderer, not the file loader. Keep remote verification and activation policy host-owned. |
| [`cupel-core`](../crates/cupel-core/src/types.rs), [`auth.rs`](../crates/cupel-coding-agent/src/auth.rs) | Keep MCP schemas out of inference types. Separate provider and MCP credential namespaces over the same OS storage backend. Only selected supported text and image blocks use the existing tool-result path. |
| TUI, plain mode, [`cupel-acp`](../crates/cupel-acp/src/server.rs) | The TUI owns the `/plugin` popup; shared session code owns selection, status, and authorization. Plain mode must deny a call that needs an unavailable approval UI. ACP retains its rejection of injected `mcpServers` in v1. All frontends must enforce the same at-rest credential boundary. |
| [Packaging and updates](../packaging/README.md) | Bundle compatible workers, verify their origin, and test clean installs and upgrades as a unit. The current `/update` updates only `cupel`. A mismatched worker must not run. |

## Evaluation and stopping conditions

Each iteration tests one decision. The first slice is a baseline, not a release of authenticated MCP.

| Iteration | Check | Evidence required to proceed |
| --- | --- | --- |
| 1. Token economy | Use the same model and fixtures for eager direct tools, searchable direct tools, and code mode. Compare one lookup and a dependent join across a 50-tool catalog, cold and warm. Record task success, model turns, provider-reported tokens, tool calls, and wall time. | Same correct join result, fewer model turns and fewer billed input tokens for the known dependent workflow than direct calls. Report cold lookup regressions rather than averaging them away. |
| 2. Execution contract | Test an invalid field, a malformed server response, a text-only result, JSON `null`, and structured data paired with media. Interrupt a script after one confirmed write and during a second write. | Invalid inputs make zero remote calls. Invalid outputs do not reach Python. Only selected output enters model history. Report the first write as completed and the second as unknown when appropriate. No automatic replay. |
| 3. Login and isolation | Restart with a saved credential. Exercise expiry, revocation, concurrent refresh, cross-account calls, jobs, hooks, and sibling sessions with zero plugins. Inspect model requests, logs, and transcripts. | No repeat login while the grant is valid. No agent-directed path can obtain the secret or widen a grant. Workspace edit/test jobs still work. Pass the [platform and scope tests](mcp-plugins.md#what-would-disprove-this-design) or disable authenticated MCP on that platform. |
| 4. Embedded skills | Use two servers with colliding names, an unlisted URI, a changed supporting file, a nested skill, and a lying frontmatter field. Count protocol calls. Test activation next to a batched shell call and after resume. | Zero resource reads on connect. A listed activation reads only `SKILL.md`; unlisted activation gets the entry first. Wrong-origin, changed, and unapproved content never activates. No stale execution permission survives. |

The current local-skill baseline is `cargo test -p cupel-coding-agent --lib bootstrap::tests::skills_are_discovered_as_metadata_and_read_on_demand -- --exact`. It passed in the initial review. It exercises local skills, not the proposed MCP extension. The following independent probe reproduces the type-checking counterexample; it uses Python as a test client, not a Cupel dependency:

```sh
uv run --no-project --isolated --with pydantic-monty==1.7.0 python - <<'PY'
from pydantic_monty import Monty
stubs = 'from typing import TypedDict\nclass Issue(TypedDict):\n    owner: str\ndef issue() -> Issue: ...'
with Monty(request_timeout=5) as pool:
	with pool.checkout(type_check=True, type_check_stubs=stubs) as session:
		value = session.feed_run('issue()["owner"]', external_lookup={'issue': lambda: {'owner': 17}})
		print(type(value).__name__, value)  # int 17
PY
```

No production OAuth flow, whole-agent isolation backend, or end-to-end performance result was verified. Keep those as release gates. Local stdio servers, reusable Python state, durable remote-skill caches, and native audio inference are outside v1.

Further reading: [code-mode article and examples](https://www.philschmid.de/code-mode), [MCP tool results](https://modelcontextprotocol.io/specification/2026-07-28/server/tools), [MCP authorization](https://modelcontextprotocol.io/specification/2026-07-28/basic/authorization), and [SEP-2640 design history](https://modelcontextprotocol.io/seps/2640-skills-extension).

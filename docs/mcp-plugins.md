# Persistent MCP logins and the `/plugin` popup

Proposed v1, part of the [MCP code-mode design](mcp-code-mode.md). **Register once, sign in once, enable where needed.** Registration tells Cupel where a server is. A saved credential identifies an account at that server. Selection tells one session which servers to connect. None of the three grants permission to run a particular tool.

**Implementation plan:** [Follow the shared milestones](mcp-implementation-plan.md) for config, credential migration, the `/plugin` popup, and the startup display. Keep migration and platform isolation independently testable.

## Challenge the two earlier designs

| Approach | What it gets right | What breaks | Decision |
| --- | --- | --- | --- |
| Separate credential broker | An unrestricted coding shell need not share the principal that owns the login. | A second service has to be installed or hosted. It is not the provider's MCP server. | Keep the separation between credential use and agent code, not the broker deployment. |
| Direct HTTPS from Cupel, credentials only in memory | One installation, and the credential dies with the process. | Restarting requires signing in again. Moving the same design unchanged to disk leaves a reusable login accessible long after the authenticated session closes. | Keep the direct client. Persist the login in an OS-specific store and protect **every Cupel session**, including sessions with no plugins. |

A single `enabled` flag on a server definition also fails: turning off a global default for five minutes would change tomorrow's session. Copying the whole catalog into each project has the opposite problem: endpoint changes and credentials can drift. Use one registry and two small sets of overrides instead.

## Configuration and selection

`~/.cupel/config.toml` is new, home-only, and contains **no secrets**. It follows Cupel's existing `CUPEL_HOME` resolution. It does not replace `settings.json`. On first use there are no servers or defaults. This example starts GitHub for the payments project but leaves Notion off there:

```toml
[mcp]
default = ["notion", "cf-docs"]

[mcp.servers.notion]
url = "https://mcp.notion.com/mcp"
auth = "oauth"

[mcp.servers.cf-docs]
url = "https://docs.mcp.cloudflare.com/mcp"
auth = "none"

[mcp.servers.github]
url = "https://api.githubcopilot.com/mcp/"
auth = "bearer"

[mcp.projects."/work/payments"]
enable = ["github"]
disable = ["notion"]
```

Use the **exact canonical session directory** as the project key, like Cupel's existing [project trust decision](../crates/cupel-coding-agent/src/project_trust.rs). Show that path in the popup. Reopening it restores the project choices. A subdirectory, moved checkout, or spinoff worktree does not silently inherit a database connection. Project selection is not a trust grant. A cloned `.cupel/config.toml` cannot add an endpoint, change a default, or redirect a login.

Resolve each registered ID in this order: **session override → project override → membership in global defaults → off**. At the two override levels, *Inherit* means there is no entry. For `/work/payments`, the example resolves to `cf-docs` and `github`. Turning GitHub off under *Session* leaves only `cf-docs` until that session ends. Tomorrow the project again starts both. Another project starts `cf-docs` and `notion`.

With 100 definitions, reading 100 TOML entries is fine. Contact **only selected** endpoints. Inactive entries trigger no discovery, token refresh, Keychain prompt, or model-visible tool or skill. Bound parallel connection attempts. A selected server that needs login stays selected but unavailable. Never start browser logins in a loop at startup. A failed connection does not block the rest of Cupel.

Reject conflicting `enable`/`disable` entries and unknown IDs with a diagnostic, not a broader inherited selection for the affected ID. On invalid TOML, do not connect on startup or overwrite the file. Refuse new dispatch on an invalid reload until the user restores a valid snapshot. Edit config under a cross-process lock: reread, patch only the requested key, preserve comments and unrelated tables, and atomically replace. Refuse stale conflicting edits. A popup displaying an old snapshot must not erase another session's change.

## Startup display

At TUI startup, show `Loaded MCPs` immediately above the existing `Loaded skills` list. Use the same bold heading, `* name [description]` rows, and hanging indent for wrapped text. Draw one horizontal line across the transcript width between the two lists:

```text
Loaded MCPs
* cf-docs [Cloudflare documentation]
* github [GitHub]
─────────────────────────────────────
Loaded skills
* review [Review a pull request]
```

List only servers connected and ready for this session, ordered by registered ID. Use that ID as the name and the sanitized server title in brackets, or the hostname if no title is available. Disabled, failed, and sign-in-required servers belong in `/plugin`, not under `Loaded MCPs`. Omit empty sections and draw the line only when both lists have entries. With no loaded MCPs, the skills display stays unchanged.

## One command, scope inside the popup

`/plugin` opens a searchable TUI list. No subcommand or flag. Each row shows the server ID, endpoint, effective selection and its source, and **separate** connection and account status. For example: `github · On (Project default) · Sign-in required`. A stored credential alone is not proof that a server is connected.

| Popup control | Effect |
| --- | --- |
| **Session**: Inherit / On / Off | Changes only the live session. Same-session hot reload keeps the override. `/new`, a spinoff, and resume after process exit recompute from persisted defaults. Never serialize this override into the transcript. |
| **Default → This project**: Inherit / On / Off | Writes one delta under the displayed canonical path in home `config.toml`. **Inherit** removes it. |
| **Default → All projects**: On / Off | Edits `mcp.default`. More specific overrides still win. Show the effective result before applying. |
| **Register / Edit / Remove** | Manages the home registry. Registration starts off. Show changes of destination, auth method, or account before reconnecting. Removal disables use in every session and clears references and local credentials for that registration only. |
| **Sign in / Set token / Sign out** | Runs the provider's browser flow or opens a masked secret field outside chat and command history. Signing out forgets that credential across sessions; it does not edit defaults. Attempt provider revocation if supported, and distinguish local deletion from confirmed provider revocation. |

A saved default applies to the editing session unless overridden, and to new sessions. Other live sessions keep their selection until reload. Deleting a registration, rebinding it, or signing out invalidates use across live sessions without waiting for reload. When a session's effective selection turns off, cancel pending work, deny new calls, and stop advertising that server's tools and skills. This cannot undo a write already sent or erase instructions already in context; keep active-skill restrictions until a clean context. Apply enables at a safe turn boundary. A disable is neither logout nor deletion.

## Remember an account, not a URL-shaped password

The coding-agent owns a `CredentialStore` with distinct `Provider` and `Mcp` keys. Persist OAuth access and refresh tokens if issued, expiry, granted scopes, and the client registration needed for refresh. Also support an explicitly supplied static bearer token or API key. Private client registration material goes in the store too. OAuth state, PKCE verifier, and live MCP transport/session IDs are short-lived and never restored. If a provider will not issue a reusable grant, say when a new login is required.

Bind each record to the OS user and Cupel home, registration ID, approved HTTPS resource endpoint **including path and nonsecret selectors**, auth method, and account/profile. Bind OAuth records to the verified issuer and client ID as well. A friendly name or hostname alone is insufficient: two Supabase projects can share a host. A changed binding requires fresh approval and credentials; never move a bearer token along with a renamed or repointed alias. Don't silently substitute another account. Support two accounts at one endpoint through two registrations in v1.

- **macOS:** Use a non-synchronizing Keychain item per binding, with access restricted to the trusted Cupel client identity. Test signatures and access control across updates. A locked Keychain, denied access, or an unsupported build is a visible state, not a reason to write plaintext. For Codex, migrate its existing OAuth record on explicit user confirmation: lock the legacy record, copy to a separate provider item, read it back and verify it, then remove **only the matching** legacy record. An interruption must be recoverable and must not delete the only copy or resurrect a logged-out one. Don't move unrelated inference API keys from `settings.json`.
- **Linux:** Use the **same** `~/.cupel/auth.json` that holds Codex today. Preserve the existing Codex data while upgrading the legacy provider map to a versioned document with separate `providers` and `mcp` sections. Refuse malformed or unknown formats without overwriting them. Use an owner-only directory and file (`0700` and `0600`), verified ownership, no symlink following, an interprocess lock on a stable lock file, and a unique private temporary file followed by sync and atomic rename. No backup copies in the workspace. Older Cupel builds expect a different schema and lack confinement: mixed-version use is not supported. Check this before conversion. Do not imply that `0600` encrypts the file or protects it from a process running as its owner.

Serialize refresh **per credential across processes**, including the provider exchange, to avoid rotating the same grant twice. Use a separate short transaction for file writes so a slow provider does not block unrelated logins. Check the stored generation after refresh and before new dispatch. Logout or endpoint change invalidates the generation; a late refresh must neither save nor use the old result. Transient network failure is not revocation. On `invalid_grant`, confirm the generation, mark the binding as needing login, and offer one explicit reauthentication. Do not replay an uncertain remote mutation as part of refresh.

**Protection lasts while Cupel is closed.** On Linux the file remains readable to a normal process running as its owner. On macOS an overly broad Keychain access rule would have a similar consequence. Require protected native tools in **all** Cupel entry points, including plain mode, ACP, jobs, hooks, and sibling sessions, before saving the first MCP secret. This cannot depend on the active set or on a flag in agent-writable TOML. A writable alternate `CUPEL_HOME`, an old unrestricted agent, or an unprotected installed executable invalidates the guarantee. Where installations cannot enforce this boundary, refuse persistent authenticated MCP there. Do not offer an unrestricted coding fallback while the saved credentials remain accessible. No platform is certified by this note.

## What the provider examples change

The nine linked `mcpservers.org` pages returned HTTP 403 during review. The following are **first-party setup examples**, not nine tested integrations. Other clients' install snippets are documentation, not instructions Cupel executes.

| Provider | Documented configuration and design consequence |
| --- | --- |
| [Notion](https://developers.notion.com/guides/mcp/get-started-with-mcp) | Hosted HTTPS with browser OAuth or an MCP bearer token. Select the method at registration, not from the vendor name. |
| [Cloudflare API](https://github.com/cloudflare/mcp) and [Cloudflare docs](https://github.com/cloudflare/mcp-server-cloudflare/tree/main/apps/docs-ai-search) | The API endpoint accepts OAuth or an API token; public docs need no authentication. A public endpoint must not receive an account token merely because it shares a vendor. |
| [Exa](https://github.com/exa-labs/exa-mcp-server) | Supports an API key in a query parameter, bearer header, or `x-api-key` header. Use a secret header binding; do **not** persist the query-secret example in TOML. |
| [GitHub](https://github.com/github/github-mcp-server) | The remote endpoint has OAuth and bearer PAT examples. Local Docker examples do not authorize Cupel to start a container. |
| [Playwright](https://github.com/microsoft/playwright-mcp) | The common `npx` setup starts a local process. It is outside remote-only v1; don't reinterpret a launch command as a URL. |
| [Elastic](https://github.com/elastic/mcp-server-elasticsearch) | The linked server documents stdio and deployed HTTP, including `Authorization: ApiKey`, and points to the newer Agent Builder endpoint. `ApiKey` is not `Bearer`; do not copy container environment secrets into the client config. |
| [Supabase](https://supabase.com/docs/guides/ai-tools/mcp) | Hosted interactive login and a CI bearer-token example. `project_ref` and `read_only` are meaningful, nonsecret endpoint settings. Don't strip them when binding a credential. |
| [PlanetScale](https://planetscale.com/docs/mcp-server) | Hosted OAuth and service tokens; the insights-only endpoint differs from the general endpoint. Do not share credentials based on hostname alone. |
| [MotherDuck](https://motherduck.com/docs/sql-reference/mcp/) | Hosted HTTPS accepts OAuth or a bearer token. This is distinct from the [local `uvx` server](https://github.com/motherduckdb/mcp-server-motherduck). |

Keep the config provider-neutral: `auth = "none"`, `"oauth"`, `"bearer"`, `"x-api-key"`, or `"authorization-apikey"`. The last two select fixed header formats; **values never enter TOML**. Reject URL userinfo, fragments, and secret-bearing query strings. Default to no query parameters; admit reviewed nonsecret selector keys such as `project_ref` and `read_only`. Do not accept arbitrary header templates, environment interpolation, or `command`/`args`/`env` definitions. Explain unsupported configurations rather than silently stripping credentials or executing helpers.

## Implementation boundaries

- In `cupel-coding-agent`, give the home registry one TOML reader/writer and make selection a pure function of registry, defaults, project, and session. Bootstrap connects the selected IDs. Keep account secrets out of settings, skill catalogs, session metadata, and inference. In `cupel-tui`, add one entry to [`BUILTIN_COMMANDS`](../crates/cupel-coding-agent/src/commands.rs) and one popup. Plain/ACP use configured defaults but cannot invent a human approval.
- Refactor [`auth.rs`](../crates/cupel-coding-agent/src/auth.rs) rather than adding a second unsynchronized writer for `auth.json`. Today's loader expects `BTreeMap<String, StoredCredential>` with only the Codex OAuth variant. Model filtering and `/logout` currently enumerate that map. Replace enumeration with namespace-specific, **nonsecret** status queries. Existing Codex login, startup model selection, refresh, and logout must keep working. Document the changed storage result in the TUI instead of promising a file path on macOS.
- The existing Codex fixes [for overlapping refreshes](https://github.com/rommeld/cupel/commit/629fcd0) and [logout during refresh](https://github.com/rommeld/cupel/commit/a58c0d8) explain why atomic replacement alone is insufficient. Today's regression test explicitly permits the already-refreshing Codex request to use the fresh access token after logout. Do not copy that behavior when deciding whether to dispatch a **new** MCP call.

## What would disprove this design

| Check | Pass condition |
| --- | --- |
| 100 registered, two effective, one missing login | Only the selected endpoints are eligible for discovery. No requests, skill descriptions, or token refreshes for the other 98. No unsolicited browser or Keychain prompt. |
| Two projects and two simultaneous sessions | Session off beats project on. Inherit restores the lower layer. Project defaults return on reopening that directory. A popup edit cannot overwrite another project's change or silently enable a sibling session. |
| Restart, account switch, URL edit, or logout during token rotation | Reopen with no browser while the grant is valid. Never send the previous credential to a changed binding. A signed-out generation cannot dispatch another call. Outages don't erase a recoverable login. |
| Existing Codex account and concurrent writes | Crash partway through migration, deny Keychain access, rotate one account, and edit another. Preserve the valid login, unrelated data, and logout intent. Neither the config nor diagnostics contain secrets. |
| All plugins off, other frontends running | A synthetic saved credential remains inaccessible to agent-directed code, including an unrestricted sibling from an older install. If mixed execution cannot be excluded, fail the platform gate before persisting. |

These are release tests, not evidence that the feature exists. In review, a small resolver probe parsed the TOML example, checked session off, reopen, and another project, then selected two of 100 registrations. That probe did not make 100 network connections or measure startup time. The current Codex baseline, `cargo test --locked --offline -p cupel-coding-agent --lib auth::tests::`, passed all 11 tests. It does not exercise Keychain or the proposed MCP store.

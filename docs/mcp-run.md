# MCP tools in Cupel

## Use a local MCP program

Install the MCP program and give Cupel its executable and any arguments. This example uses the
[filesystem MCP server](https://github.com/modelcontextprotocol/servers/tree/main/src/filesystem).
With `mcp-server-filesystem` on your `PATH`, run this in the directory you want to share.

```sh
cupel mcp add files -- mcp-server-filesystem "$PWD"
```

Start Cupel in a trusted project. Open `/plugin`, select `files`, and enable it for the
session or save a project default. Ask the agent to list the directory. Cupel launches the
program in the project directory and communicates over standard input and output. Each
argument after the executable is passed literally. The program inherits Cupel's launch
environment. Enabling the program grants the agent
all the tools it advertises, including writes, under your local account.

For plain mode and ACP, save a project or global default. You can also configure an installed
program in the Cupel home `config.toml` directly. This example enables it by default:

```toml
[mcp]
default = ["files"]

[mcp.servers.files]
command = "mcp-server-filesystem"
args = ["/absolute/path/to/shared-directory"]
```

## Use all tools from a hosted MCP

```sh
cupel mcp add linear --url https://mcp.linear.app/mcp --all-tools
```

In the ordinary macOS or Linux TUI, open `/plugin`, select `linear`, choose **Sign in**, and
enable it. Ask the agent to create an issue. Cupel connects directly to Linear and shows you
the endpoint, tool, and exact arguments. Use **Page Up** and **Page Down** to inspect details
that don't fit on one page. From any page, select **Send this operation once** and press
**Enter** to proceed, or press **Esc** to cancel. Cupel handles the call on your machine,
so you only need the provider's endpoint and your account.

For an existing registration, set `all_tools = true` in its `[mcp.servers.<id>]` table in
the home `config.toml` and run `/hot-reload`. By default the TUI asks before every hosted
call in this mode. **Cancel** is the default choice.

### Approve repeated reads in the TUI

If the server marks a tool as read-only and Cupel can validate its schemas, the final
review page offers reusable approvals. Verify that the tool only reads data before you
approve it. The server's hint is not proof.

- **Send this operation once** approves only the arguments shown. It does not enable Python access.
- **Allow for this session** permits direct and Python calls with different arguments.
  Cupel forgets this approval on reconnect, a catalog change, or a new or resumed session.
- **Always allow this read tool in this project** permits direct and Python calls across
  sessions. This requires a private Cupel home outside the project. Cupel cannot save
  approvals for tokens from the environment.

Both reusable choices apply only in the TUI, to the same project, registration, endpoint,
account, and tool definition. Neither changes `allow_read` or grants write access.

To inspect project approvals, open `/plugin` and press **Ctrl+G**. Select a read and
press **Delete** to revoke all saved versions for that target. **Read + allow_read** means
the home configuration also lists the tool. Remove its name from `allow_read` to remove
that independent permission.

The agent discovers tools by name and input schema with `mcp`'s `describe` operation and
calls them with `call`. This works without installing the Python code-mode worker.
Direct calls return the MCP content and structured data, and supported images reach vision models
as images.

To audit a hosted MCP route, [check the negotiated TLS group on each hop](check-tls-negotiation.md).

## Python code mode for reads

`mcp.run` executes a short Python script in a fresh Monty subprocess. Each run can call
approved read tools on one selected MCP server. Cupel validates arguments and structured
results against the server's schemas. Cupel checks the tool definition before each call.
It checks read permissions before sending a request and before returning results. If a
previous read loses permission, Cupel stops the run before sending another request.

### Authorize read tools

Use a [reusable TUI approval](#approve-repeated-reads-in-the-tui) or list exact MCP wire
tool names in `allow_read` in the Cupel home `config.toml`. Configured reads also work in
plain mode and ACP. This example enables direct calls and permits two reads from Python:

```toml
[mcp]
default = ["tracker"]

[mcp.servers.tracker]
url = "https://tracker.example/mcp"
auth = "none"
all_tools = true
allow_read = ["list_issues", "get_owners"]
```

Omit `all_tools` if you do not need direct calls. Cupel requires `readOnlyHint: true` and
supported schemas for all Python calls. Python cannot call writes, local programs, or tools
on another server.

For an anonymous server or a broker with a private certificate authority, set `tls_ca_pem` in its registration to the trusted CA certificate in PEM format. Use a TOML multiline string. Cupel uses only that CA for this registration and still checks the HTTPS hostname. The setting does not affect other registrations or system trust. Editing the endpoint or authentication method in `/plugin` clears the CA.

## Register a server from the command line

For a server like Linear that supports dynamic OAuth client registration, omit authentication flags:

```sh
cupel mcp add linear --url https://mcp.linear.app/mcp
```

Open `/plugin`, select `linear`, and choose **Sign in**. Cupel registers an OAuth client at sign-in, so you don't need a client ID. Enable the server after signing in.

`add` writes the registration to `~/.cupel/config.toml` or `$CUPEL_HOME/config.toml`. It doesn't connect to the server, open a browser, or enable the server. It refuses to overwrite an existing registration.

For a preregistered public OAuth client, run:

```sh
cupel mcp add example --url https://mcp.example.com --oauth-client-id my-client
```

For a confidential client that accepts `client_secret_post`, pass the secret too:

```sh
cupel mcp add example --url https://mcp.example.com \
  --oauth-client-id my-client --oauth-client-secret "$MCP_CLIENT_SECRET"
```

The confidential-client command writes the literal `client_secret` under `[mcp.servers.example.oauth]` in the owner-only config file. The expanded argument may be visible to local processes. To avoid passing the secret on the command line, register with only `--oauth-client-id`, then edit the `client_secret` field in the file. Signing out removes the saved user grant, not the configured client secret.

For an anonymous server, pass `--anonymous`. To read a bearer token from the environment, pass `--bearer-token-env-var NAME`. The `--oauth` flag still works and selects the default OAuth behavior.

## Manage plugins in the TUI

Open `/plugin` and press **Ctrl+R** to register an endpoint. Enter an ID and an HTTPS URL. Use **Tab** to move between fields and the arrow keys to choose an authentication method. Press **Enter** to review the registration, then **Enter** to save it. A new registration starts off unless the project settings select its ID.

Search by ID or endpoint, select a row, and press **Enter** to open its actions. Choose **Edit registration** to review the current and proposed endpoint and authentication method. A binding change clears read grants and the session override for that ID. Choose **Remove registration** to delete the registration and its defaults after confirmation. Removal stops use in other live sessions without affecting other IDs at the same endpoint.

Choose a scope to change selection without editing the registration. Check the effective selection before applying the change.

- **Session** changes the open session. In-place hot reload keeps the override. A new or resumed session uses saved defaults.
- **Default → This project** saves a choice in your home `config.toml` for the exact directory shown in the popup. **Inherit** removes that choice.
- **Default → All projects** changes the global default. Project defaults and session overrides still take precedence.

If a default edit conflicts with a change from another session, reload and review it again. Plain mode and ACP use saved defaults without opening the popup.

### Set shared project defaults

If your home `config.toml` lists `default = ["mcp1", "mcp2", "mcp3"]` under `[mcp]`, add this to the project's `.cupel/settings.json` to select only `mcp1` and `mcp2`:

```json
{
	"mcp": ["mcp1", "mcp2"]
}
```

The list replaces the global list for this project in the TUI, plain mode, and ACP. Omit `mcp` to inherit the global defaults, or use `"mcp": []` to select no servers by default. Session overrides and choices saved with **Default → This project** take precedence over the shared list.

Use IDs already registered under `[mcp.servers]` in the home `config.toml`. Cupel warns about unknown IDs and ignores them without falling back to the global list. The project file cannot register servers or grant permissions. Existing trust and approval checks still apply.

## Authenticate to a server

Use authenticated MCP only in workspaces you trust. On ordinary installations, native tools, hooks, and other processes running as your user can access credentials. Monty does not receive tokens. Authentication does not grant permission to run a tool.

For a bearer token, set the token in Cupel's launch environment. Put only the variable name in `config.toml`:

```toml
[mcp.servers.tracker]
url = "https://tracker.example/mcp"
auth = "bearer"
bearer_token_env_var = "TRACKER_MCP_TOKEN"
allow_read = ["list_issues"]
```

Cupel reads the variable when it connects. It does not save the token or fall back to a stored credential if the variable is missing. To change the token, restart Cupel with the new environment.

For OAuth, use `auth = "oauth"` without `bearer_token_env_var`. Open `/plugin`, select the registration, and choose **Sign in**. Cupel discovers the issuer and registers a public client if the issuer supports dynamic registration. For a preregistered client, set `client_id` under `[mcp.servers.<id>.oauth]`. You can also pin `issuer` and request specific `scopes` in that table. The client must accept a loopback `/oauth/callback` redirect with a dynamic port. Startup never opens the browser.

On ordinary macOS and Linux installations, Cupel saves OAuth credentials and tokens entered through **Set token** in `~/.cupel/auth.json`. Cupel requires mode `0700` on its home directory and `0600` on the credential file. Plain mode and ACP can reuse a saved credential. **Sign out** removes it across sessions without changing the selected servers. Environment tokens have no local sign-out action.

## Subscribe to MCP events

Cupel supports the [Events beta at revision 537c03d](https://github.com/modelcontextprotocol/ext-events/blob/537c03d0815f422ce2b347651185164d53abbd32/specification/beta/events/events.mdx)
on servers that negotiate MCP `2026-07-28`. Events are off by default. Legacy servers
and the tools broker do not receive event subscriptions.

Use a trusted project in the ordinary TUI. Keep your private Cupel home outside the
project with mode `0700`. Cupel stores filters, instructions, recent events, and replay
cursors there. Anyone running as your user can read that data.

1. Add `events = true` to the server's `[mcp.servers.<id>]` table in the home
   `config.toml`. Run `/hot-reload` and enable the server in `/plugin`.
2. Select the server and choose **Browse event types**. Select an event and press
   **Enter** to inspect its filter schema and delivery modes.
3. Press **N** to poll or **P** to open a push stream. Enter a JSON filter. For
   example, use `{"env":"production"}` for a deployment event that accepts `env`.
4. For a notification only, press **Enter**. To start automatic turns, press **Tab**
   first. Enter standing instructions such as `Summarize the deployment status in one
   sentence. Do not make changes.` Then press **Enter**.
5. Check the server, project, event, action, and filter. Scroll to the end and press
   **Y** to save. Press **Esc** to cancel. A notification shows the event name and count.
6. To stop future turns, open `/plugin`, press **Ctrl+E**, select the subscription,
   and press **Enter**. Check the filter. Press **Space** to pause or resume, or
   **Delete** and **Y** to remove it. You can do this while the server is offline.

Poll and push require a running TUI. Push uses HTTP or stdio. On restart Cupel
requests replay from its saved cursor, with a five-minute age limit. Without replay,
events during downtime are lost. If Cupel reports a gap, check the source directly.
Cupel retains the latest 16 events per subscription and checks the last 256 event IDs
for duplicates. The project limit is 16 subscriptions. Check **Ctrl+E** for gaps,
dropped history, and errors.

Local automatic turns wait for an idle session. Cupel starts at most one event turn
per project every 30 seconds. The model reads the occurrence as untrusted data through
`mcp_event_data`. Normal session tools, permissions, and confirmations still apply.
An event cannot approve a tool call. Use notification only if you do not want the
model to use existing permissions. Events do not signal MCP Tasks completion.

## Run a webhook worker with the TUI closed

Deploy one service per trusted project under a dedicated OS account. The operator owns
the public HTTPS origin, reverse proxy, service credentials, private Cupel home, and
workspace access. Run the setup TUI under that account on the same host. Do not share
the home with another tenant. The worker needs access to the project directory and
write access to its Cupel home. It does not need workspace write access.

1. Install Cupel on the host. Trust the project in the TUI. Configure an HTTPS server
   with `events = true`. Sign in or use **Set token**. Save a project or global default
   in `/plugin`. A session override, project settings file, or environment bearer token
   cannot authorize the worker.
2. Add this table to the home `config.toml`. Replace the project with its canonical
   path, the origin with your HTTPS origin without a trailing slash, and the model
   with a built-in `provider/model-id`. Supply the model provider's credentials in
   the service environment.

   ```toml
   [mcp.event_worker]
   project = "/srv/deployments"
   origin = "https://events.example.org"
   model = "provider/model-id"
   ```

3. Configure the proxy to forward only JSON `POST /events/<id>` requests to
   `127.0.0.1:9785`. Preserve the exact body, `webhook-id`, `webhook-timestamp`,
   `webhook-signature`, and `X-MCP-Subscription-Id`. Keep the host clock synchronized.
   Disable request logging for callbacks. Do not expose the OAuth listener or broker.
4. Run this command under your service manager with the project as its working
   directory. Use the same `CUPEL_HOME` as the setup TUI. No listener starts by default.

   ```sh
   cupel mcp event-worker 9785
   ```

5. Reload the TUI. Follow the subscription steps above, but press **W** for webhook.
   Review the origin and model before saving. Close the TUI. The service receives
   callbacks and runs only approved webhook turns. Reopen **Ctrl+E**, press **R**,
   and open the subscription to check its lease and latest summary.

The worker runs one model request at a time without tools, workspace hooks, or
interactive approvals. It cannot perform writes. Keep any unattended writes in a
separate [policy broker](#limit-unattended-writes). The service logs execution IDs and
status, not event bodies. Treat summaries as untrusted output.

Stop the service to halt intake and execution. Remove `[mcp.event_worker]` to prevent
restart. To recover, restore the same account, configuration, and private state, then
restart the service. It resumes queued work and can retry an interrupted summary.
After changing credentials or bindings, review and recreate affected subscriptions.
Delete subscriptions while the service is running for immediate remote cleanup.
Local deletion blocks delivery even if remote cleanup fails.

Cupel requests a one-hour lease and refreshes it before the server's expiry. Signed
callbacks can arrive out of order. The cursor is a replay watermark, not a sequence
number. The receiver checks the last 256 delivery IDs per subscription and rejects
signatures more than five minutes off the host clock. It limits requests to 32 KiB
and event data to 8 KiB. If the automatic queue is full or storage fails, the server
must retry. Retries and replay are finite. Neither guarantees exactly-once execution.

## Mutation approval

For interactive hosted writes, use the [hosted MCP setup](#use-all-tools-from-a-hosted-mcp).
For unattended hosted writes, Cupel also supports a separately managed broker that enforces a write policy.
The protected Linux TUI provides a separate workspace identity for interactive approvals.

### Run a separate broker

Run the broker under a dedicated account on a trusted host. The agent must not be able to read the credential store or change the broker or its policy. A separate `CUPEL_HOME` under the agent's own account is not an isolation boundary. Do not copy upstream credentials to the agent host.
If you already signed in on the agent host, sign out there before switching. Revoke any upstream tokens that the agent host previously held.

1. As the broker account, register the upstream server and sign in. For Linear, run `cupel mcp add linear --url https://mcp.linear.app/mcp`, then choose **Sign in** for `linear` in `/plugin`. To expose verified reads, set `allow_read` on the upstream registration. Leave that list empty to expose no reads.
2. Set the [write policy](#limit-unattended-writes) and start the [systemd service](../packaging/broker/README.md). With another service manager, start `cupel mcp broker linear 9784 --policy /etc/cupel/mcp-broker.json` at boot under the broker account. The broker listens on `127.0.0.1:9784/mcp` without a terminal.
3. Use an HTTPS reverse proxy to forward `/mcp` to the loopback listener. Restrict access to authorized clients, including access to the listener on the broker host. Anyone who can reach the broker can execute policy-authorized operations without confirmation. Do not expose it to the public internet. Configure the proxy to wait at least 40 seconds for a response and never retry POST requests.
4. On the agent host, run `cupel mcp add linear --broker --url https://broker.example.net/mcp` with your proxy's HTTPS URL. Enable the registration in `/plugin`. For plain mode or ACP, save it as a project or global default. Do not sign in on the agent host. If you want code mode to call broker reads, grant the exact read names in the agent host's `allow_read` too.
5. Ask Cupel to create an issue in the team allowed by the policy. The broker sends a matching request without a prompt and denies requests outside the policy.

If the connection drops after submission, check the upstream server before asking again. Cupel and its broker do not replay writes. The broker forwards tools, not MCP resources or skills. Writes do not require the Monty worker.

### Limit unattended writes

Set `allow_write` to an object whose keys are exact upstream tool names. Each value is a JSON Schema for the allowed arguments. The schema must use `"type": "object"` and `"additionalProperties": false`. Only expose tools and argument values you want reachable clients to use without confirmation. Use `{"allow_write": {}}` to allow no writes.

This example allows `save_issue` to create issues for one Linear team. Replace the placeholder with your team's ID. The policy rejects an `id` argument, which would update an existing issue.

```json
{
	"allow_write": {
		"save_issue": {
			"type": "object",
			"additionalProperties": false,
			"required": ["team", "title"],
			"properties": {
				"team": { "const": "YOUR-LINEAR-TEAM-ID" },
				"title": { "type": "string", "minLength": 1 },
				"description": { "type": "string" }
			}
		}
	}
}
```

Only the broker administrator should be able to edit the policy. When the policy or upstream registration changes, the broker stops accepting calls until you restart it. Restart after a tool changes to load the new catalog, and verify that the policy still authorizes only the intended operations.

### Approve a direct write in the protected TUI

1. Start the [protected Linux coding TUI](../packaging/protected/README.md).
2. Register the server in `/plugin`. For Linear, use `https://mcp.linear.app/mcp` and choose OAuth. Select **Sign in** and open the displayed URL in a browser on the same machine. Enable the registration.
3. Open the registration's actions. Check for **Writes available with approval**. You do not need an `allow_read` grant for a write.
4. Ask Cupel to create an issue. In **Review one MCP mutation**, check the registration, endpoint, wire tool name, project, and JSON arguments. For Linear, check the team, title, and description. Press **Page Down** or **Page Up** to read details that don't fit on one page.
5. From any page, use the arrow keys to select **Send this operation once** and press **Enter**. The option is labeled **Approve** in narrow terminals. To cancel without sending, press **Enter** on the default **Cancel** option or press **Esc**.

Cupel returns the server's result, including the issue link if the server provided one. If the connection drops after dispatch, check the server before asking again. Cupel does not retry the write.

### Remember or revoke approval for a hosted write

Choose **Always allow this tool in this project** on the final page of the review. The option is available for eligible hosted writes in the TUI with a private Cupel home outside the project. It is not available for environment tokens, whose account Cupel cannot verify.

The approval covers future calls to that tool with different arguments, even after Cupel restarts. For example, Linear's `save_issue` can both create and update issues. A different project, registration, endpoint, sign-in, or tool definition needs fresh approval. Remembered approvals do not enable writes in `mcp.run`, in plain mode, in ACP, or after remote skill activation. They do not change broker policy.

To revoke an approval, open `/plugin` and press **Ctrl+G**. Select the registration, endpoint, and tool, then press **Delete**. Cupel removes all saved versions for that target in this project, including approvals for older sign-ins or tool definitions. Open sessions check the updated approvals before sending their next write.

## Run the preview

Release archives include the version of Monty that Cupel expects. The installer places the worker beside `cupel` and `cupel-acp`. If your older `/update` replaced only `cupel`, rerun `install.sh` once to install the full bundle. See [release packaging](../packaging/README.md) for platform support.

For source builds, put the trusted Monty runtime beside the Cupel executable. Use the version in `Cargo.lock` and name the file `cupel-monty-<version>`. If the worker is missing or incompatible, `describe` remains available but `run` does not. Cupel never falls back to system Python or `bash`.

Run `describe` after approving a read. When Monty is available, approved reads include a
`revision`. On an `all_tools` registration, `name` is the wire name for direct calls and
`python_name` is the alias for Python. Otherwise, use `name` in Python. Pass `server`,
`revision`, and `code` in a `run` request. If the catalog changes, run `describe` again.

Check `inputSchema` for required arguments, defaults, and constraints that the Python
declarations do not show. `inputSchemaPartial: true` means the listing shows only a
bounded subset. Cupel still validates arguments against the full wire schema. Treat
schemas and descriptions as untrusted server data.

Each remote result has `blocks` and, when present on the wire, `data`. Each block has a `type` and a run-scoped `handle`. A text block also has `text` if it fits the 1 KiB per-block and 4 KiB per-run inline limits. Longer text remains accessible by handle for final selection, up to 16 KiB.

Use the fields in the Python declaration for typed access. Cupel keeps extra fields
that the output schema permits, but Monty rejects bracket indexing for undeclared
keys. Use `data.get('priority')` for an extra field named `priority`. Check the
returned value's type before using it in a typed expression.

If the server supplies no output schema, `data` has type `JsonValue`. Check its
shape and narrow the value before using it:

```python
	data = tracker_read({}).get('data')
	n = data.get('n') if isinstance(data, dict) else None
	n + 1 if isinstance(n, int) else None
```

Replace `tracker_read` with the alias from `describe`.

Return bounded JSON as the final expression, or return `{"$block": handle}` to select a block. Cupel returns selected text directly. A selected image with a supported MIME type and matching file signature reaches vision models as an image. Cupel discards stdout and unselected blocks. Cancelled or failed requests are not replayed.

Each run can make up to eight tool calls. On failure, Cupel reports completed calls
and gives syntax, type, runtime, or limit guidance when it can identify the cause.
It does not include raw exception messages or stdout.

For servers that support [conditional catalog verification](mcp-catalog-revision.md),
Cupel checks the whole catalog's revision instead of downloading every page again.
Other servers still get a full catalog check before each call.

## Activate an MCP skill

In the TUI, ask Cupel to use a skill by its displayed `mcp:` name. For an unlisted skill, provide the registered server ID and its `SKILL.md` URI. Cupel lists skills only for servers that declare the Skills extension and Resources capability. Listing fetches metadata, not files. Use `describe` to search beyond the initial catalog.

Check the origin in the approval pane before choosing **Activate verified skill**. Cupel checks the file size, SHA-256 digest, and all frontmatter before passing the instructions to the model. `read_skill` loads supporting files from the approved manifest on demand. A verification failure clears the affected approval. Loading a nested skill requires its own approval. Plain mode cannot approve a skill, and `read_skill` does not require Monty.

After activation, the session blocks agent-issued local commands and workspace edits. It also stops dispatching lifecycle hooks. Those restrictions remain after compaction. Start a new session to restore local execution or reload configuration. Cupel does not resume transcripts that contain an activated MCP skill.

## Export a selected artifact

Cupel returns an artifact ID for selected audio, embedded resources, resource links, and verified skill supporting files that exceed the 64 KiB text limit or are not UTF-8. In the TUI, run `/mcp-export <id> <path>` to save an artifact. Quote paths that contain spaces. Cupel writes audio and skill files as raw bytes. It writes other resources as MCP block JSON and never fetches resource links. Export refuses to overwrite an existing file.

Cupel keeps up to eight artifacts and 16 MiB in memory per session. A code-mode artifact is limited to 256 KiB. Exporting an artifact does not consume it. Artifacts do not survive session restart or resume.

## Test with the pinned worker

The Linux and macOS CI test jobs install the [hash-pinned Monty runtime](../.github/requirements/mcp-worker.txt), check its version against `Cargo.lock`, and run the MCP tests that require a worker. The jobs fail if the end-to-end test does not run and pass.

To run the MCP tests with the pinned binary:

```sh
CUPEL_TEST_MONTY=/absolute/path/to/monty \
	cargo test --locked -p cupel-coding-agent --lib mcp:: -- --ignored
```

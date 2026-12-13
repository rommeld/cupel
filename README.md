# Cupel

Cupel is a terminal coding agent that reads, searches, and edits files and runs shell commands in
your project. Use a ChatGPT subscription, an API key, or a local model.

## Get started

1. On macOS or Linux, run `sh install.sh` from the Cupel checkout.
2. With the default install location, run `export PATH="$HOME/.cupel/bin:$PATH"`. Add the same line
   to your shell startup file if you want `cupel` available in new terminals.
3. Change to the project you want to work on and run `cupel`.
4. If you have a ChatGPT subscription, type `/login openai-codex` and follow the sign-in prompts.
   For an OpenAI API key, set `OPENAI_API_KEY` before starting Cupel, then run `/provider openai`.
   For a downloaded Ollama model, start `ollama serve`, then select the model in `/model`.
5. Type `Explain how this project is organized. Do not edit any files.` and press **Enter**.
   Cupel shows which files it reads and reports what it finds.

Run `/help` for commands and shortcuts. Cupel can run shell commands with your account's permissions.

### From source

From the Cupel checkout, use the Rust toolchain pinned in `rust-toolchain.toml`:

```sh
cargo install --locked --path crates/cupel-tui
cargo install --locked --path crates/cupel-acp
```

## Subscribe to MCP events

Events are off by default. Use a trusted project and a server that supports the
[Events beta](https://github.com/modelcontextprotocol/ext-events/blob/537c03d0815f422ce2b347651185164d53abbd32/specification/beta/events/events.mdx)
with MCP `2026-07-28`. Keep your Cupel home outside the project with mode `0700`.
Cupel stores filters, instructions, recent events, and replay cursors there.

1. In `~/.cupel/config.toml`, set `events = true` under `[mcp.servers.<id>]` for your server.
   Run `/hot-reload`, then enable the server in `/plugin`.
2. Select **Browse event types**. Press **Enter** on an event to inspect its filter and delivery modes.
3. Press **N** to poll or **P** for push. Enter a JSON filter, such as `{"env":"production"}`.
4. Press **Enter** for notifications only. For automatic turns, press **Tab** first, enter standing
   instructions such as `Summarize the deployment. Do not make changes.`, then press **Enter**.
5. Review the project, server, event, action, and filter. Scroll to the end and press **Y** to save.
6. To check for gaps or errors, open `/plugin`, press **Ctrl+E**, and select the subscription.
   Press **Enter** to review it. Press **Space** to pause or resume, or **Delete** then **Y** to remove it.

Poll and push require an open terminal session. Cupel requests up to five minutes of replay on
reconnect. Servers without replay lose events during downtime. Cupel keeps the last 16 events per
subscription and allows 16 subscriptions per project.

Automatic turns wait for an idle session and use its tools, permissions, hooks, and confirmations.
Cupel starts at most one event turn per project every 30 seconds. Choose notifications only if you
do not want the model to use existing permissions.

### Receive signed webhooks with the terminal closed

Run one worker per trusted project under a dedicated OS account. Use the same host, account, and
`CUPEL_HOME` for setup and the worker. The worker needs write access to its private Cupel home,
not the project. It can summarize events without tools or workspace hooks.

1. Enable events on an HTTPS server as above. Sign in or use **Set token** in `/plugin`.
   Save a project or global default. Session overrides and environment bearer tokens do not qualify.
2. Add this table to your home `config.toml`. Use the canonical project path, your public HTTPS
   origin without a trailing slash, and a built-in model. Set provider credentials in the service
   environment.

   ```toml
   [mcp.event_worker]
   project = "/srv/deployments"
   origin = "https://events.example.org"
   model = "provider/model-id"
   ```

3. Configure your HTTPS proxy to forward only JSON `POST /events/<id>` requests to `127.0.0.1:9785`.
   Preserve the exact body, `webhook-id`, `webhook-timestamp`, `webhook-signature`, and
   `X-MCP-Subscription-Id`. Disable callback logging and keep the host clock synchronized.
4. Run `cupel mcp event-worker 9785` from the project directory. Configure your service manager
   to restart the worker with backoff on failure.
5. Run `/hot-reload` and follow the subscription steps above. Press **W** for webhook delivery.
   Review the origin and model before saving. You can now close the terminal.
6. To check the lease and latest summary, open `/plugin`, press **Ctrl+E**, then **R** to refresh.
   Open the subscription. Treat the summary as untrusted output.

Delete subscriptions while the worker runs for immediate remote cleanup. Stop the worker to halt
intake and execution. Restart it with the same configuration and private state to resume queued work.
An interrupted summary can run again. Retries and replay are finite, so check the source after a gap.

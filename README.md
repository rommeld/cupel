<p align="center">
  <img width="200" height="200" alt="Cupel mascot" src=".github/cupel-logo.png" />
</p>

# Cupel

Cupel is a terminal coding agent that reads, searches, and edits files and runs shell commands in
your project. Use a ChatGPT subscription, an API key, or a local model.

[Website](https://cupel.si) · [Releases](https://github.com/rommeld/cupel/releases) ·
[Report an issue](https://github.com/rommeld/cupel/issues)

## Get started

1. Install Cupel on macOS or Linux:

	```sh
	curl -fsSL https://raw.githubusercontent.com/rommeld/cupel/main/install.sh | sh
	```

2. From your project directory, start Cupel:

	```sh
	export PATH="$HOME/.cupel/bin:$PATH"
	cupel
	```

3. If you have a ChatGPT subscription, type `/login openai-codex` in Cupel and follow the sign-in
   prompts. Otherwise, [set up an API key](#providers) or [connect a local model](#local-models).
4. Type `Explain how this project is organized. Do not edit any files.` and press **Enter**.
   Cupel shows which files it reads and reports what it finds.

Add the `export` line to your shell startup file so that `cupel` works in new terminals. The
installer also adds `cupel-acp` for [editors and other ACP clients](#acp-clients). If you set
`CUPEL_HOME` or `CUPEL_INSTALL_DIR`, add your actual install directory to `PATH` instead.

### Update Cupel

If you used the installer, run `/update` in Cupel to update and restart. You can also rerun the
installer. To skip the startup update check, set `"checkForUpdates": false` in your home settings.

### From source

Use the Rust toolchain pinned in [`rust-toolchain.toml`](rust-toolchain.toml):

```sh
git clone https://github.com/rommeld/cupel.git
cd cupel
cargo install --locked --path crates/cupel-tui
cargo install --locked --path crates/cupel-acp
```

## Providers

For an API key, set the environment variable before launching Cupel. In Cupel, run `/provider <name>`
to select the provider. For example, set `OPENAI_API_KEY` and run `/provider openai`.

| Provider | Authentication |
| --- | --- |
| `anthropic` | `ANTHROPIC_API_KEY` or `ANTHROPIC_AUTH_TOKEN` |
| `openai` | `OPENAI_API_KEY` |
| `openai-codex` | `/login openai-codex` |
| `amazon-bedrock` | AWS credential chain or `AWS_BEARER_TOKEN_BEDROCK` |
| `fireworks` | `FIREWORKS_API_KEY` |
| `openrouter` | `OPENROUTER_API_KEY` |
| `google` | `GOOGLE_API_KEY` or `GEMINI_API_KEY` |
| `xai` | `XAI_API_KEY` |

Use `/model` to list models and `/model <id>` to select one. Use `/thinking <level>` to change the
reasoning effort. If the ChatGPT sign-in callback is unavailable, run `/login openai-codex device`.
Run `/logout openai-codex` to remove the saved login.

### Local models

Start `ollama serve`, then use `/model` in Cupel to choose a model you've downloaded. Cupel checks
`OLLAMA_HOST` and defaults to `http://localhost:11434`.

To set a larger context window or use another OpenAI-compatible endpoint, add an entry to
`~/.cupel/models.json`. Replace the model ID and context limits with values for your model:

```json
[
	{
		"id": "qwen3:8b",
		"name": "Qwen 3 8B (Ollama)",
		"api": "openai-completions",
		"provider": "ollama",
		"baseUrl": "http://localhost:11434/v1",
		"reasoning": false,
		"input": ["text"],
		"cost": { "input": 0, "output": 0, "cachedRead": 0, "cachedWrite": 0 },
		"contextWindow": 32768,
		"maxTokens": 8192,
		"compat": {
			"requiresApiKey": false,
			"supportsStore": false,
			"supportsDeveloperRole": false,
			"supportsStrictMode": false,
			"maxTokensField": "max_tokens"
		}
	}
]
```

For `llama-server`, use the URL where your server listens, such as `http://localhost:8080/v1`.
Cupel requires HTTPS for inference except on `localhost` or a loopback address.

## Work in a project

Start `cupel` in your project directory. Use `/sessions` to browse saved sessions or `cupel --resume`
to reopen the latest one. Use `/new` to start a separate conversation.

To send one prompt without the terminal interface, pipe it into plain mode:

```sh
printf 'Explain this project without editing files.\n' | cupel --plain
```

Caution: Cupel can run shell commands with your account's permissions. Project trust checks do not
sandbox commands. Review changes with `/changes`. Use `/undo` to reverse Cupel patches, but review
shell side effects separately. `/undo` cannot reverse shell commands.

### Terminal controls

| To | Use |
| --- | --- |
| Refer to a file | `@path`, then **Tab** to accept a completion |
| Send or queue a prompt | **Enter** |
| Add a line to the draft | **Shift+Enter** |
| Edit the draft in your configured editor | **Ctrl+G** |
| Cancel the current turn | **Esc** |
| Find text in the transcript | **Ctrl+F** |
| List commands and shortcuts | `/help` |

## Configure Cupel

Put project instructions in `AGENTS.md` or `CLAUDE.md`. Put personal settings in
`~/.cupel/settings.json`. Keep credentials out of the project. Set `CUPEL_HOME` to use a different
home directory. Use `.cupel/settings.json` in the project to share presets or tool repeat limits.

### Themes

Use `/themes` to list installed themes, or `/themes <id>` to switch. The default `cupel` theme uses
your terminal colors. Copy an [example palette](https://github.com/rommeld/cupel/tree/main/themes) to
`~/.cupel/themes/<id>.json` and run `/hot-reload` to load it. The Ayu palettes use colors from Zed's
Ayu theme. The Nightfox palettes use colors from [`cange/nightfox.zed`](https://github.com/cange/nightfox.zed).

### Skills

Put a `SKILL.md` file in `.cupel/skills/<name>/` or `~/.cupel/skills/<name>/`. Give it a `name` and
`description` in its YAML header. Start a new session or run `/hot-reload` to discover the skill.

### Hooks

To run a script on a session event, put an executable in `~/.cupel/hooks/<event>/` or in a trusted
project's `.cupel/hooks/<event>/`. Use `session-start`, `user-prompt-submit`, `stop`, or `session-end`
as the event name. Hooks receive JSON on standard input. They cannot block the event.

## MCP tools

Use the Model Context Protocol (MCP) to connect tools from an installed program or a hosted service.
For example, if `mcp-server-filesystem` is on your `PATH`, register it from the directory you want
to share:

```sh
cupel mcp add files -- mcp-server-filesystem "$PWD"
```

Start Cupel in a trusted project. Open `/plugin`, select `files`, and enable it. Enable only
programs you trust. Cupel grants the agent access to all tools a local program advertises, including
writes.

### Hosted MCP tools

To connect a hosted service such as Linear, register its HTTPS endpoint:

```sh
cupel mcp add linear --url https://mcp.linear.app/mcp --all-tools
```

In `/plugin`, select `linear`, choose **Sign in**, and enable it. Registration alone does not grant
tool access. Before approving a hosted write, check the endpoint, tool, and arguments. If the
connection drops after submission, check the service before trying again. Cupel does not retry writes.

For eligible hosted reads, you can approve future calls in the terminal interface. Verify that the
tool only reads data before you approve it. A server's read-only hint is not proof. Open `/plugin`
and press **Ctrl+G** to review saved approvals or revoke one with **Delete**.

In `/plugin`, save a project or global default to select the server in plain mode and ACP. Those
modes cannot show interactive approval prompts. To authorize specific hosted reads in those modes,
list their exact tool names in `allow_read` under `[mcp.servers.<id>]` in Cupel's home `config.toml`.
Python code mode requires approved reads, supported schemas, and the matching Monty worker.
It cannot call writes or local programs.

For unattended writes, use a [separate broker](https://github.com/rommeld/cupel/tree/main/packaging/broker).
Ordinary installations do not isolate credentials from other processes running as your user.

### MCP event notifications

In your home `config.toml`, set `events = true` on an existing `[mcp.servers.<id>]`
registration and run `/hot-reload`. The server must be enabled and advertise the
[MCP Events beta extension](https://github.com/modelcontextprotocol/ext-events/blob/537c03d0815f422ce2b347651185164d53abbd32/specification/beta/events/events.mdx).
The tools broker does not forward Events.

1. Open `/plugin`, select the server, and choose **Browse event types**.
2. Select an event type and open its details. Check the input schema for filter fields.
3. If the event offers poll delivery, press **N**. Enter a JSON object and press **Enter** to review it.
4. Check the project and arguments. Scroll to the end of the review. Press **Y** to save,
   or **Esc** to cancel without subscribing.

Cupel refreshes the catalog when you open it, press **R**, or review a new subscription.
It does not listen for `notifications/events/list_changed`.

To manage saved subscriptions, open `/plugin` and press **Ctrl+E**. Press **Space** to pause
or resume, or **Delete** to remove a subscription. You can manage subscriptions while the
server is offline. Polling requires a trusted project, a private Cupel home outside the project,
and the same registration and account. Use a saved account instead of an environment token for
authenticated polling.

Poll subscriptions only notify you while the TUI is open. They do not start agent turns
or change MCP tool permissions. When you reopen the project, Cupel sends the saved cursor
and requests at most five minutes of replay. A server may offer no replay or report a gap.
Cupel retains bounded recent deliveries and shows gaps and drops in the subscriptions list.
Push, webhooks, and delivery while Cupel is closed are not available.

## ACP clients

Use `cupel-acp` with clients that support version 1 of the Agent Client Protocol (ACP). Install Cupel
where the client runs the agent. If the client runs in a container or on a remote host, install Cupel
there too.

1. Run `command -v cupel-acp` in that environment to find its absolute path.
2. Set the client to launch that path. In Zed, use the [example settings](https://github.com/rommeld/cupel/blob/main/crates/cupel-acp/examples/zed-settings.json)
   and replace the command placeholder. In OpenHands SDK, set `ACPAgent(acp_command=["/absolute/path/to/cupel-acp"])`.
3. Make the provider credentials available to the agent. To reuse a ChatGPT login, run
   `/login openai-codex` in `cupel` in the same environment first. The client supplies the project
   directory, not Cupel's credentials.

[Contribute to Cupel](CONTRIBUTING.md)

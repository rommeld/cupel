# Cupel

Cupel is a terminal coding agent. It can search your project, edit files, and run
shell commands with your account's permissions.

## Get started

### Install Cupel

On macOS or Linux, install the latest release from a Cupel checkout:

```sh
	sh install.sh
```

You can also [build from source](#build-from-source). Both installers put
`cupel`, `cupel-acp`, and the Monty worker in `~/.cupel/bin` by default.
Add that directory to your `PATH`:

```sh
	export PATH="$HOME/.cupel/bin:$PATH"
```

For new terminals, add the same line to your shell startup file.

### Run your first task

Change to your project directory. Choose how to connect to a model:

| Provider | In your terminal | In Cupel |
| --- | --- | --- |
| ChatGPT subscription | Run `cupel`. | Run `/login openai-codex`. After you sign in, run `/provider openai-codex`. |
| OpenAI API | Export `OPENAI_API_KEY`, then run `cupel`. | Run `/provider openai`. |
| Ollama | Start `ollama serve` in another terminal, then run `cupel`. | Run `/model` and select a downloaded model. |

Type `Explain how this project is organized. Do not edit any files.` and press
**Enter**. Cupel lists the files it reads and summarizes the project.

Run `/help` for commands and shortcuts. For server notifications, see
[Subscribe to MCP events](https://cupel.si/documentation/plugins.html#mcp-event-notifications).

### Build from source

Use the Rust toolchain in `rust-toolchain.toml` and Python 3.11 or later with
`pip`. On macOS, install the Xcode Command Line Tools for `lipo`.

Run the installer from the checkout. `cargo install` alone omits the Monty
worker that Cupel's default `code` tool requires.

```sh
	sh install.sh --from-source
```

For a development build, see [Run Cupel from a checkout](CONTRIBUTING.md#run-cupel-from-a-checkout).

## Change a task while Cupel works

Type a clarification such as `Also test empty input.` Choose when to send it:

| Shortcut | What Cupel does |
| --- | --- |
| **Ctrl+N** | Finishes the reply and its tool calls before sending your message. The current reply can still run commands. |
| **Ctrl+Enter** or **Ctrl+J** | Interrupts the reply to send your message sooner. Tools already running still finish. |
| **Enter** | Queues your message until the task ends, even if the reply fails. |

Press **Alt+Up** to edit pending messages without stopping the task. Press **Esc**
to stop the task and recover pending messages. Cupel restores steering messages in
submission order, then queued follow-ups, then your draft.

If a configuration error blocks a request, Cupel returns unsent messages to the
editor. Fix the error before you send them again.

To change **Steer next**, set `"steerNextKey": "Ctrl+P"` in `~/.cupel/settings.json`
and restart Cupel. You can use **Ctrl+N**, **Ctrl+B**, **Ctrl+K**, **Ctrl+P**, or
**Ctrl+X**. These shortcuts work even if your terminal cannot distinguish
**Ctrl+Enter** from **Enter**.

## Export a headless run for Harbor

On Linux, choose a model ID from `cupel --help` and configure its credentials.
In your project directory, run this example with your model ID:

```sh
	MODEL_ID=gpt-6.1-sol
	logs=$(mktemp -d)
	printf '%s\n' 'Explain how this project is organized. Do not edit any files.' > "$logs/task.txt"
	cupel --plain --model "$MODEL_ID" --trajectory "$logs/trajectory.json" < "$logs/task.txt"
```

`--trajectory` requires piped or redirected input. The output directory must
exist. Cupel refuses to overwrite an existing file.

At shutdown, Cupel writes one [ATIF v1.7 JSON document](https://github.com/harbor-framework/harbor/blob/main/rfcs/0001-trajectory-format.md)
to `$logs/trajectory.json`, even after a handled error or `SIGTERM`. With
`--resume`, the export includes only new steps. The export does not change
standard output or the JSONL session log.

Review the file before you share it. The task, replies, tool arguments, and tool
output can contain secrets. Cupel omits configured credentials, request headers,
private provider metadata, images, and model reasoning.

If you have Harbor installed, validate the export in the same shell:

```sh
	python -m harbor.utils.trajectory_validator "$logs/trajectory.json"
```

To test the export without a provider account, run the
[Harbor integration test](CONTRIBUTING.md#test-harbor-exports).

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

Learn how to [subscribe to MCP events](https://cupel.si/documentation/plugins.html#mcp-event-notifications).

### From source

The default `cupel` profile requires the pinned Monty worker beside the executable.
Cargo installs the Rust binaries but not the worker. From the checkout, use the Rust
toolchain in `rust-toolchain.toml` and Python 3 with `venv` and `pip`:

```sh
	root=${CARGO_INSTALL_ROOT:-${CARGO_HOME:-$HOME/.cargo}}
	cargo install --locked --root "$root" --path crates/cupel-tui
	cargo install --locked --root "$root" --path crates/cupel-acp
	python3 -m venv target/monty
	target/monty/bin/python -m pip --isolated install --require-hashes --only-binary=:all: --no-deps \
		-r .github/requirements/mcp-worker.txt
	version=$(target/monty/bin/monty --version)
	install -m 755 target/monty/bin/monty "$root/bin/cupel-monty-${version#monty-runtime }"
	export PATH="$root/bin:$PATH"
```

To run without Monty, use `cupel --direct-tools`.

## Change a task while Cupel works

Type a clarification such as `Also test empty input.` Choose when Cupel sends it:

- **Ctrl+N** steers the next request. Cupel keeps the current reply and finishes its tool calls first.
  The reply can still run commands before the clarification takes effect.
- **Ctrl+Enter** or **Ctrl+J** steers now. Cupel can redirect sooner by interrupting a streaming reply.
  Tools already running still finish.
- **Enter** queues a follow-up for when the task ends, even if the reply fails.

If a configuration error prevents sending a request, Cupel returns the unsent messages to the editor.
Fix the configuration before you submit them again.

Press **Alt+Up** to edit pending messages or **Esc** to abort and recover them.
Cupel restores steering messages in submission order, then queued follow-ups, then your draft.

To rebind **Steer next**, set `"steerNextKey": "Ctrl+P"` in `~/.cupel/settings.json` and restart Cupel.
Choose **Ctrl+N**, **Ctrl+B**, **Ctrl+K**, **Ctrl+P**, or **Ctrl+X**. None requires modified Enter support.

## Export a headless run for Harbor

On Linux, run these commands from your project. Set `MODEL_ID` to a model available in
`cupel --help`, and configure its credentials if needed.

```sh
	MODEL_ID=gpt-6.1-sol
	logs=$(mktemp -d)
	printf '%s\n' 'Explain how this project is organized. Do not edit any files.' > "$logs/task.txt"
	cupel --plain --model "$MODEL_ID" --trajectory "$logs/trajectory.json" < "$logs/task.txt"
```

`--trajectory` requires redirected or piped standard input. The output directory must exist, and
the output file must not exist. Cupel writes one [ATIF v1.7 JSON document](https://github.com/harbor-framework/harbor/blob/main/rfcs/0001-trajectory-format.md)
at shutdown, even after a handled error or `SIGTERM`. Existing JSONL sessions and standard output
are unchanged. With `--resume`, the export records only new steps.

The export does not copy configured credentials, request headers, or private provider metadata.
It does contain task text, assistant replies, tool arguments, and tool output. Those fields can
contain sensitive data. Review the file before sharing it. Images and model reasoning are omitted.

To validate the file in an environment with Harbor installed, run:

```sh
	python -m harbor.utils.trajectory_validator "$logs/trajectory.json"
```

To verify export without a provider account, run the loopback integration test from the Cupel
checkout. Harbor is only a test dependency, and the test does not contact a model provider.

```sh
	cargo build --locked -p cupel-tui
	uvx --from harbor==0.29.0 python crates/cupel-tui/tests/support/trajectory.py target/debug/cupel
```

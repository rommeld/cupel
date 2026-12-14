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

From the Cupel checkout, use the Rust toolchain pinned in `rust-toolchain.toml`:

```sh
cargo install --locked --path crates/cupel-tui
cargo install --locked --path crates/cupel-acp
```

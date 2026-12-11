# Contributing to cupel

Contributions are welcome: bug reports, documentation, tests, provider support,
and improvements to the CLI, TUI, agent, or tools.

Not sure where to start? Open an issue or a draft pull request. Small,
well-explained improvements are a great starting point.

## Getting started

1. Fork the repository and create a branch for your change.
2. Install Rust with rustup; the repository pins its toolchain, rustfmt, and Clippy.
3. Read the [README](README.md) for setup and usage.

Build and run locally:

```sh
cargo check --workspace
cargo run -p cupel-tui
```

Running an actual agent requires a configured provider or local model.

## Making a change

- Keep changes focused. Discuss larger features or behavior changes in an issue first.
- Follow existing patterns and avoid unrelated cleanup.
- Add regression tests for bug fixes and tests for new behavior.
- Prefer mock providers and local fixtures over paid API calls in automated tests.
- Preserve provider-neutral interfaces, predictable tooling, and existing safety boundaries.
- Update documentation when commands, settings, or user-visible behavior change.

### Required CI checks

Use the toolchain pinned in `rust-toolchain.toml`. Run the dependency checks
and formatting before Clippy and tests, as [CI](.github/workflows/ci.yml) does:

```sh
cargo install cargo-audit --version 0.22.2 --locked
cargo install cargo-deny --version 0.22.3 --locked
cargo audit
cargo deny --locked check
cargo fmt --all --check
```

[`deny.toml`](deny.toml) sets the dependency license and source policy.
Install the [cargo-nextest](https://nexte.st/docs/installation/pre-built-binaries/)
version pinned in CI, then run:

```sh
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo clippy --workspace --lib --bins --locked -- -D clippy::unwrap_used
cargo nextest run --workspace --locked
cargo test --workspace --locked --doc
cargo build --workspace --locked
```

Run the doctest command separately because nextest does not run doctests.

Run the packaging suite with Python 3.13:

```sh
python3 -m unittest discover -s packaging -p 'test_*.py' -v
```

CI runs the full packaging suite on Linux and repeats the installer tests
(`test_release.py`) on macOS, where the installer uses `lockf` instead of `flock`.
On each platform, both Clippy checks must pass before tests and builds start.
To reproduce the worker tests, create a temporary virtual environment:

```sh
venv=$(mktemp -d)
python3 -m venv "$venv"
"$venv/bin/python" -m pip --isolated install --require-hashes --only-binary=:all: --no-deps \
	--index-url https://pypi.org/simple -r .github/requirements/mcp-worker.txt
CUPEL_TEST_MONTY="$venv/bin/monty" cargo test --locked -p cupel-coding-agent --lib mcp::tests:: -- --ignored
rm -rf "$venv"
```

Check that `code_mode_joins_dependent_reads_and_only_returns_the_selection`
passes rather than skips. CI checks the worker version against `Cargo.lock`
before it runs the tests.

### Check a committed Rust diff

CI reports new ordinary Rust comments and rejects new blanket lint suppressions.
Run the same check against committed changes:

```sh
git fetch origin main
cargo run --locked -p no-new-comments -- --base origin/main --head HEAD --deny-blanket-allows
```

## Issues and pull requests

For bugs, include your cupel version, operating system, reproduction steps,
and expected versus actual behavior. For inference problems, include the
provider and model when relevant.

Never publish API keys, credentials, or sensitive code from logs or transcripts.

In a pull request, explain what changed, why, and how you tested it. Include
screenshots for visible TUI changes. Mention any checks you could not run.

## AI-assisted contributions

AI-assisted contributions—including changes made with cupel—are welcome.
You remain responsible for understanding, reviewing, and testing everything
you submit. Generated code must meet the same standards as any other contribution.

## License

Contributions are made under the project's [MIT license](LICENSE).

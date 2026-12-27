# Contributing to cupel

Contributions are welcome: bug reports, documentation, tests, provider support,
and improvements to the CLI, TUI, agent, or tools.

Not sure where to start? Open an issue or a draft pull request. Small,
well-explained improvements are a great starting point.

## Getting started

1. Fork the repository and create a branch for your change.
2. Install Rust with rustup; the repository pins its toolchain, rustfmt, and Clippy.

For `cargo run`, place the pinned Monty worker beside the debug binary. Use Python 3
with `venv` and `pip`. Run these commands from the checkout:

```sh
	cargo check --workspace
	python3 -m venv target/monty
	target/monty/bin/python -m pip --isolated install --require-hashes --only-binary=:all: --no-deps \
		-r .github/requirements/mcp-worker.txt
	version=$(target/monty/bin/monty --version)
	debug=${CARGO_TARGET_DIR:-target}/debug
	mkdir -p "$debug"
	install -m 755 target/monty/bin/monty "$debug/cupel-monty-${version#monty-runtime }"
	cargo run --locked -p cupel-tui
```

To run without Monty, use `cargo run --locked -p cupel-tui -- --direct-tools`.
Running an actual agent requires a configured provider or local model.

## Making a change

- Keep changes focused. Discuss larger features or behavior changes in an issue first.
- Follow existing patterns and avoid unrelated cleanup.
- Add regression tests for bug fixes and tests for new behavior.
- Prefer mock providers and local fixtures over paid API calls in automated tests.
- Preserve provider-neutral interfaces, predictable tooling, and existing safety boundaries.
- Update the relevant instructions when commands, settings, or user-visible behavior change.

### Required CI checks

On a PR, open **Checks** and select **Pull request**. Both
**Check PR / Format and audit** and **Check PR / CI passed** must pass. The first
is the formatting check. The second also requires any jobs selected for the PR.
Open a job to see its logs. To retry a failure, open the run under **Actions** and
select **Re-run failed jobs** if you have write access.

Ordinary PR checks run on Linux. For a macOS-specific PR, add the `ci: macOS`
label to run native checks on the PR merge commit. Create the label first if it
does not exist. You do not need a Mac to contribute.

Pushes to `main` run **Main CI and release**. For a full run on a branch, open
**Actions**, select **Rust checks**, and select **Run workflow**. The nightly and
manual runs include macOS, dependency checks, and packaging tests. Neither can
publish a release.

Local checks are optional. Use the toolchain pinned in `rust-toolchain.toml`.
Run the dependency commands after changing a manifest, lockfile, or dependency
policy:

```sh
cargo install cargo-audit --version 0.22.2 --locked
cargo install cargo-deny --version 0.22.3 --locked
cargo audit
cargo deny --locked check --hide-inclusion-graph
cargo fmt --all --check
```

`deny.toml` sets the dependency license and source policy. These commands read
the working tree, not the index. Use the tools' default advisory fetch behavior
for a fresh check. An offline run uses cached advisories and cannot replace
nightly or release CI.

Install the `cargo-nextest` version pinned in CI, then run:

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

Selected Linux packaging jobs run the full suite. Native CI also runs
`test_release.py` to exercise the macOS installer's use of `lockf`.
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

### Check Rust changes before committing

CI reports new ordinary Rust comments and rejects new blanket lint suppressions.
Documentation comments are exempt. The checker cannot tell whether an ordinary
comment is useful or who wrote it. Run the same check on staged changes:

```sh
cargo run --locked -p no-new-comments -- --staged --deny-blanket-allows
```

To run it and `cargo fmt --all --check` on every commit, install the repository's
hook once. Check `git config --show-origin --get core.hooksPath` and
`git rev-parse --git-path hooks/pre-commit` first. If you already have a hook
setup, call `.githooks/pre-commit` from it instead of replacing it. Otherwise,
run:

```sh
git config --local core.hooksPath .githooks
```

Neither check stages or rewrites files. The comment checker reads the index, but
Cargo formatting reads the working tree. For a partially staged commit, use
`git stash push --keep-index --include-untracked` to set aside unstaged changes,
then run the checks or commit. Restore the stash afterward. To reject ordinary
comments as well, use `CUPEL_DENY_COMMENTS=1 git commit` or pass `--deny-comments`
to the checker. The hook is optional. CI still checks committed Rust changes:

```sh
git fetch origin main
cargo run --locked -p no-new-comments -- --base origin/main --head HEAD --deny-blanket-allows
```

To use the checker in another repository, run
`cargo install --locked --path tools/no-new-comments` from the Cupel checkout.
Then run `no-new-comments --staged` from the other repository.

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

Contributions use the project's MIT license.

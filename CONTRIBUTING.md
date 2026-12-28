# Contributing to Cupel

## Report a bug

Remove credentials and sensitive code before you share logs or transcripts.
Include the following details in your issue:

- The Cupel version and operating system.
- The steps to reproduce the bug.
- What you expected and what happened instead.
- The provider and model, if the problem involves a model request.

## Run Cupel from a checkout

Install Rust with `rustup`. The repository pins Rust, `rustfmt`, and Clippy in
[`rust-toolchain.toml`](rust-toolchain.toml).

Run these commands from the repository root. The default `code` tool requires
a matching Monty worker beside the Cupel executable. Install the worker with
Python 3, `venv`, and `pip`:

```sh
	cargo check --workspace --locked
	python3 -m venv target/monty
	target/monty/bin/python -m pip --isolated install --require-hashes --only-binary=:all: --no-deps \
		--index-url https://pypi.org/simple -r .github/requirements/mcp-worker.txt
	version=$(target/monty/bin/monty --version)
	debug=${CARGO_TARGET_DIR:-target}/debug
	mkdir -p "$debug"
	install -m 755 target/monty/bin/monty "$debug/cupel-monty-${version#monty-runtime }"
```

Run `cargo run --locked -p cupel-tui`. To use standalone tools without Monty,
run `cargo run --locked -p cupel-tui -- --direct-tools` instead.
Before you send a request, [configure a provider or local model](https://cupel.si/documentation/#providers).

## Update the website

Keep user guides in [website/documentation](website/documentation/). Only
installation instructions also belong in the README. To preview the site from
the repository root, run:

```sh
	python3 -m http.server 8000 --bind 127.0.0.1 --directory website
```

Open [the documentation](http://127.0.0.1:8000/documentation/) and check the
examples you changed. Run `python3 .github/ci/test_website.py -v` with Python
3.11 or later. Pull requests run these checks without deployment credentials.

### Publish cupel.si

The [Cupel release workflow](.github/workflows/promotion.yml) sends a
`cupel-published` event after it publishes a new stable GitHub release. The
[website release workflow](.github/workflows/website.yml) checks the tag,
commit, and Cargo version bump. It stamps the version in the tagged site and
packages it as `cupel-si-<tag>`. It deploys that artifact, not the current
contents of `main`. Website failures don't undo or block the binary release.

Site edits, tag pushes, metadata syncs, and reruns of an already published
binary release don't trigger a deployment. Site edits ship with the next
Cupel version. Don't publish the site from `cupel-webpage`.

#### Set up Hetzner SFTP

The runner uploads files over SFTP on port 22 without running shell commands
on the server. In konsoleH, select the hosting for cupel.si and open
**(S)FTP/SSH → FTP Login**. Record the server and main FTP login.
[Hetzner accepts SFTP keys](https://docs.hetzner.com/managed/administration-on-konsoleh/access-details/ftp-sftp/)
only for the main FTP user. A deployment key grants that user's full file
access, including other sites in the same hosting account.

Generate a dedicated key outside the checkout. Use an unused filename and
protect the private key, which has no passphrase. Under **Public SFTP Keys → Add**, paste
the complete RFC4716 public key printed by the second command.

```sh
ssh-keygen -t rsa -b 4096 -N '' -C cupel.si-ci -f ~/.ssh/cupel-si-ci
ssh-keygen -e -m RFC4716 -f ~/.ssh/cupel-si-ci.pub
```

Replace the example host and login below. Collect a candidate **server** key
and compare its SHA256 fingerprint with a trusted record or Hetzner support.
Stop if you cannot independently verify it. Use the same host in GitHub.

```sh
host=wwwNNN.your-server.de
login=MAIN_FTP_LOGIN
ssh-keyscan -p 22 -t rsa "$host" > ~/.ssh/cupel-si-ci.known_hosts
ssh-keygen -lf ~/.ssh/cupel-si-ci.known_hosts
```

After verification, check that the key can list the existing homepage.

```sh
echo 'ls /public_html/index.html' | sftp -F /dev/null -b - -P 22 -i ~/.ssh/cupel-si-ci \
  -oIdentitiesOnly=yes -oStrictHostKeyChecking=yes -oGlobalKnownHostsFile=/dev/null \
  -oUserKnownHostsFile="$HOME/.ssh/cupel-si-ci.known_hosts" "$login@$host"
```

#### Configure GitHub Actions

In the Cupel repository, open **Settings → Environments**. Create `cupel.si`,
allow only the branch `main`, and require a deployment reviewer. The dispatch
runs on `main` and uses its deployment scripts with the tested tag's artifact.

| Environment setting | Value |
|---|---|
| Variable `WEBSITE_TARGET` | `MAIN_FTP_LOGIN@wwwNNN.your-server.de:/public_html/` with the actual login, host and trailing slash |
| Variable `WEBSITE_SSH_PORT` | Optional, defaults to `22` |
| Secret `WEBSITE_SSH_KEY` | Entire private key from `~/.ssh/cupel-si-ci`, including both boundary lines |
| Secret `WEBSITE_KNOWN_HOSTS` | Full verified OpenSSH line from `~/.ssh/cupel-si-ci.known_hosts`, including the hostname |

Back up the web root and pause the old publisher. Under **Settings → Secrets
and variables → Actions → Variables**, set the **repository** variable
`WEBSITE_DEPLOY_ENABLED` to `true` before the next stable release. Leaving it
unset keeps the workflow in package-only mode.

Approve **Website release** when prompted. The upload stages all files before
renaming them individually, with the homepage last. The workflow compares
public pages and assets with the artifact over HTTPS. Retire the old publisher
after verification. Review obsolete files and redirects separately. The upload
doesn't delete unrelated files.

For a transient transfer failure, retry the failed **Website release** job,
not the binary release. A newer stable release makes the old run ineligible.
An interruption during renames can leave a mix of versions. Check for leftover
`*.cupel-upload-*` files after a failed transfer. To roll back, set
`WEBSITE_DEPLOY_ENABLED` to `false` and restore the last
verified artifact or the original backup through Hetzner. To check a restored
artifact, extract it as `website/` in a temporary directory and run
`sh /path/to/cupel/.github/ci/verify-website.sh` there.

## Prepare a change

Discuss major changes in an issue first. Fork the repository and create a
branch for your change.

- Follow existing code patterns. Keep unrelated cleanup out of the pull request.
- Keep shared interfaces independent of the model provider.
- Preserve permission checks and safety boundaries.
- Add regression tests for bug fixes and tests for new behavior.
- Use local fixtures or mock providers instead of paid API calls.
- Document changes to commands, settings, and user workflows.

Review, understand, and test all code you submit, including code from Cupel or
another AI tool.

## Run local checks

Run the checks that cover your change. Local checks are optional.

### Check Rust code

Install the version of `cargo-nextest` pinned in the
[Rust checks action](.github/actions/rust-checks/action.yml). Run doctests
separately because nextest skips them.

```sh
	cargo fmt --all --check
	cargo clippy --workspace --all-targets --locked -- -D warnings
	cargo clippy --workspace --lib --locked -- -D clippy::print_stdout -D clippy::print_stderr
	cargo clippy --workspace --lib --bins --locked -- -D clippy::unwrap_used
	cargo nextest run --workspace --locked
	cargo test --workspace --locked --doc
	cargo build --workspace --locked
```

### Test the Monty worker

[Install the worker](#run-cupel-from-a-checkout) and `jq` first. Some tests use
`CUPEL_TEST_MONTY`. Others look for the worker beside the test executable.
Run the suite in a temporary directory so the worker does not affect the
regular tests.

```sh
	(
		set -e
		export CUPEL_TEST_MONTY="$PWD/target/monty/bin/monty"
		version=$("$CUPEL_TEST_MONTY" --version)
		binary=$(cargo test --locked -p cupel-coding-agent --lib --no-run --message-format=json-render-diagnostics |
			jq -er 'select(.target.name == "cupel_coding_agent" and .executable != null) | .executable')
		suite=$(mktemp -d)
		trap 'rm -rf "$suite"' EXIT
		cp "$binary" "$suite/tests"
		cp "$CUPEL_TEST_MONTY" "$suite/cupel-monty-${version#monty-runtime }"
		"$suite/tests" --ignored
		cargo test --locked -p cupel-tui --test gateway -- --ignored
	)
```

Look for `code_mode_joins_dependent_reads_and_only_returns_the_selection ... ok`
in the output. CI also checks the worker version against `Cargo.lock`.

### Test Harbor exports

On Linux, [install the Monty worker](#run-cupel-from-a-checkout) and `uv`.
The test uses a local server. You do not need a provider account.

```sh
	cargo build --locked -p cupel-tui
	uvx --from harbor==0.29.0 python crates/cupel-tui/tests/support/trajectory.py \
		"${CARGO_TARGET_DIR:-target}/debug/cupel" target/monty/bin/monty
```

### Check dependencies

If you change a manifest, a lockfile, or the dependency policy in `deny.toml`,
check the working tree against current advisories. An offline run uses cached
advisories and cannot replace the nightly or release checks.

```sh
	cargo install cargo-audit --version 0.22.2 --locked
	cargo install cargo-deny --version 0.22.3 --locked
	cargo audit
	cargo deny --locked check --hide-inclusion-graph
```

### Test packaging

Run the packaging suite with Python 3.13:

```sh
	python3 -m unittest discover -s packaging -p 'test_*.py' -v
```

The Linux packaging job runs the full suite. The macOS job runs `test_release.py`
to check how the installer uses `lockf`.

## Check staged Rust changes

CI reports new Rust comments and rejects new blanket lint suppressions.
The comment check excludes documentation comments. To check the staged changes,
run:

```sh
	cargo run --locked -p no-new-comments -- --staged --deny-blanket-allows
```

Add `--deny-comments` to reject new comments instead of reporting them.
To check commits against `main`, run:

```sh
	git fetch origin main
	cargo run --locked -p no-new-comments -- --base origin/main --head HEAD --deny-blanket-allows
```

To use the checker in another repository, run
`cargo install --locked --path tools/no-new-comments` in the Cupel checkout.
Then run `no-new-comments --staged` in the other repository.

### Enable the pre-commit hook

The optional hook checks staged Rust changes and runs `cargo fmt --all --check`
on the working tree. Neither command changes files or stages edits.

Check for an existing hook before you change the Git configuration:

```sh
	git config --show-origin --get core.hooksPath
	git rev-parse --git-path hooks/pre-commit
```

If you already use a pre-commit hook, call `.githooks/pre-commit` from it.
Otherwise, enable the repository hooks:

```sh
	git config --local core.hooksPath .githooks
```

For a partial commit, use `git stash push --keep-index --include-untracked`
to set aside unstaged changes before you commit. Restore the stash afterward.
Use `CUPEL_DENY_COMMENTS=1 git commit` to reject new comments.

## Open a pull request

Explain what changed, why, and how you tested it. List any checks you could not
run. Include screenshots for visible changes to the terminal interface.

Open **Checks** and select **Pull request**. Both checks must pass:

- **Check PR / Format and audit** checks formatting and selects the dependency and packaging jobs.
- **Check PR / CI passed** verifies that all required jobs passed.

Pull requests run on Linux by default. For changes specific to macOS, add the
`ci: macOS` label to test the merge commit on macOS. Create the label if it
does not exist.

Open a job to read its logs. If you have write access, you can retry a failed
job under **Actions** by selecting **Re-run failed jobs**.

To run the full suite on a branch, open **Actions**, select **Rust checks**,
and select **Run workflow**. Manual and nightly runs include macOS, dependency,
and packaging checks. Neither publishes a release. Pushes to `main` run
**Main CI and release**.

## License

Contributions use the project's [MIT license](LICENSE).

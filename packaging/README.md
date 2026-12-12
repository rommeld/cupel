# Releasing and packaging cupel

Each release has three platform archives. Each contains `cupel`, `cupel-acp`, the
versioned Monty worker, a `cupel-bundle` declaration, both licenses, `README.md`,
and the ACP client examples under `examples/`. Linux archives also include the
[MCP broker systemd unit](broker/README.md). Archive names and `sha256sums.txt` stay unchanged.

## Automatic releases

Open a PR from a branch in this repository into `main`. In the PR description,
put the release directive on its own line:

| PR description line | Version bump |
| --- | --- |
| `Changlog: added` | Minor |
| `Changlog: changed` | Patch |
| `Changlog: fixed` | Patch |
| `Changlog: patched` | Patch |

You can use a merge commit, squash merge, or rebase merge. CI tests every PR
before merge. After a push to `main`, CI checks the pushed SHA once. A release
requires a merged PR whose GitHub-reported merge result matches that SHA.
Without an eligible release directive or an existing tag for that PR, CI runs
the normal checks, including the packaging suite, but skips release archives.

CI reads the description when it checks the push. The PR author must be a repository
owner, member, or collaborator. `Changelog:` is also accepted. `added` takes
precedence over patch directives.

CI bumps from the highest stable tag, or from the workspace version if there is
no stable tag. It moves unpublished entries under `## [Unreleased]` into the
versioned section and adds commit subjects since the last version. The release
tag adds only `CHANGELOG.md`, `Cargo.toml`, and `Cargo.lock` changes to the
checked SHA. GitHub release notes use the tagged changelog section and link to
the previous stable release, if one exists.

One hosted Mac runs the native checks, builds both Apple targets from the tag,
verifies both architectures with `lipo`, and tests the universal archive. The
Linux runners build and test both musl archives from the same commit. CI
publishes only after all three archives pass installation and upgrade checks.
`install.sh` downloads the latest GitHub release:

```sh
curl -fsSL https://raw.githubusercontent.com/rommeld/cupel/main/install.sh | sh
```

Runs on `main` are serialized. If a run fails after pushing the tag, rerun it
to reuse the same version. An interrupted draft resumes its uploads. A tag push
alone does not publish an archive or start metadata sync.

### Sync published metadata to main

After publication, CI opens or updates the PR from `automation/published-changelog`.
It applies the newest published stable version to the current `main` and keeps
unpublished notes, edits to existing changelog sections, and dependency updates.
Review the PR and merge it after the required checks pass. The metadata PR does
not start another release.

If the bot's checks need approval, select **Approve workflows to run** on the PR.
To start the checks without approval, configure `RELEASE_SYNC_TOKEN` with a bot
token that can write repository contents and pull requests.

### Verify the CI rollout

On the next PR, non-release merge, and release, open the runs in **Actions**.
Count the jobs with a macOS runner label. Use the job timestamps to record time
from workflow creation to the first step, and sum the time spent on macOS
runners. Compare with the [PR baseline](https://github.com/rommeld/cupel/actions/runs/48862429760),
the [non-release baseline](https://github.com/rommeld/cupel/actions/runs/48873148720),
and the [release baseline](https://github.com/rommeld/cupel/actions/runs/48887392123).
Include the old **Rust checks** push run for each merge. Expect one macOS job
per new run and no archive jobs on the non-release merge.

## Installing and updating

The installer and `/update` verify the release archive and install the worker
and both frontends into `${CUPEL_INSTALL_DIR:-${CUPEL_HOME:-$HOME/.cupel}/bin}`.
Both take a lock in that directory before replacing executables. If replacement
fails, they restore the previous files before returning an error. If the process
is killed and cannot roll back, the next verified installation attempt restores
the previous files before applying the archive. Keep `.cupel-install-pending`
in place until recovery completes. This protects writer operations, not a
process that starts while files are being replaced.

Older worker files stay in place for processes that still need them. Archives
with no declaration and no Monty files use the legacy layout: `cupel` and an
optional `cupel-acp`.

If the `/update` you run predates bundle support, it replaces only `cupel`.
Rerun `install.sh` once to install `cupel-acp` and the worker. Future updates
install all three. The installer requires `sha256sum` or `shasum`. Installation
and updates use the system `lockf` on macOS and require `flock` on Linux.

### Artifact verification

The release build downloads [hash-pinned Monty wheels](../.github/requirements/mcp-worker.txt)
and extracts the worker and its license. It writes one line, `v1 <worker-version>`,
to `cupel-bundle` using the version in `Cargo.lock`. The installer and `/update`
use the version in the incoming declaration, not the version in the running
Cupel. They require both frontends, `LICENSE-monty`, and exactly one executable
named `cupel-monty-<worker-version>`. The worker must report the declared version
before any live executable is replaced.

The macOS archive has a universal worker. The Linux archives use static musl
workers. Installed executables do not need a Python distribution.

Before publication, release jobs check the archive checksum, both frontends,
and the worker version. They exercise a clean install and an upgrade from the
published v0.54.0 archive. After both, the installed ACP completes a prompt
with no registry and joins two dependent MCP reads with its sibling worker.
The MCP fixture checks that the intermediate data stays out of inference. It
also removes or replaces the worker and checks that `describe` survives but
`run` fails without an interpreter fallback. Both servers run on loopback.
The macOS checks run on Apple Silicon runners.

To repeat the checks locally on a matching host, use Python 3.12+ and OpenSSL.
Download the candidate and the matching v0.54.0 archive first. The checks run
offline and need no Python packages, credentials, or system trust changes.

```sh
python3 -m unittest discover -s packaging -p 'test_*.py' -v
python3 packaging/check-release.py candidate/cupel-macos-universal.tar.gz candidate/sha256sums.txt \
	previous/cupel-macos-universal.tar.gz .github/requirements/cupel-v0.54.0.sha256sums
```

The installer test serves local fixtures through a fake `curl`; it never fetches
GitHub releases or uses real credentials. The packaged `examples/stdio_smoke.py`
can also run directly against an installed `cupel-acp` using only Python's stdlib.

## macOS signing and notarization (optional)

Unsigned binaries downloaded via a BROWSER are blocked by Gatekeeper until
`xattr -d com.apple.quarantine cupel`. Installs via `install.sh` or
any curl-based flow are unaffected (no quarantine attribute is set).

To remove the browser-download friction entirely: join the Apple Developer
Program ($99/year), then sign and notarize in the release workflow with
`codesign` + `notarytool` using a `Developer ID Application` certificate
stored in repository secrets.

## crates.io (for users who DO have Rust)

`cargo publish -p cupel-core`, then `-p cupel-agent`, then
`-p cupel-coding-agent`, then `-p cupel-tui` (dependency order matters;
path dependencies need `version =` fields added first). After that, Rust
users can `cargo install cupel-tui`. Optional - the binary channels above
serve everyone else.

## cargo-dist migration

This pipeline is hand-rolled so every step is visible. `cargo-dist`
(`dist init`) can generate an equivalent workflow plus installers from
Cargo.toml metadata, and keeps them updated with the tool.
Migrate when maintaining the YAML by hand stops being instructive:
delete `.github/workflows/promotion.yml` and `install.sh`, run `dist init`,
and commit its output.

## Platform support

| Platform | Status |
| --- | --- |
| macOS (Apple Silicon + Intel) | universal binary |
| Linux x86_64 / aarch64 | static musl binaries, any distro (kill/timeout handling verified by CI since v0.1.1-beta) |
| Windows | not yet: the bash tool is Unix-only (process groups, `kill`) |

### MCP preview release evidence

| Target | Worker in the archive | Local evidence |
| --- | --- | --- |
| macOS arm64 | Monty 1.7.0, universal | Native on macOS 26.7.3. The installed ACP passed both smoke tests after a clean install and after upgrade from v0.54.0. |
| macOS x86_64 | Same universal worker | The ACP and worker slices passed the MCP smoke test under Rosetta after warmup. The first attempt advertised only `describe`. Native Intel remains unverified locally. |
| Linux x86_64 | Monty 1.7.0, static musl | Hash and ELF inspection only. Native install and upgrade are release checks. |
| Linux aarch64 | Monty 1.7.0, static musl | Hash and ELF inspection only. Native install and upgrade are release checks. |

The seven Rust tests that require Monty passed on macOS arm64 with the bundled
worker. The dependent join test also checked that a missing or wrong-version
worker leaves `describe` available but rejects `run`.

### Code-mode benchmark

Run the [benchmark](../crates/cupel-acp/examples/mcp_benchmark.py) against an
installed `cupel-acp` with its sibling Monty worker. It needs Python 3.12+ and
OpenSSL. The default uses scripted inference and needs no credentials:

```sh
python3 crates/cupel-acp/examples/mcp_benchmark.py --acp "$HOME/.cupel/bin/cupel-acp" \
	--rounds 3 --warm-runs 2 --output offline-benchmark.json
```

The eager baseline exposes all 50 tool schemas. The searchable baseline starts
with `search_tools` and adds matching schemas after a search. Code mode runs
through the installed ACP frontend and its real `mcp` tool. The inference relay
exposes only that tool and sends the same system and user prompts as the direct
baselines. All three call the same loopback tracker. Remote call counts include
`tools/call` requests, not catalog requests or searches.

Each cold sample starts a fresh client. Warm samples reuse that client with a
fresh conversation, so no task answers carry over. Time includes session setup,
catalog discovery, inference, and tool execution. Cold and warm refer to the
client, not to the provider's cache. The report records each sample and compares
the median of each phase. It reports lookup deltas separately from join deltas.

For live evidence, set `CUPEL_BENCHMARK_API_KEY` in the environment. Pass the
provider's HTTPS base URL and exact model ID. **`--live` can incur charges.**
By default the run has 12 conversations with at most eight model turns each.
Use a new report filename:

```sh
python3 crates/cupel-acp/examples/mcp_benchmark.py --acp "$HOME/.cupel/bin/cupel-acp" \
	--live --api-base https://api.openai.com/v1 --model "$BENCHMARK_MODEL" --output live-benchmark.json
```

The report sums the provider's `usage.prompt_tokens` for each conversation and
records cached input tokens separately when the provider reports them. These
are token counts, not prices. If usage is missing, the report leaves the count
unavailable. The join gate requires correct answers backed by both reads. Code
mode must use fewer turns and fewer provider-reported input tokens than both
baselines in both phases. Keep the report if the gate fails. Do not remove the
preview label until the live benchmark and release checks pass.

#### Recorded offline run

Native macOS arm64, three rounds and two warm conversations per round. Each
row has three cold and six warm samples. Wall time is the local median in
milliseconds. Scripted inference reports no input tokens and does not measure
provider latency or billing.

| Task | Mode | Correct | Turns, cold / warm | Remote calls, cold / warm | Provider input tokens | Wall ms, cold / warm |
| --- | --- | --- | --- | --- | --- | --- |
| Lookup | Eager | 9/9 | 2 / 2 | 1 / 1 | Not measured | 4.5 / 3.7 |
| Lookup | Searchable | 9/9 | 3 / 3 | 1 / 1 | Not measured | 4.2 / 3.8 |
| Lookup | Code | 9/9 | 3 / 3 | 1 / 1 | Not measured | 58.9 / 31.7 |
| Join | Eager | 9/9 | 3 / 3 | 2 / 2 | Not measured | 5.5 / 4.9 |
| Join | Searchable | 9/9 | 4 / 4 | 2 / 2 | Not measured | 5.0 / 4.5 |
| Join | Code | 9/9 | 3 / 3 | 2 / 2 | Not measured | 63.8 / 35.5 |

**Single lookup.** Code mode took one more scripted turn than eager direct
tools and matched searchable direct tools. It was slower than both in this
local run.

**Dependent join.** Code mode saved one scripted turn over searchable direct
tools and tied eager direct tools. Live provider evidence is still pending.
MCP remains in preview.

### Persistent MCP authentication

Ordinary installations use a named environment variable or an owner-only credential
file for [MCP authentication](../docs/mcp-run.md#authenticate-to-a-server).
These credentials are not isolated from other processes running as the same user.
The ordinary TUI can [confirm individual hosted MCP writes](../docs/mcp-run.md#use-all-tools-from-a-hosted-mcp).
The [protected Linux x86_64 installation](protected/README.md) isolates the credential store from
workspace processes. A [separate broker](../docs/mcp-run.md#run-a-separate-broker) supports unattended writes.

| Target | Isolation evidence |
| --- | --- |
| macOS arm64 | App Sandbox confined the test shell, but installed tools and an older sibling reached synthetic protected state. |
| macOS x86_64 | No native isolation run. |
| Linux x86_64, protected systemd installation | `check-protected.py` installs from the extracted archive and runs the TUI against a loopback MCP server. It checks cancel, approve, the returned issue link, workspace edits, shell jobs, hooks, undo, reload, and a sibling from v0.54.0. CI runs the fixture on a disposable Linux host. |
| Ordinary Linux x86_64 and aarch64 | Native tools run under the session owner's identity. |

Run `python3 packaging/probe-macos-workspace.py` on macOS with the Xcode
command-line tools. The probe uses synthetic files, a loopback listener, and a
test process. macOS may create an App Sandbox container for
`dev.cupel.workspace-probe` in your home directory.

On macOS 26.7.3 arm64, the ad hoc signed helper and its descendants edited and
tested a workspace file. They could not read the synthetic credential, write
the synthetic policy, connect to the listener, or read the test process's
command line. The unrestricted control could do all five. This checks the
worker, not the host identity across releases.

#### Installed macOS arm64 check

Run this opt-in check as a regular user with Python 3.12 or later. Supply the
candidate macOS archive and its checksum file, then the same files for a
known older Cupel release. Use archives you trust. The fixture installs both
archives into separate temporary homes and verifies the installed arm64 slices.

```sh
python3 -B packaging/probe-macos-installation.py \
	candidate/cupel-macos-universal.tar.gz candidate/sha256sums.txt \
	previous/cupel-macos-universal.tar.gz previous/sha256sums.txt
```

The fixture runs installed TUI, plain, and ACP sessions against loopback fake
inference with zero plugins. It checks a workspace edit with a fresh
observation, rejects reuse of the stale observation, and runs a workspace test
and a managed job. It checks `/undo` in TUI and plain mode. ACP has no undo
command. It repeats the TUI checks after an in-place `/hot-reload`. Native
tools, descendants, jobs, and a project hook try to access synthetic files
outside the workspace. A separate older Cupel runs while the reloaded TUI
session is still open. No real credentials or grants are used.

On macOS 26.7.3 arm64, the locally built candidate passed the workspace checks.
Native tools and hooks could still access the synthetic state, including after
reload. A sibling from the published v0.53.1 archive could read the live
session's synthetic credential and change its synthetic grant. The fixture
reported `UNSUPPORTED` and exited with code 1. A run that cannot complete the
fixture exits with code 2. A successful run does not change platform support.

Before enabling persistent authentication, verify the installed host and worker
on each target. Cover edits and tests, observation and undo, jobs, descendants,
and hooks. Repeat with no plugins, after reload, and with a sibling session from
an older install. Do not enable it if an existing unrestricted binary can reach
the credential store or change the host executable or policy.

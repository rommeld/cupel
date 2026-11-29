# Releasing and packaging cupel

Each release has three platform archives. Starting with the ACP packaging
release, each contains `cupel`, `cupel-acp`, `LICENSE`, `README.md`, and ACP client
examples under `examples/`. Archive names and the published `sha256sums.txt`
stay unchanged, so existing Cupel installers and `/update` remain compatible.

## Automatic releases

Before merging a PR from this repository's `develop` branch into `main`, post
one of these as a standalone comment in the PR conversation:

| PR comment | Version bump |
| --- | --- |
| `Changelog: added` | Minor (`0.53.0` → `0.54.0`) |
| `Changelog: fixed` | Patch (`0.53.0` → `0.53.1`) |
| `Changelog: refact` | Patch (`0.53.0` → `0.53.1`) |

The workflow reads comments from repository owners, members, and collaborators
that were last updated before or at merge time. `added` takes precedence if
both bump types are present. Without a matching comment, no release is created.
If a newer release already includes the merge, the workflow skips it.

The workflow bumps from the highest stable version tag (or the workspace
version if none exists). It commits `Cargo.toml`, `Cargo.lock`, and `CHANGELOG.md`
on top of the merge commit and pushes only the tag. Neither branch is changed.
If the run fails after pushing the tag, rerun it to reuse the same version.

The workflow builds both executables as macOS universal binaries and Linux musl
binaries. It publishes the archives and `sha256sums.txt` as a full GitHub
Release, not a prerelease. `install.sh` downloads the latest release:

```sh
curl -fsSL https://raw.githubusercontent.com/rommeld/cupel/main/install.sh | sh
```

Release publication is retryable: an interrupted draft resumes its uploads.
Release runs are serialized.

### Manual releases

You can still push a `v*` tag to trigger a release. Choose a version above the
latest release and prepare it in a checkout with full history and tags:

```sh
sh packaging/prepare-release.sh v0.54.1
```

If the previous version was tagged by CI, first copy its `CHANGELOG.md` into
the checkout (`git show v0.54.0:CHANGELOG.md > CHANGELOG.md`) and pass its tag
as the second argument to the script. Review, test, and commit the metadata,
then run `git tag v0.54.1 && git push origin v0.54.1`. Release builds verify
that the tag matches the committed workspace version and changelog section.

Re-running a release uses the workflow definition from the original run.

Both executables go into `${CUPEL_INSTALL_DIR:-${CUPEL_HOME:-$HOME/.cupel}/bin}`.
The installer preserves compatibility with older `cupel`-only archives and
warns that ACP needs a newer release. Re-running it updates both executables;
the TUI's `/update` still updates only `cupel`.

### Artifact verification

Before upload, every release runner verifies the actual archive's checksum,
both executable files and their `--help`, installation into a clean default and
custom home/bin directory without Rust, and an ACP initialize/session/prompt
exchange using loopback fake inference. macOS also checks both universal slices.
All three build/run checks must pass before the release can be published.

To repeat the checks locally on a matching host (Python 3.12+, no Python packages):

```sh
python3 -m unittest discover -s packaging -p 'test_*.py' -v
python3 packaging/check-release.py /path/to/cupel-<platform>.tar.gz /path/to/sha256sums.txt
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
delete `release.yml` + `install.sh`, run `dist init`, commit its output.

## Platform support

| Platform | Status |
| --- | --- |
| macOS (Apple Silicon + Intel) | universal binary |
| Linux x86_64 / aarch64 | static musl binaries, any distro (kill/timeout handling verified by CI since v0.1.1-beta) |
| Windows | not yet: the bash tool is Unix-only (process groups, `kill`) |

### Persistent MCP authentication

No release target supports persistent MCP authentication. TUI, plain mode, and ACP
classify the installation as unsupported before they load the MCP selection. A
selected server that requires authentication gets a diagnostic and no request.
Anonymous discovery and the existing native tools, jobs, and hooks are unchanged.
Cupel does not save MCP credentials in this mode.

| Target | Isolation evidence |
| --- | --- |
| macOS arm64 | App Sandbox confined the test shell, but installed tools and an older sibling reached synthetic protected state. |
| macOS x86_64 | No native isolation run. |
| Linux x86_64 and aarch64 | No native isolation run or protected workspace executor. |

Disposable Keychain migration passed on macOS arm64. Keychain access in the
signed release client and credential storage on native Linux remain unverified.

Run `python3 packaging/probe-macos-workspace.py` on macOS with the Xcode
command-line tools. The probe uses synthetic files, a loopback listener, and a
test process. macOS may create an App Sandbox container for
`dev.cupel.workspace-probe` in your home directory.

On macOS 26.7.3 arm64, the ad hoc signed helper and its descendants edited and
tested a workspace file. They could not read the synthetic credential, write
the synthetic policy, connect to the listener, or read the test process's
command line. The unrestricted control could do all five. This checks the
worker, not the host identity or Keychain access across releases.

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

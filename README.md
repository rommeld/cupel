# Cupel

Cupel is a terminal coding agent. It can search your project, edit files, and run
shell commands with your account's permissions.

[Official documentation](https://cupel.si/documentation/) · [Release notes](https://github.com/rommeld/cupel/releases) · [Contributing](https://github.com/rommeld/cupel/blob/main/CONTRIBUTING.md)

## Install Cupel

On macOS or Linux, this downloads and runs the [installer from main](https://github.com/rommeld/cupel/blob/main/install.sh)
to install the latest release. To pin a revision instead, [build from source](https://cupel.si/documentation/#build-from-source).

```sh
	(
	  installer=$(mktemp "${TMPDIR:-/tmp}/cupel.XXXXXXXX") || exit 1
	  trap 'rm -f "$installer"' EXIT
	  curl -fsSL --proto '=https' -o "$installer" https://raw.githubusercontent.com/rommeld/cupel/main/install.sh &&
	    test -s "$installer" && sh "$installer"
	)
```

From a Cupel checkout, you can run `sh install.sh` instead. The installer puts
`cupel`, `cupel-acp`, and the Monty worker in `~/.cupel/bin` by default.
Add that directory to your `PATH` and check the installation:

```sh
	export PATH="${CUPEL_INSTALL_DIR:-${CUPEL_HOME:-$HOME/.cupel}/bin}:$PATH"
	cupel --help
```

For new terminals, add the `export` line to your shell startup file.

## Build from source

Use the Rust toolchain in `rust-toolchain.toml` and Python 3.11 or later with
`pip`. On macOS, install the Xcode Command Line Tools for `lipo`.

Run the installer from the checkout. `cargo install` alone omits the Monty
worker that Cupel's default `code` tool requires.

```sh
	sh install.sh --from-source
```

Next, [connect a model and run your first task](https://cupel.si/documentation/#providers).

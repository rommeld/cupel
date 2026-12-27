#!/bin/sh
# cupel installer downloads the latest release binaries for this platform.
#
# Run sh install.sh for the latest release, or sh install.sh --from-source
# from a checkout to build both frontends and include the pinned Monty worker.
#
# Releases require no Rust toolchain. Everything lives in one home directory
# (cargo style), so backup and uninstall are a single path,
#
#   ~/.cupel/
#   ├── bin/cupel      the binary (this dir goes on PATH)
#   ├── bin/cupel-monty-<version>  the pinned worker for the code tool
#   ├── bin/          also contains the ACP frontend for editor and agent clients
#   ├── bin/          also contains the installer marker used by cupel's /update
#   ├── AGENTS.md      global context, loaded into every session (optional)
#   ├── prompts/*.md   global /command prompt templates
#   └── memory/        reserved for the future memory feature
#
# Override the home with CUPEL_HOME, or just the binary location with
# CUPEL_INSTALL_DIR. Runs in POSIX sh with lockf on macOS or flock on Linux.
#
# Nice side effect on macOS, curl downloads don't get the Gatekeeper
# quarantine attribute, so the unsigned binary runs without any
# "unidentified developer" ceremony (browser downloads do get quarantined).

set -eu

restore_bundle() {
    [ -d "$pending" ] || return 0
    for record in "$pending"/*; do
        [ -d "$record" ] || continue
        [ ! -e "$record/replacement" ] || continue
        name=$(cat "$record/name") || return 1
        case "$name" in '' | . | .. | */*) return 1 ;; esac
        destination="$directory/$name"
        [ ! -d "$destination" ] || return 1
        if [ -e "$record/original" ] || [ -L "$record/original" ]; then
            mv -f "$record/original" "$destination" || return 1
        elif [ -f "$record/absent" ]; then
            rm -f "$destination" || return 1
        fi
    done
    mv "$pending" "$stage/recovered"
}

prepare_member() {
    record="$stage/transaction/$1"
    source=$2
    name=$3
    destination="$directory/$name"
    if [ ! -f "$source" ] || [ -L "$source" ] || [ -d "$destination" ] ||
        { [ -e "$destination" ] && [ ! -f "$destination" ] && [ ! -L "$destination" ]; }; then
        echo "error: cannot install $(basename "$source") to $destination" >&2
        return 1
    fi
    mkdir "$record"
    printf '%s' "$name" > "$record/name"
    if [ -e "$destination" ] || [ -L "$destination" ]; then
        cp -pP "$destination" "$record/original"
    else
        touch "$record/absent"
    fi
    chmod 755 "$source"
    mv "$source" "$record/replacement"
}

validate_bundle() {
    bundle="$stage/archive"
    manifest="$bundle/cupel-bundle"
    worker=''
    if [ ! -e "$manifest" ] && [ ! -L "$manifest" ]; then
        set -- "$bundle"/cupel-monty-*
        if [ -e "$1" ] || [ -L "$1" ] ||
            [ -e "$bundle/LICENSE-monty" ] || [ -L "$bundle/LICENSE-monty" ]; then
            echo 'error: Monty bundle is missing the cupel-bundle declaration' >&2
            return 1
        fi
        return 0
    fi

    if [ ! -f "$manifest" ] || [ -L "$manifest" ] ||
        ! version=$(LC_ALL=C awk '
            NR == 1 && /^v1 [0-9]+\.[0-9]+\.[0-9]+$/ { print substr($0, 4); next }
            { exit 1 }
            END { if (NR != 1) exit 1 }
        ' "$manifest"); then
        echo 'error: unsupported or invalid Cupel bundle declaration' >&2
        return 1
    fi
    worker="cupel-monty-$version"
    for member in cupel cupel-acp "$worker"; do
        if [ ! -f "$bundle/$member" ] || [ -L "$bundle/$member" ] || [ ! -x "$bundle/$member" ]; then
            echo "error: Cupel bundle is missing executable $member" >&2
            return 1
        fi
    done
    if [ ! -f "$bundle/LICENSE-monty" ] || [ -L "$bundle/LICENSE-monty" ]; then
        echo 'error: Cupel bundle is missing LICENSE-monty' >&2
        return 1
    fi

    tar -tzf "$archive" > "$stage/members" || return 1
    if ! awk -v worker="$worker" '
        { sub(/^(\.\/)+/, "") }
        /^cupel-monty-/ && $0 != worker { extra = 1 }
        $0 == worker || $0 == "cupel" || $0 == "cupel-acp" ||
            $0 == "cupel-bundle" || $0 == "LICENSE-monty" { ++seen[$0] }
        END {
            for (name in seen) {
                if (seen[name] != 1) exit 1
                ++count
            }
            if (extra || count != 5) exit 1
        }
    ' "$stage/members"; then
        echo "error: Cupel bundle must contain exactly one declared worker ($worker) and one of each required member" >&2
        return 1
    fi
    if ! reported=$(env -i "$bundle/$worker" --version) || [ "$reported" != "monty-runtime $version" ]; then
        echo "error: Cupel bundle worker did not report the declared version $version" >&2
        return 1
    fi
}

install_archive() (
    archive=$1
    binary=$2
    directory=$(dirname "$binary")
    mkdir -p "$directory"
    exec 9>> "$directory/.cupel-install.lock"
    case "$(uname -s)" in
        Darwin) lockf 9 ;;
        Linux)
            if ! command -v flock >/dev/null 2>&1; then
                echo 'error: install requires flock on Linux' >&2
                exit 1
            fi
            flock -x 9
            ;;
        *) echo 'error: no bundle lock for this platform' >&2; exit 1 ;;
    esac

    stage="$directory/.cupel-install-stage"
    pending="$directory/.cupel-install-pending"
    rm -rf "$stage"
    mkdir -m 700 "$stage"
    trap 'status=$?; trap - EXIT; trap "" HUP INT TERM;
        if ! restore_bundle; then
            echo "error: could not roll back the bundle in $directory; repair access and retry installation" >&2
            status=1
        fi
        rm -rf "$stage" || :; exit "$status"' EXIT
    trap 'exit 1' HUP INT TERM
    if ! restore_bundle; then
        echo "error: could not recover the interrupted bundle replacement in $directory" >&2
        exit 1
    fi
    rm -rf "$stage/recovered"
    mkdir "$stage/archive" "$stage/transaction"
    tar -xzf "$archive" -C "$stage/archive"
    validate_bundle

    prepare_member cupel "$bundle/cupel" "$(basename "$binary")"
    acp="$bundle/cupel-acp"
    if [ -e "$acp" ] || [ -L "$acp" ]; then
        prepare_member acp "$acp" cupel-acp
    else
        echo 'warning: this release predates cupel-acp packaging' >&2
    fi

    if [ -n "$worker" ]; then
        prepare_member worker "$bundle/$worker" "$worker"
    fi

    mv "$stage/transaction" "$pending"
    for slot in worker acp cupel; do
        record="$pending/$slot"
        [ -d "$record" ] || continue
        name=$(cat "$record/name")
        mv -f "$record/replacement" "$directory/$name"
    done
    mv "$pending" "$stage/committed"
)

if [ "$#" -eq 3 ] && [ "$1" = --install-verified-archive ]; then
    install_archive "$2" "$3"
    exit
fi

if [ "$#" -gt 1 ] || { [ "$#" -eq 1 ] && [ "$1" != --from-source ]; }; then
    echo 'usage: sh install.sh [--from-source]' >&2
    exit 1
fi

REPO="rommeld/cupel"
CUPEL_HOME="${CUPEL_HOME:-$HOME/.cupel}"
INSTALL_DIR="${CUPEL_INSTALL_DIR:-$CUPEL_HOME/bin}"

# Pick the release asset for this platform
os="$(uname -s)"
arch="$(uname -m)"
case "$os" in
    Darwin)
        # One universal binary covers Apple Silicon and Intel.
        asset="cupel-macos-universal"
        ;;
    Linux)
        case "$arch" in
            x86_64) asset="cupel-linux-x86_64" ;;
            aarch64 | arm64) asset="cupel-linux-aarch64" ;;
            *)
                echo "error: unsupported Linux architecture: $arch" >&2
                exit 1
                ;;
        esac
        ;;
    *)
        echo "error: unsupported platform: $os (Windows is not supported yet)" >&2
        exit 1
        ;;
esac

build_archive() (
    CDPATH='' cd "$(dirname "$0")"
    checkout=$(pwd)
    if [ ! -f packaging/mcp_worker.py ] || [ ! -f Cargo.lock ]; then
        echo 'error: --from-source requires a Cupel checkout' >&2
        exit 1
    fi
    mkdir "$tmp/bin"
    worker=$(cd "$tmp/bin" && python3 "$checkout/packaging/mcp_worker.py" "$asset")
    cargo install --locked --root "$tmp" --path crates/cupel-tui
    cargo install --locked --root "$tmp" --path crates/cupel-acp
    tar -czf "$tmp/$asset.tar.gz" -C "$tmp/bin" cupel-bundle cupel cupel-acp "$worker" LICENSE-monty
)

download_archive() {
    url="https://github.com/$REPO/releases/latest/download/$asset.tar.gz"
    echo "downloading $url"
    curl -fsSL "$url" -o "$tmp/$asset.tar.gz"

    if command -v sha256sum >/dev/null 2>&1; then
        actual="$(sha256sum "$tmp/$asset.tar.gz")"
    elif command -v shasum >/dev/null 2>&1; then
        actual="$(shasum -a 256 "$tmp/$asset.tar.gz")"
    else
        echo 'error: install requires sha256sum or shasum to verify the release' >&2
        exit 1
    fi
    actual=${actual%% *}
    curl -fsSL "https://github.com/$REPO/releases/latest/download/sha256sums.txt" \
        -o "$tmp/sha256sums.txt"
    if ! expected=$(LC_ALL=C awk -v file="$asset.tar.gz" '
        { sub(/\r$/, ""); offset = length($0) - length(file) - 1 }
        offset > 0 && (substr($0, offset) == "  " file || substr($0, offset) == " *" file) {
            count++
            digest = substr($0, 1, offset - 1)
        }
        END {
            if (count != 1 || length(digest) != 64 || digest !~ /^[[:xdigit:]]+$/) exit 1
            print tolower(digest)
        }
    ' "$tmp/sha256sums.txt"); then
        echo "error: expected one valid SHA-256 checksum for $asset.tar.gz" >&2
        exit 1
    fi
    if [ "$expected" != "$actual" ]; then
        echo "error: checksum mismatch for $asset.tar.gz" >&2
        exit 1
    fi
}

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
tmp=$(cd "$tmp" && pwd)
if [ "${1:-}" = --from-source ]; then
    build_archive
else
    download_archive
fi
install_archive "$tmp/$asset.tar.gz" "$INSTALL_DIR/cupel"
echo "cupel's install.sh put the cupel binary here; /update may replace it" \
    > "$INSTALL_DIR/.cupel-installer"

# Scaffold the config side of the home without overwriting existing directories.
mkdir -p "$CUPEL_HOME/prompts"
echo "installed cupel to $INSTALL_DIR/cupel"
echo "cupel home: $CUPEL_HOME (global AGENTS.md and prompts/*.md live here)"

# Releases before the beta of v0.1.4 installed to ~/.local/bin, a stale binary
# there would shadow or be shadowed depending on PATH order.
if [ "$INSTALL_DIR" != "$HOME/.local/bin" ] && [ -x "$HOME/.local/bin/cupel" ]; then
    echo "warning: an older cupel install exists at ~/.local/bin/cupel - consider removing it" >&2
fi

# Make `cupel` work as a bare command
case ":$PATH:" in
    *":$INSTALL_DIR:"*)
        echo "run 'cupel' to get started"
        ;;
    *)
        echo ""
        echo "note: $INSTALL_DIR is not on your PATH. Add it with:"
        echo ""
        echo "  echo 'export PATH=\"$INSTALL_DIR:\$PATH\"' >> ~/.$(basename "${SHELL:-sh}")rc"
        echo ""
        echo "then restart your shell and run 'cupel'."
        ;;
esac

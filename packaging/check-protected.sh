#!/bin/sh
set -eu
venv=$(mktemp -d)
trap 'rm -rf "$venv"' EXIT
python3 -m venv "$venv"
"$venv/bin/python" -m pip --isolated install --require-hashes --only-binary=:all: --no-deps \
    -r .github/requirements/terminal-probe.txt
sudo "$venv/bin/python" packaging/check-protected.py "$@"

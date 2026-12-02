#!/bin/sh
set -eu
export PATH=/usr/sbin:/usr/bin:/sbin:/bin
test "$(uname -sm)" = 'Linux x86_64' && test "$(id -u)" = 0 || {
    echo 'requires root on a Linux x86_64 systemd host' >&2; exit 1;
}
bundle=$(realpath "${1:?pass the directory containing the verified release binaries}")
units=$(dirname "$(realpath "$0")")
test -x "$bundle/cupel"
prefix=/usr/lib/cupel-protected
for account in cupel-control cupel-workspace; do
    if getent passwd "$account" || getent group "$account" || test -e "/var/lib/$account"; then
        echo "refusing to reuse $account or its home" >&2; exit 1
    fi
done
for path in "$prefix" /etc/systemd/system/cupel-workspace.socket /etc/systemd/system/cupel-workspace@.service /run/cupel-workspace.sock; do
    if test -e "$path" || test -L "$path"; then echo "already exists: $path" >&2; exit 1; fi
done
for account in cupel-control cupel-workspace; do
    useradd --system --user-group --home-dir "/var/lib/$account" --no-create-home --shell /usr/sbin/nologin "$account"
    install -d -m 0700 -o "$account" -g "$account" "/var/lib/$account"
done
install -d -m 0755 "$prefix/bin" "$prefix/project"
install -m 0755 "$bundle/cupel" "$prefix/bin/"
for worker in "$bundle"/cupel-monty-*; do
    if test -f "$worker"; then install -m 0755 "$worker" "$prefix/bin/"; fi
done
install -m 0755 "$units/start" "$prefix/start"
install -m 0644 "$units"/cupel-workspace.socket "$units"/cupel-workspace@.service /etc/systemd/system/
systemctl daemon-reload
systemctl enable --now cupel-workspace.socket

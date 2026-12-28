"""Publish the downloaded site artifact using only the SFTP subsystem."""

from contextlib import contextmanager
import os
from pathlib import Path
import re
import secrets
import subprocess
import tempfile


def destination(target, port):
    login, _, root = target.partition(":")
    if not re.fullmatch(r"[a-zA-Z0-9_][a-zA-Z0-9_.-]*@[a-zA-Z0-9][a-zA-Z0-9.-]*", login):
        raise ValueError("Expected WEBSITE_TARGET in user@host:/public_html/ form")
    if not re.fullmatch(r"/public_html/(?:[a-zA-Z0-9_][a-zA-Z0-9_.-]*/)*", root):
        raise ValueError("Expected /public_html/ or a subdirectory with a trailing slash")
    if not re.fullmatch(r"[1-9][0-9]{0,4}", port) or int(port) > 65535:
        raise ValueError("Invalid WEBSITE_SSH_PORT")
    return login, root


def batch(site, root):
    if site.is_symlink() or not (site / "index.html").is_file():
        raise ValueError("Missing or invalid website artifact")
    commands = [f"cd {root}"]
    files = []
    for path in sorted(site.rglob("*")):
        relative = path.relative_to(site)
        if path.is_symlink() or not re.fullmatch(r"[a-zA-Z0-9_][a-zA-Z0-9_.-]*", path.name):
            raise ValueError(f"Unsafe SFTP path: {relative!r}")
        if path.is_dir():
            commands.append(f"-mkdir {relative}")
        elif path.is_file():
            files.append(relative)
        else:
            raise ValueError(f"Unsupported website file: {relative!r}")

    # Stage every file alongside its destination before switching any live page.
    suffix = ".cupel-upload-" + secrets.token_hex(8)
    files.sort(key=lambda path: (path == Path("index.html"), path.suffix == ".html"))
    for path in files:
        commands.extend([f"put {path} {path}{suffix}", f"chmod 644 {path}{suffix}"])
    commands.extend(f"rename {path}{suffix} {path}" for path in files)
    return "\n".join(commands) + "\n"


@contextmanager
def connection():
    port = os.environ.get("WEBSITE_SSH_PORT", "22")
    login, root = destination(os.environ["WEBSITE_TARGET"], port)
    with tempfile.TemporaryDirectory() as directory:
        key = Path(directory) / "id"
        hosts = Path(directory) / "known_hosts"
        for path, name in [(key, "WEBSITE_SSH_KEY"), (hosts, "WEBSITE_KNOWN_HOSTS")]:
            value = os.environ.pop(name).strip()
            if not value:
                raise ValueError(f"Missing {name}")
            path.touch(mode=0o600)
            path.write_text(value + "\n")
        client = [
            "sftp", "-F", "/dev/null", "-b", "-", "-P", port,
            "-i", str(key), "-oBatchMode=yes", "-oIdentitiesOnly=yes", "-oIdentityAgent=none",
            "-oPreferredAuthentications=publickey", "-oStrictHostKeyChecking=yes",
            "-oGlobalKnownHostsFile=/dev/null", f"-oUserKnownHostsFile={hosts}",
            "-oConnectTimeout=20", login,
        ]

        def run(site, commands):
            subprocess.run(client, cwd=site, input=commands, text=True, check=True)

        yield run, root


def publish(site):
    with connection() as (run, root):
        run(site, batch(site, root))


if __name__ == "__main__":
    publish(Path("website"))

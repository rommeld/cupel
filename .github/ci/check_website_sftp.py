"""Rehearse a full website upload in a new directory outside the web root."""

from pathlib import Path
import secrets
import subprocess
import sys
import tempfile

import website_sftp


def tree(root):
    return sorted(path.relative_to(root) for path in root.rglob("*"))


def exercise(site, run, parent):
    remote = parent / ("cupel-si-check-" + secrets.token_hex(16))
    commands = website_sftp.batch(site, remote)
    paths = tree(site)
    files = [path for path in paths if (site / path).is_file()]
    with tempfile.TemporaryDirectory() as directory:
        work = Path(directory)
        (work / "previous").write_bytes(b"previous")
        uploaded = False
        run(work, f"mkdir {remote}\n")
        try:
            run(work, f"put previous {remote}/index.html\n")
            run(site, commands)
            uploaded = True
            run(work, f"get -R {remote} received\n")
            received = work / "received"
            if tree(received) != paths:
                raise RuntimeError("Downloaded site tree differs from the artifact")
            for path in files:
                if (received / path).read_bytes() != (site / path).read_bytes():
                    raise RuntimeError(f"Downloaded file differs from the artifact: {path}")
        finally:
            cleanup = []
            for path in reversed(paths):
                if (site / path).is_dir():
                    cleanup.append(f"-rmdir {remote}/{path}")
                else:
                    if not uploaded:
                        cleanup.append(f"-rm {remote}/{path}.cupel-upload-*")
                    cleanup.append(f"-rm {remote}/{path}")
            cleanup.append(f"rmdir {remote}")
            run(work, "\n".join(cleanup) + "\n")
    return len(files)


def check(site):
    with website_sftp.connection() as (run, _):
        return exercise(site, run, Path("/"))


def check_local(site):
    server = "/usr/libexec/sftp-server" if sys.platform == "darwin" else "/usr/lib/openssh/sftp-server"

    def run(cwd, commands):
        subprocess.run(["sftp", "-D", server, "-b", "-"], cwd=cwd, input=commands, text=True, check=True)

    with tempfile.TemporaryDirectory() as parent:
        return exercise(site, run, Path(parent))


if __name__ == "__main__":
    if sys.argv[1:] == ["--local"]:
        count = check_local(Path("website"))
    elif len(sys.argv) == 1:
        count = check(Path("website"))
    else:
        raise SystemExit("usage: check_website_sftp.py [--local]")
    print(f"Verified all {count} website files byte for byte and removed the temporary directory.")

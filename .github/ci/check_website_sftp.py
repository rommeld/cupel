"""Exercise the release uploader in a new directory outside the web root."""

from pathlib import Path
import secrets
import tempfile

import website_sftp


def check():
    remote = "/cupel-si-check-" + secrets.token_hex(16)
    with tempfile.TemporaryDirectory() as directory, website_sftp.connection() as (run, _):
        site = Path(directory)
        expected = secrets.token_bytes(64)
        (site / "index.html").write_bytes(expected)
        commands = website_sftp.batch(site, remote)
        (site / "old").write_bytes(b"previous")
        cleanup = f"-rm {remote}/index.html.cupel-upload-*\n-rm {remote}/index.html\n"
        run(site, f"mkdir {remote}\n")
        try:
            run(site, f"put old {remote}/index.html\n" + commands + "get index.html received\n")
            cleanup = f"rm {remote}/index.html\n"
            if (site / "received").read_bytes() != expected:
                raise RuntimeError("The downloaded file differs from the uploaded file")
        finally:
            run(site, cleanup + f"rmdir {remote}\n")


if __name__ == "__main__":
    check()
    print("SFTP upload, replacement, readback and cleanup passed.")

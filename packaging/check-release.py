"""Check a native release archive with offline clean-install and upgrade fixtures.

Usage: python3 packaging/check-release.py <archive> <checksums> <previous-archive> <previous-checksums>
Requires Python 3.12+ for safe tar extraction and OpenSSL for fixture certificates.
"""

import argparse
import hashlib
import os
from pathlib import Path
import platform
import shlex
import subprocess
import sys
import tarfile
import tempfile

import mcp_worker


FRONTENDS = ("cupel", "cupel-acp")


def verify_archive(archive, checksums, destination, *, require_worker=True):
    suffixes = (f"  {archive.name}", f" *{archive.name}")
    expected = []
    for line in checksums.read_bytes().decode("utf-8", errors="replace").split("\n"):
        line = line.removesuffix("\r")
        for suffix in suffixes:
            if line.endswith(suffix):
                expected.append(line.removesuffix(suffix).lower())
    actual = hashlib.sha256(archive.read_bytes()).hexdigest()
    if expected != [actual]:
        raise ValueError(f"missing, duplicate, or incorrect checksum for {archive.name}")
    executables = FRONTENDS + ((mcp_worker.worker_name(),) if require_worker else ())
    with tarfile.open(archive) as package:
        if require_worker:
            required = (*executables, mcp_worker.MANIFEST, mcp_worker.LICENSE)
            names = [entry.name.removeprefix("./") for entry in package.getmembers()]
            if any(names.count(name) > 1 for name in required):
                raise ValueError("archive lists a required bundle member more than once")
        package.extractall(destination, filter="data")
    for name in executables:
        binary = destination / name
        if not binary.is_file() or binary.is_symlink() or not os.access(binary, os.X_OK):
            raise ValueError(f"archive has no executable {name}")
    if require_worker:
        workers = [path.name for path in destination.glob("cupel-monty-*")]
        if workers != [mcp_worker.worker_name()]:
            raise ValueError("archive must contain exactly the pinned Monty worker")
        for name in (mcp_worker.MANIFEST, mcp_worker.LICENSE):
            member = destination / name
            if not member.is_file() or member.is_symlink():
                raise ValueError(f"archive has no regular {name}")
        if (destination / mcp_worker.MANIFEST).read_bytes() != mcp_worker.manifest(mcp_worker.version()):
            raise ValueError("bundle declaration does not match the Monty pin in Cargo.lock")


def install(archive, checksums, root, *, custom_directory=False):
    """Replace only curl, serving the actual archive/checksums without network."""
    tools = root / "tools"
    tools.mkdir(parents=True, exist_ok=True)
    curl = tools / "curl"
    curl.write_text(f'''#!/bin/sh
set -eu
while [ "$#" -gt 0 ]; do
    case "$1" in
        -o) output=$2; shift ;;
        https://*) url=$1 ;;
    esac
    shift
done
case "$url" in
    */{shlex.quote(archive.name)}) cp {shlex.quote(str(archive))} "$output" ;;
    */sha256sums.txt) cp {shlex.quote(str(checksums))} "$output" ;;
    *) echo "unexpected download: $url" >&2; exit 1 ;;
esac
''')
    curl.chmod(0o755)
    home = root / "home"
    home.mkdir(exist_ok=True)
    env = {"PATH": f"{tools}{os.pathsep}{os.defpath}", "HOME": str(home), "SHELL": "/bin/sh"}
    cupel_home = home / ".cupel"
    install_dir = cupel_home / "bin"
    if custom_directory:
        cupel_home = root / "custom-home"
        install_dir = root / "custom-bin"
        env.update(CUPEL_HOME=str(cupel_home), CUPEL_INSTALL_DIR=str(install_dir))
    result = subprocess.run(
        ["sh", str(Path(__file__).resolve().parents[1] / "install.sh")],
        env=env, text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=30,
    )
    return result, install_dir, cupel_home


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    for argument in ("archive", "checksums", "previous_archive", "previous_checksums"):
        parser.add_argument(argument, type=lambda path: Path(path).resolve())
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="cupel-release-") as directory:
        root = Path(directory)
        extracted = root / "archive"
        previous = root / "previous-archive"
        verify_archive(args.archive, args.checksums, extracted)
        verify_archive(args.previous_archive, args.previous_checksums, previous, require_worker=False)
        worker = mcp_worker.worker_name()
        for upgrade in (False, True):
            phase = "upgrade" if upgrade else "clean install"
            print(f"Checking {phase} on {platform.system()} {platform.machine()}", flush=True)
            installation = root / phase
            if upgrade:
                result, install_dir, cupel_home = install(
                    args.previous_archive, args.previous_checksums, installation, custom_directory=True,
                )
                assert result.returncode == 0, result.stdout
                for name in FRONTENDS:
                    assert (install_dir / name).read_bytes() == (previous / name).read_bytes(), name
                assert not (install_dir / worker).exists(), "upgrade fixture must predate the worker"
                (install_dir / "cupel-monty-0.0.0").write_text("old worker")
                (cupel_home / "settings.json").write_text('{"fixture":true}')
            result, install_dir, cupel_home = install(
                args.archive, args.checksums, installation, custom_directory=upgrade,
            )
            if result.returncode:
                raise RuntimeError(result.stdout)
            assert (install_dir / ".cupel-installer").is_file()
            assert (cupel_home / "prompts").is_dir()
            if upgrade:
                assert (install_dir / "cupel-monty-0.0.0").read_text() == "old worker"
                assert (cupel_home / "settings.json").read_text() == '{"fixture":true}'
            for name in (*FRONTENDS, worker):
                binary = install_dir / name
                assert binary.read_bytes() == (extracted / name).read_bytes(), name
                flag = "--version" if name == worker else "--help"
                env = {"PATH": os.defpath, "HOME": str(cupel_home.parent), "CUPEL_HOME": str(cupel_home)}
                result = subprocess.run(
                    [str(binary), flag], text=True, stdout=subprocess.PIPE,
                    stderr=subprocess.STDOUT, timeout=15, env=env,
                )
                assert result.returncode == 0, result.stdout
                if name == worker:
                    assert result.stdout.strip() == f"monty-runtime {mcp_worker.version()}", result.stdout
                    subprocess.run([str(binary), "-c", "assert sum([20, 22]) == 42"],
                                   check=True, timeout=15, env=env)
                else:
                    assert f"usage: {name}" in result.stdout, result.stdout
            subprocess.run(
                [sys.executable, str(extracted / "examples/stdio_smoke.py"), str(install_dir / "cupel-acp")],
                check=True, timeout=45,
            )
            subprocess.run(
                [sys.executable, str(extracted / "examples/mcp_smoke.py"),
                 str(install_dir / "cupel-acp"), str(install_dir / worker)],
                check=True, timeout=120,
            )
            if not upgrade:
                subprocess.run(
                    [sys.executable, str(extracted / "examples/mcp_benchmark.py"),
                     "--acp", str(install_dir / "cupel-acp"), "--output", str(root / "offline-benchmark.json")],
                    check=True, timeout=90,
                )
        print(f"PASS: {args.archive.name}: clean install, upgrade, ACP with and without MCP")


if __name__ == "__main__":
    main()

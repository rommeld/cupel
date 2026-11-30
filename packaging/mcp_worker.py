"""Extract the hash-pinned Monty runtime for a Cupel release target."""

import argparse
from pathlib import Path
import subprocess
import sys
import tempfile
import tomllib
import zipfile


ROOT = Path(__file__).resolve().parents[1]
PLATFORMS = {
    "cupel-macos-universal": ("macosx_11_0_arm64", "macosx_10_12_x86_64"),
    "cupel-linux-x86_64": ("musllinux_1_1_x86_64",),
    "cupel-linux-aarch64": ("musllinux_1_1_aarch64",),
}
LICENSE = "LICENSE-monty"
MANIFEST = "cupel-bundle"


def version():
    with (ROOT / "Cargo.lock").open("rb") as lock:
        version, = (entry["version"] for entry in tomllib.load(lock)["package"]
                    if entry["name"] == "monty-types")
    return version


def worker_name():
    return f"cupel-monty-{version()}"


def manifest(worker_version):
    return f"v1 {worker_version}\n".encode("ascii")


def bundle(artifact, output):
    release = version()
    wheel_base = f"pydantic_monty_runtime-{release}"
    worker = output / worker_name()
    with tempfile.TemporaryDirectory(prefix="cupel-monty-") as temp:
        temp = Path(temp)
        slices = []
        for platform in PLATFORMS[artifact]:
            subprocess.run([
                sys.executable, "-m", "pip", "--isolated", "--disable-pip-version-check", "download",
                "--require-hashes", "--only-binary=:all:", "--no-deps", "--platform", platform,
                "--index-url", "https://pypi.org/simple", "--dest", str(temp),
                "-r", str(ROOT / ".github/requirements/mcp-worker.txt"),
            ], check=True, stdout=sys.stderr)
            path = temp / platform
            with zipfile.ZipFile(temp / f"{wheel_base}-py3-none-{platform}.whl") as wheel:
                path.write_bytes(wheel.read(f"{wheel_base}.data/scripts/monty"))
                license_text = wheel.read(f"{wheel_base}.dist-info/licenses/LICENSE")
            if slices and license_text != (output / LICENSE).read_bytes():
                raise ValueError("Monty wheels have different licenses")
            (output / LICENSE).write_bytes(license_text)
            slices.append(path)
        if len(slices) == 1:
            worker.write_bytes(slices[0].read_bytes())
        else:
            subprocess.run(["lipo", "-create", *slices, "-output", worker], check=True)
            for arch in ("arm64", "x86_64"):
                subprocess.run(["lipo", worker, "-verify_arch", arch], check=True)
        worker.chmod(0o755)
    (output / MANIFEST).write_bytes(manifest(release))
    return worker.name


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("artifact", choices=PLATFORMS)
    print(bundle(parser.parse_args().artifact, Path.cwd()))


if __name__ == "__main__":
    main()

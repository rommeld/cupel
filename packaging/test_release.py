"""Offline regression tests for release validation and installer compatibility."""

import hashlib
import importlib.util
import io
import os
from pathlib import Path
import platform
import select
import shlex
import shutil
import signal
import subprocess
import tarfile
import tempfile
import unittest

import mcp_worker

SPEC = importlib.util.spec_from_file_location("check_release", Path(__file__).with_name("check-release.py"))
release = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(release)
INSTALLER = Path(__file__).resolve().parents[1] / "install.sh"


class ReleaseTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory(prefix="cupel-packaging-test-")
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)
        if platform.system() == "Darwin":
            asset = "cupel-macos-universal"
        else:
            arch = "aarch64" if platform.machine() in ("arm64", "aarch64") else "x86_64"
            asset = f"cupel-linux-{arch}"
        self.archive = self.root / f"{asset}.tar.gz"
        self.sums = self.root / "sha256sums.txt"

    def package(self, *, acp=True, executable=True, worker=True, label="usage",
                version=None, workers=None, reported_version=None, manifest=True):
        version = version or mcp_worker.version()
        workers = workers if workers is not None else ((version,) if worker else ())
        with tarfile.open(self.archive, "w:gz") as archive:
            names = ["cupel"]
            if acp:
                names.append("cupel-acp")
            if manifest:
                names += ["cupel-bundle", mcp_worker.LICENSE]
            names += [f"cupel-monty-{worker}" for worker in workers]
            for name in names:
                if name == "cupel-bundle":
                    contents = f"v1 {version}\n".encode()
                elif name.startswith("cupel-monty-"):
                    runtime = reported_version or name.removeprefix("cupel-monty-")
                    contents = f"#!/bin/sh\necho 'monty-runtime {runtime}'\n# {label}: {name}\n".encode()
                else:
                    contents = f"#!/bin/sh\necho '{label}: {name}'\n".encode()
                member = tarfile.TarInfo(name)
                member.size = len(contents)
                member.mode = 0o755 if executable and name != "cupel-bundle" else 0o644
                archive.addfile(member, io.BytesIO(contents))
        checksum = hashlib.sha256(self.archive.read_bytes()).hexdigest()
        self.sums.write_text(f"{checksum}  {self.archive.name}\n")

    def installed_bundle(self, directory):
        directory.mkdir()
        old = {name: f"old {name}" for name in (
            "cupel", "cupel-acp", mcp_worker.worker_name(), "cupel-monty-0.0.0",
        )}
        for name, content in old.items():
            (directory / name).write_text(content)
        return old

    def replacement(self, directory):
        return ["/bin/sh", str(INSTALLER), "--install-verified-archive",
                str(self.archive), str(directory / "cupel")]

    def shim(self, name, body):
        tools = self.root / "tools"
        tools.mkdir(exist_ok=True)
        command = tools / name
        command.write_text(f"#!/bin/sh\nset -eu\n{body}\n")
        command.chmod(0o755)
        return f"{tools}{os.pathsep}{os.defpath}"

    def pause_after_rename(self, destination):
        gate = self.root / "rename-gate"
        os.mkfifo(gate)
        fd = os.open(gate, os.O_RDWR)
        self.addCleanup(os.close, fd)
        path = self.shim("mv", '''
/bin/mv "$@"
case "$*" in
    *"/replacement ${PAUSE_DEST-}") echo replaced; read -r line < "$GATE" ;;
esac
''')
        return {"PATH": path, "PAUSE_DEST": str(destination), "GATE": str(gate)}, fd

    def start_replacement(self, directory, env):
        process = subprocess.Popen(
            self.replacement(directory), env=env, stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT, start_new_session=True, bufsize=0,
        )

        def cleanup():
            if process.poll() is None:
                os.killpg(process.pid, signal.SIGKILL)
            process.communicate(timeout=10)

        self.addCleanup(cleanup)
        return process

    def expect_event(self, process, expected):
        readable, _, _ = select.select([process.stdout], [], [], 10)
        self.assertTrue(readable, f"installer did not report {expected!r}")
        self.assertEqual(process.stdout.readline().strip(), expected)

    def test_missing_executables_are_rejected(self):
        for field, name in [("acp", "cupel-acp"), ("worker", mcp_worker.worker_name())]:
            with self.subTest(missing=name):
                self.package(**{field: False})
                with self.assertRaisesRegex(ValueError, f"no executable {name}"):
                    release.verify_archive(self.archive, self.sums, self.root / field)

    def test_executable_permissions_are_required(self):
        self.package(executable=False)
        with self.assertRaisesRegex(ValueError, "executable cupel"):
            release.verify_archive(self.archive, self.sums, self.root / "extract")

    def test_valid_archive(self):
        self.package()
        destination = self.root / "extract"
        digest = hashlib.sha256(self.archive.read_bytes()).hexdigest().upper()
        self.sums.write_bytes(f"{digest} *{self.archive.name}\r\nabc  unrelated.tar.gz\r\n".encode())
        release.verify_archive(self.archive, self.sums, destination)
        self.assertTrue(os.access(destination / "cupel-acp", os.X_OK))

    def test_invalid_checksum_lists_are_rejected(self):
        self.package()
        valid = self.sums.read_text()
        other = f"{'0' * 64}  {self.archive.name}\n"
        invalid = f"abc *{self.archive.name}\n"
        cases = ("", valid + valid, valid + other, valid + invalid, invalid, valid.replace("  ", " "))
        for index, contents in enumerate(cases):
            with self.subTest(checksums=contents):
                self.sums.write_text(contents)
                with self.assertRaisesRegex(ValueError, "checksum"):
                    release.verify_archive(self.archive, self.sums, self.root / "extract")
                result, install_dir, _ = release.install(self.archive, self.sums, self.root / str(index))
                self.assertNotEqual(result.returncode, 0, result.stdout)
                self.assertIn("expected one valid SHA-256 checksum", result.stdout)
                self.assertFalse(install_dir.exists())

    def test_default_and_custom_installation(self):
        self.package()
        for custom in (False, True):
            with self.subTest(custom_directory=custom):
                if custom:
                    digest = hashlib.sha256(self.archive.read_bytes()).hexdigest().upper()
                    self.sums.write_bytes(f"{digest} *{self.archive.name}\r\nabc  unrelated.tar.gz\r\n".encode())
                result, install_dir, home = release.install(
                    self.archive, self.sums, self.root / str(custom), custom_directory=custom,
                )
                self.assertEqual(result.returncode, 0, result.stdout)
                for name in ("cupel", "cupel-acp", mcp_worker.worker_name()):
                    self.assertTrue(os.access(install_dir / name, os.X_OK))
                self.assertTrue((install_dir / ".cupel-installer").is_file())
                self.assertTrue((home / "prompts").is_dir())

    def test_installer_rejects_a_bad_checksum_before_installation(self):
        self.package()
        self.sums.write_text(f"{'0' * 64}  {self.archive.name}\n")
        with self.assertRaisesRegex(ValueError, "incorrect checksum"):
            release.verify_archive(self.archive, self.sums, self.root / "extract")
        result, install_dir, _ = release.install(self.archive, self.sums, self.root / "install")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("checksum mismatch", result.stdout)
        self.assertFalse(install_dir.exists())

    def test_invalid_modern_bundles_do_not_replace_existing_binaries(self):
        expected = mcp_worker.version()
        cases = {
            "missing": {"workers": ()},
            "different filename": {"workers": ("0.1.0",)},
            "extra": {"workers": (expected, "0.1.0")},
            "duplicate": {"workers": (expected, expected)},
            "wrong runtime": {"reported_version": "0.1.0"},
            "undeclared": {"manifest": False},
        }
        for case, options in cases.items():
            with self.subTest(case=case):
                self.package(**options)
                root = self.root / case
                directory = root / "home/.cupel/bin"
                directory.parent.mkdir(parents=True)
                old = self.installed_bundle(directory)
                result, _, _ = release.install(self.archive, self.sums, root)
                self.assertNotEqual(result.returncode, 0, result.stdout)
                self.assertIn("bundle", result.stdout)
                self.assertEqual({name: (directory / name).read_text() for name in old}, old)
                self.assertFalse((directory / "cupel-monty-0.1.0").exists())

    def test_failed_install_leaves_existing_binaries_untouched(self):
        self.package(acp=False)
        install_dir = self.root / "install/home/.cupel/bin"
        install_dir.mkdir(parents=True)
        for name in ("cupel", "cupel-acp", ".cupel-installer"):
            (install_dir / name).write_text("existing")
        result, _, _ = release.install(self.archive, self.sums, self.root / "install")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("missing executable cupel-acp", result.stdout)
        for name in ("cupel", "cupel-acp", ".cupel-installer"):
            self.assertEqual((install_dir / name).read_text(), "existing")
        self.assertFalse((install_dir / mcp_worker.worker_name()).exists())

    def test_failed_rename_rolls_back_the_whole_bundle(self):
        self.package()
        path = self.shim("mv", '''
case "$*" in
    *"/original "*) ;;
    *" $FAIL_DEST") echo 'injected rename failure' >&2; exit 1 ;;
esac
exec /bin/mv "$@"
''')
        for name in ("cupel-acp", "cupel"):
            with self.subTest(failed_rename=name):
                directory = self.root / name
                old = self.installed_bundle(directory)
                result = subprocess.run(
                    self.replacement(directory), env={"PATH": path, "FAIL_DEST": str(directory / name)},
                    capture_output=True, text=True, timeout=10,
                )
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("injected rename failure", result.stderr)
                self.assertEqual({name: (directory / name).read_text() for name in old}, old)
                self.assertNotIn("installed cupel", result.stdout)
                self.assertFalse((directory / ".cupel-install-pending").exists())

    def test_next_install_recovers_after_a_killed_writer(self):
        directory = self.root / "bin"
        old = self.installed_bundle(directory)
        worker = mcp_worker.worker_name()
        (directory / worker).unlink()
        del old[worker]
        self.package()
        env, _ = self.pause_after_rename(directory / "cupel-acp")
        interrupted = self.start_replacement(directory, env)
        self.expect_event(interrupted, b"replaced")
        os.killpg(interrupted.pid, signal.SIGKILL)
        remainder, _ = interrupted.communicate(timeout=10)
        self.assertEqual(interrupted.returncode, -signal.SIGKILL)
        self.assertNotIn(b"installed cupel", remainder)
        self.assertTrue((directory / worker).exists(), "worker did not reach its live path")

        self.package(acp=False)
        result = subprocess.run(self.replacement(directory), env={"PATH": os.defpath},
                                capture_output=True, text=True, timeout=10)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("missing executable cupel-acp", result.stderr)
        self.assertEqual({name: (directory / name).read_text() for name in old}, old)
        self.assertFalse((directory / worker).exists())
        self.assertFalse((directory / ".cupel-install-pending").exists())

    def test_concurrent_replacements_wait_for_the_first_transaction(self):
        directory = self.root / "bin"
        old = self.installed_bundle(directory)
        worker = mcp_worker.worker_name()
        env, gate = self.pause_after_rename(directory / worker)
        lock, probe = ("lockf", "-s -t 0 9") if platform.system() == "Darwin" else ("flock", "-nx 9")
        lock_path = shutil.which(lock, path=os.defpath)
        self.assertIsNotNone(lock_path, f"release installation requires {lock}")
        real_lock = shlex.quote(lock_path)
        path = self.shim(lock, f'''
if {real_lock} {probe}; then exit 0; fi
echo waiting
exec {real_lock} "$@"
''')
        self.package(label="first")
        first = self.start_replacement(directory, env)
        self.expect_event(first, b"replaced")
        self.package(label="second")
        second = self.start_replacement(directory, {"PATH": path})
        self.expect_event(second, b"waiting")
        os.write(gate, b"continue\n")
        for process in (first, second):
            output, _ = process.communicate(timeout=10)
            self.assertEqual(process.returncode, 0, output)
        for name in ("cupel", "cupel-acp", worker):
            self.assertIn(f"second: {name}", (directory / name).read_text())
        self.assertEqual((directory / "cupel-monty-0.0.0").read_text(), old["cupel-monty-0.0.0"])

    def test_install_keeps_existing_configuration(self):
        self.package()
        home = self.root / "install/home/.cupel"
        (home / "prompts").mkdir(parents=True)
        (home / "settings.json").write_text('{"keep":"settings"}')
        (home / "prompts/custom.md").write_text("keep prompt")
        result, _, _ = release.install(self.archive, self.sums, self.root / "install")
        self.assertEqual(result.returncode, 0, result.stdout)
        self.assertEqual((home / "settings.json").read_text(), '{"keep":"settings"}')
        self.assertEqual((home / "prompts/custom.md").read_text(), "keep prompt")

    def test_older_cupel_only_releases_still_install(self):
        self.package(acp=False, worker=False, manifest=False)
        result, install_dir, _ = release.install(self.archive, self.sums, self.root / "install")
        self.assertEqual(result.returncode, 0, result.stdout)
        self.assertTrue(os.access(install_dir / "cupel", os.X_OK))
        self.assertTrue((install_dir / ".cupel-installer").is_file())
        self.assertIn("predates cupel-acp packaging", result.stdout)


if __name__ == "__main__":
    unittest.main()

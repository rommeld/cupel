import importlib.util
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch


SPEC = importlib.util.spec_from_file_location(
    "probe_macos_workspace", Path(__file__).with_name("probe-macos-workspace.py"),
)


class WorkspaceProbeTests(unittest.TestCase):
    def test_rejects_failed_sandbox_observations(self):
        full_access = "workspace\ncredential\npolicy\nnetwork\nhost_args\n"
        for exit_code, stdout, missing, unexpected in (
            (1, "workspace\n", [], []),
            (0, "", ["workspace"], []),
            (0, full_access, [], ["credential", "host_args", "network", "policy"]),
        ):
            with self.subTest(exit_code=exit_code, stdout=stdout), tempfile.TemporaryDirectory() as root:
                probe = importlib.util.module_from_spec(SPEC)
                SPEC.loader.exec_module(probe)
                observations = iter(((0, full_access), (exit_code, stdout)))

                def run(command, **_kwargs):
                    if command[1] == "/bin/sh":
                        return subprocess.CompletedProcess(command, *next(observations))
                    return subprocess.CompletedProcess(command, 0)

                with patch.object(probe, "subprocess") as process:
                    process.run.side_effect = run
                    process.Popen.return_value.__enter__.return_value.pid = 42
                    with self.assertRaises(RuntimeError) as failure:
                        probe.run_probe(Path(root))

                message = str(failure.exception)
                self.assertIn(f"exit={exit_code}", message)
                self.assertIn(f"missing required access={missing}", message)
                self.assertIn(f"unexpected access={unexpected}", message)

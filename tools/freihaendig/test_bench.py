import json
from pathlib import Path
import tempfile
import unittest

import bench


class BenchmarkTest(unittest.TestCase):
    def test_scoring_keeps_failed_attempts_and_missing_spend(self):
        schedule = bench.plan("a" * 40, "b" * 64)
        self.assertEqual(len(schedule["trials"]), 240)
        with tempfile.TemporaryDirectory() as directory:
            directory = Path(directory)
            pair = [row for row in schedule["trials"] if row["task"] == "tested-edit" and
                    row["model"] == bench.MODELS[0] and not row["meter"]]
            for trial in pair:
                root = directory / trial["id"]
                root.mkdir()
                bench.fixture(root / "fixture")
                (root / "tariffs.json").write_text('{"north":3,"south":9}' if trial["repetition"] == 0 else
                                                  (root / "fixture/tariffs.json").read_text())
                (root / "outcome.json").write_text(json.dumps({
                    "exit_code": 0, "elapsed_seconds": 10,
                    "spend_usd": 0.25 if trial["variant"] == "stock" else None,
                }))
                (root / "trajectory.json").write_text(json.dumps({"steps": [{
                    "source": "agent", "message": "ANSWER: done", "tool_calls": [
                        {"function_name": "jobs", "arguments": {"action": "wait", "wait_ms": 50}},
                    ], "observation": {"results": [{"extra": {"is_error": True}}]},
                }]}))
            report = bench.score(schedule, directory)
            stock = [r for r in report["rows"] if r["attempted"] and r["variant"] == "stock"]
            treatment = [r for r in report["rows"] if r["attempted"] and r["variant"] == "bash"]
            self.assertEqual(bench.ratio(stock), 1.0)
            self.assertIsNone(bench.ratio(treatment))
            self.assertEqual(sum(r["verifier_failed"] for r in stock), 3)
            self.assertEqual(sum(r["failed_tools"] for r in stock), 4)
            self.assertEqual(sum(r["polls"] for r in stock), 4)
            self.assertIsNone(report["baseline"])

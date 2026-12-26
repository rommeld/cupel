import json
from pathlib import Path
import tempfile
import unittest

import bench


def trajectory_for(trial, *steps):
    bash_only = trial["variant"] == "bash"
    return {
        "schema_version": "ATIF-v1.7", "session_id": "session-" + trial["id"],
        "agent": {"name": "cupel", "model_name": trial["model"]},
        "extra": {"configuration": dict(
            trial_id=trial["id"], protected=True, fresh=True, direct_openai_responses=True,
            thinking="medium", descriptive_prompt=trial["variant"] != "stock",
            resource_meter=trial["meter"], bash_foreground_only=bash_only,
            tools=["bash"] if bash_only else sorted(bench.FULL_TOOLS),
            tool_schema_sha256=("c" if bash_only else "d") * 64,
        )},
        "steps": [{"source": "user", "message": bench.task_prompt(trial["task"])}, *steps],
    }


def tool_step(name, args, content, *, job=None, failed=False):
    return {"source": "agent", "message": "", "tool_calls": [
        {"tool_call_id": name, "function_name": name, "arguments": args},
    ], "observation": {"results": [{
        "source_call_id": name, "content": content, "extra": {"is_error": failed, "job": job},
    }]}}


class BenchmarkTest(unittest.TestCase):
    def test_comparison_does_not_resample_around_missing_spend(self):
        def row(spend):
            return dict(attempted=True, unavailable=False, verified=True, spend_usd=spend)

        pairs = [{"control": row(1), "candidate": row(None if i == 0 else 0.5)} for i in range(40)]
        comparison = bench.compare(pairs, "control", "candidate")
        self.assertFalse(comparison["complete"])
        self.assertIsNone(comparison["savings_ci"])
        self.assertEqual(comparison["success_difference_ci"], [0, 0])

    def test_long_command_requires_the_fixture_and_a_successful_completion(self):
        trial = next(row for row in bench.plan("a" * 40, "b" * 64)["trials"]
                     if row["task"] == "long-command" and row["variant"] == "stock")
        output = "2499950000"
        command = {"command": "python3 inventory.py"}
        started = tool_step("bash", dict(command, background=True), "started", job={"id": "1"})
        job = dict(id="1", state="exited", exit_code=0, complete_capture=True)
        wait = {"action": "wait", "id": "1"}
        for label, expected, steps in [
            ("echo", False, [tool_step("bash", {"command": f"echo {output}"}, output)]),
            ("foreground", True, [tool_step("bash", command, output)]),
            ("inline yield", True, [tool_step("bash", dict(command, yield_after_ms=6000), output)]),
            ("managed", True, [started, tool_step("jobs", wait, "{}\n\n" + output, job=job)]),
            ("spawn only", False, [started]),
            ("wrong job", False, [started, tool_step("jobs", wait, "{}\n\n" + output, job=dict(job, id="2"))]),
            ("failed job", False, [started, tool_step("jobs", wait, "{}\n\n" + output, job=dict(job, exit_code=1))]),
        ]:
            with self.subTest(label):
                trace = trajectory_for(trial, *steps, {"source": "agent", "message": f"ANSWER: {output}"})
                self.assertEqual(bench.summarize_trial(trial, {"exit_code": 0}, trace, None)["verified"], expected)

    def test_scoring_rejects_wrong_model_tool_and_treatment(self):
        schedule = bench.plan("a" * 40, "b" * 64)
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            for trial in schedule["trials"]:
                destination = root / trial["id"]
                destination.mkdir()
                trace = trajectory_for(trial, {"source": "agent", "message": "ANSWER: easton-24"})
                if trial["variant"] == "stock":
                    trace["agent"]["model_name"] = "wrong model"
                elif trial["variant"] == "descriptive":
                    trace["extra"]["configuration"]["resource_meter"] = not trial["meter"]
                else:
                    trace["steps"].insert(1, tool_step("read", {}, "easton-24"))
                (destination / "trajectory.json").write_text(json.dumps(trace))
                (destination / "outcome.json").write_text('{"exit_code":0,"spend_usd":0.01}')
            report = bench.score(schedule, root)
            self.assertTrue(all(row["provenance_error"] and not row["verified"] for row in report["rows"]))
            self.assertTrue(all(not comparison["complete"] for comparison in report["comparisons"]))
            self.assertIsNone(report["baseline"])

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
                tool = (tool_step("bash", {"command": "false"}, "error", failed=True) if trial["variant"] == "bash"
                        else tool_step("jobs", {"action": "wait", "wait_ms": 50}, "error", failed=True))
                (root / "trajectory.json").write_text(json.dumps(trajectory_for(
                    trial, tool, {"source": "agent", "message": "ANSWER: done"},
                )))
            report = bench.score(schedule, directory)
            stock = [r for r in report["rows"] if r["attempted"] and r["variant"] == "stock"]
            treatment = [r for r in report["rows"] if r["attempted"] and r["variant"] == "bash"]
            self.assertEqual(bench.ratio(stock), 1.0)
            self.assertIsNone(bench.ratio(treatment))
            self.assertEqual(sum(r["verifier_failed"] for r in stock), 3)
            self.assertEqual(sum(r["failed_tools"] for r in stock), 4)
            self.assertEqual(sum(r["polls"] for r in stock), 4)
            self.assertIsNone(report["baseline"])

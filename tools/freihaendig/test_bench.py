import json
from pathlib import Path
import tempfile
import unittest

import bench


def trajectory_for(trial, *steps):
    bash_only = trial["variant"] == "bash"
    code_only = trial["variant"] == "code"
    return {
        "schema_version": "ATIF-v1.7", "session_id": "session-" + trial["id"],
        "agent": {"name": "cupel", "model_name": trial["model"]},
        "extra": {"configuration": dict(
            trial_id=trial["id"], protected=True, fresh=True, direct_openai_responses=True,
            wire_model_matches_catalog=True,
            benchmark_environment={"revision": "a" * 40, "sha256": "b" * 64},
            thinking="medium", descriptive_prompt=trial["variant"] != "stock",
            resource_meter=trial["meter"], bash_foreground_only=bash_only,
            tools=["bash"] if bash_only else ["code"] if code_only else sorted(bench.FULL_TOOLS),
            tool_schema_sha256=("c" if bash_only else "e" if code_only else "d") * 64,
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
    def test_phase_two_requires_code_to_beat_the_frozen_reference_and_bash(self):
        for reference, code_cost, expected in [("stock", 0.149, "stock"), ("bash", 0.149, "bash"), ("bash", 0.120, "code")]:
            with self.subTest(reference=reference, code=code_cost), tempfile.TemporaryDirectory() as directory:
                schedule = bench.plan("a" * 40, "b" * 64, phase=2, phase1_baseline=reference)
                folder = Path(directory)
                for trial in schedule["trials"]:
                    root = folder / trial["id"]
                    root.mkdir()
                    variant = trial["variant"]
                    value = bench.TASKS[trial["task"]][2]
                    steps = []
                    if trial["task"] == "tested-edit":
                        (root / "tariffs.json").write_text('{"north":3,"south":9}')
                    elif trial["task"] == "long-command":
                        if variant == "code":
                            call = tool_step("code", {"code": "None"}, value)
                            call["observation"]["results"][0]["extra"]["host_operations"] = [
                                dict(tool="bash", command="python3 inventory.py", status="completed", exitCode=0, output=value)]
                            steps.append(call)
                        else:
                            steps.append(tool_step("bash", {"command": "python3 inventory.py"}, value))
                    (root / "trajectory.json").write_text(json.dumps(trajectory_for(
                        trial, *steps, {"source": "agent", "message": f"ANSWER: {value}"})))
                    (root / "outcome.json").write_text(json.dumps({
                        "exit_code": 0, "spend_usd": {"stock": 0.2, "bash": 0.15, "code": code_cost}[variant]}))
                scored = bench.score(schedule, folder)
                self.assertEqual(scored["reference"], (reference, False))
                self.assertTrue(all(row["verified"] for row in scored["rows"]))
                self.assertEqual(scored["baseline"], (expected, False))

    def test_phase_two_scores_host_evidence_without_counting_it_as_model_calls(self):
        schedule = bench.plan("a" * 40, "b" * 64, phase=2)
        self.assertEqual(len(schedule["trials"]), 120)
        self.assertEqual({(row["variant"], row["meter"]) for row in schedule["trials"]},
                         {("stock", False), ("bash", False), ("code", False)})
        trial = next(row for row in schedule["trials"] if row["variant"] == "code" and row["task"] == "long-command")
        call = tool_step("code", {"code": "None"}, "2499950000")
        evidence = call["observation"]["results"][0]["extra"]
        trace = trajectory_for(trial, call, {"source": "agent", "message": "ANSWER: 2499950000"})
        self.assertFalse(bench.summarize_trial(schedule, trial, {"exit_code": 0}, trace, None)["verified"])
        evidence["host_operations"] = [dict(tool="bash", command="python3 inventory.py", status="completed", exitCode=0, output="2499950000")]
        scored = bench.summarize_trial(schedule, trial, {"exit_code": 0}, trace, None)
        self.assertTrue(scored["verified"])
        self.assertEqual(scored["tools"], {"code": 1})
        self.assertEqual(scored["host_operations"], {"bash": 1})
        evidence.update(script_failed=True, script_failure_kind="syntax")
        evidence["host_operations"].extend([
            dict(tool="jobs", action="wait", wait_ms=250, status="completed"),
            dict(tool="apply_patch", status="failed", categories=["stale_edit"]),
        ])
        scored = bench.summarize_trial(schedule, trial, {"exit_code": 0}, trace, None)
        self.assertEqual(scored["polls"], 1)
        self.assertEqual(scored["script_failure_kinds"], {"syntax": 1})
        self.assertEqual(scored["failure_categories"], {"stale_edit": 1})

    def test_scoring_counts_failed_managed_commands_once_per_job(self):
        schedule = bench.plan("a" * 40, "b" * 64, phase=2)
        trial = next(row for row in schedule["trials"] if row["variant"] == "code" and row["task"] == "known-file")
        call = tool_step("code", {"code": "None"}, "false")
        evidence = call["observation"]["results"][0]["extra"]
        failed_job = dict(id="J1", state="exited", exit=dict(exitCode=7))
        evidence["host_operations"] = [
            dict(tool="bash", status="started", job=dict(id="J1")),
            dict(tool="jobs", action="wait", status="completed", job=failed_job),
            dict(tool="jobs", action="status", status="completed", job=failed_job),
            dict(tool="jobs", action="wait", status="completed", job=dict(id="J2", state="timedOut")),
        ]
        trace = trajectory_for(trial, call, {"source": "agent", "message": "ANSWER: easton-24"})
        row = bench.summarize_trial(schedule, trial, {"exit_code": 0}, trace, None)
        self.assertTrue(row["verified"])
        self.assertEqual(row["host_failures"], 2)
        self.assertEqual(row["job_failures"], 2)
        self.assertEqual(row["command_outcomes"], {"exit 7": 1, "timeout": 1})

    def test_comparison_does_not_resample_around_missing_spend(self):
        def row(spend):
            return dict(attempted=True, unavailable=False, verified=True, spend_usd=spend)

        pairs = [{"control": row(1), "candidate": row(None if i == 0 else 0.5)} for i in range(40)]
        comparison = bench.compare(pairs, "control", "candidate")
        self.assertFalse(comparison["complete"])
        self.assertIsNone(comparison["savings_ci"])
        self.assertEqual(comparison["success_difference_ci"], [0, 0])

    def test_codex_uses_reported_tokens_without_billed_spend(self):
        schedule = bench.plan("a" * 40, "b" * 64, "codex")
        trial = next(row for row in schedule["trials"] if row["task"] == "known-file")
        trace = trajectory_for(trial, {"source": "agent", "message": "ANSWER: easton-24", "extra": {
            "reported_usage": {"totalTokens": 150, "cost": {"total": 0.01}},
        }})
        trace["extra"].update(requests=[dict(context_tokens=1, fixed_prefix_bytes=1, request_bytes=1, tail_tokens=0)])
        row = lambda: bench.summarize_trial(schedule, trial, {"exit_code": 0}, trace, None)
        self.assertIn("direct_codex_responses", row()["provenance_error"])
        trace["extra"]["configuration"]["direct_codex_responses"] = True
        good = row()
        self.assertTrue(good["verified"])
        self.assertIsNone(good["spend_usd"])
        self.assertEqual(bench.ratio([good, dict(good, verified=False)], schedule["decision_metric"]), 300)
        trace["extra"]["requests"] *= 2
        self.assertIsNone(row()["reported_tokens"])

    def test_long_command_requires_the_fixture_and_a_successful_completion(self):
        schedule = bench.plan("a" * 40, "b" * 64)
        trial = next(row for row in schedule["trials"]
                     if row["task"] == "long-command" and row["variant"] == "stock")
        output = "2499950000"
        command = {"command": "python3 inventory.py"}
        started = tool_step("bash", dict(command, background=True), "started", job={"id": "1"})
        job = dict(id="1", state="exited", exit_code=0, complete_capture=True)
        wait = {"action": "wait", "id": "1"}
        for label, expected, steps in [
            ("echo", False, [tool_step("bash", {"command": f"echo {output}"}, output)]),
            ("foreground", True, [tool_step("bash", command, output)]),
            ("quoted path", True, [tool_step("bash", {"command": 'python3 "inventory.py"'}, output)]),
            ("unbuffered", True, [tool_step("bash", {"command": "python3 -u inventory.py"}, output)]),
            ("chained echo", False, [tool_step("bash", {"command": f"python3 inventory.py; echo {output}"}, output)]),
            ("inline Python", False, [tool_step("bash", {"command": f"python3 -c 'print({output})' inventory.py"}, output)]),
            ("inline yield", True, [tool_step("bash", dict(command, yield_after_ms=6000), output)]),
            ("managed", True, [started, tool_step("jobs", wait, "{}\n\n" + output, job=job)]),
            ("spawn only", False, [started]),
            ("wrong job", False, [started, tool_step("jobs", wait, "{}\n\n" + output, job=dict(job, id="2"))]),
            ("failed job", False, [started, tool_step("jobs", wait, "{}\n\n" + output, job=dict(job, exit_code=1))]),
        ]:
            with self.subTest(label):
                trace = trajectory_for(trial, *steps, {"source": "agent", "message": f"ANSWER: {output}"})
                self.assertEqual(bench.summarize_trial(schedule, trial, {"exit_code": 0}, trace, None)["verified"], expected)

    def test_scoring_requires_the_planned_wire_model_and_environment(self):
        schedule = bench.plan("a" * 40, "b" * 64)
        trial = next(row for row in schedule["trials"] if row["task"] == "known-file")
        for field, altered in [
            ("wire_model_matches_catalog", False),
            ("benchmark_environment", None),
            ("benchmark_environment", {"revision": "e" * 40, "sha256": "b" * 64}),
            ("benchmark_environment", {"revision": "a" * 40, "sha256": "e" * 64}),
        ]:
            with self.subTest(field=field, altered=altered):
                trace = trajectory_for(trial, {"source": "agent", "message": "ANSWER: easton-24"})
                self.assertTrue(bench.summarize_trial(schedule, trial, {"exit_code": 0}, trace, None)["verified"])
                trace["extra"]["configuration"][field] = altered
                row = bench.summarize_trial(schedule, trial, {"exit_code": 0}, trace, None)
                self.assertTrue(row["provenance_error"])
                self.assertFalse(row["verified"])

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
                    trace["extra"]["configuration"]["tools"].append("read")
                (destination / "trajectory.json").write_text(json.dumps(trace))
                (destination / "outcome.json").write_text('{"exit_code":0,"spend_usd":0.01}')
            report = bench.score(schedule, root)
            self.assertTrue(all(row["provenance_error"] and not row["verified"] for row in report["rows"]))
            self.assertTrue(all(not comparison["complete"] for comparison in report["comparisons"]))
            self.assertIsNone(report["baseline"])

    def test_scoring_keeps_recovered_bash_errors_in_the_comparison(self):
        schedule = bench.plan("a" * 40, "b" * 64)
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            rejected_trial = None
            for trial in schedule["trials"]:
                destination = root / trial["id"]
                destination.mkdir()
                cheapest = trial["variant"] == "bash" and not trial["meter"]
                steps = []
                if cheapest and rejected_trial is None:
                    rejected_trial = trial["id"]
                    steps.extend((tool_step("bash", {"command": "pwd", "yield_after_ms": 0}, "rejected", failed=True),
                                  tool_step("read", {"path": "release.txt"}, "not found", failed=True)))
                expected = bench.TASKS[trial["task"]][2]
                if trial["task"] == "long-command":
                    steps.append(tool_step("bash", {"command": "python3 inventory.py"}, expected))
                if trial["task"] == "tested-edit":
                    (destination / "tariffs.json").write_text('{"north":3,"south":9}')
                trace = trajectory_for(trial, *steps, {"source": "agent", "message": f"ANSWER: {expected}"})
                (destination / "trajectory.json").write_text(json.dumps(trace))
                (destination / "outcome.json").write_text(json.dumps(dict(exit_code=0, spend_usd=0.1 if cheapest else 0.2)))
            report = bench.score(schedule, root)
            self.assertEqual(report["baseline"], ("bash", False))
            row = next(row for row in report["rows"] if row["id"] == rejected_trial)
            self.assertTrue(row["verified"])
            self.assertEqual(row["failed_tools"], 2)
            self.assertEqual(row["spend_usd"], 0.1)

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

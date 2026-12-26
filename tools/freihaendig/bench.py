import argparse
from collections import Counter, defaultdict
from hashlib import sha256
import itertools
import json
import math
from pathlib import Path
import random
import re
import shlex


MODELS = ("gpt-6.2-sol", "gpt-6-luna")
VARIANTS = tuple(itertools.product(("stock", "descriptive", "bash"), (False, True)))
TASKS = {
    "known-file": ("short", "Find the release train in release.txt.", "easton-24"),
    "cross-file": ("short", "Find the port for the active warehouse. Follow routing/current.txt.", "8321"),
    "tested-edit": ("short", "In tariffs.json set south to 9, leave north at 3, and validate both values.", None),
    "long-command": ("long", "Run python3 inventory.py to completion. Report its result.", "2499950000"),
    "investigation": ("long", "Find the warehouse with the largest net shipment total. Join ledger/*.csv to warehouses.csv by code. Count ship as positive and return as negative. Ignore rows marked void. Report the warehouse name.", "Grove"),
}
TOOLS = {"read", "grep", "apply_patch", "explore", "bash", "jobs", "restore_history", "mcp", "ask_user", "code"}
FULL_TOOLS = {"read", "grep", "apply_patch", "bash", "jobs", "restore_history"}
THINKING = "medium"
REPETITIONS = 4
SEED = 177180


def plan(revision, environment, provider="openai", phase=1, phase1_baseline="stock"):
    if not re.fullmatch(r"[0-9a-f]{40}", revision) or not re.fullmatch(r"[0-9a-f]{64}", environment):
        raise ValueError("pin a full commit SHA and SHA-256 environment manifest")
    if phase1_baseline not in {"stock", "bash"}:
        raise ValueError("Phase 2 requires a stock or Bash-only meter-off baseline")
    rng = random.Random(SEED)
    models = tuple(f"codex/{model}" for model in MODELS) if provider == "codex" else MODELS
    pairs = list(itertools.product(models, TASKS, range(REPETITIONS)))
    rng.shuffle(pairs)
    trials = []
    for pair, (model, task, repetition) in enumerate(pairs):
        order = list(VARIANTS if phase == 1 else (("stock", False), ("bash", False), ("code", False)))
        rng.shuffle(order)
        for variant, meter in order:
            trials.append(dict(id=f"trial-{len(trials):03}", pair=pair, repetition=repetition,
                               model=model, task=task, length=TASKS[task][0], variant=variant, meter=meter))
    result = dict(revision=revision, environment_sha256=environment, provider=provider, fixture_sha256=sha256(
        Path(__file__).read_bytes()).hexdigest(), thinking=THINKING, timeout_seconds=240,
        spend_limit_usd=None if provider == "codex" else 60,
        decision_metric="reported_tokens" if provider == "codex" else "spend_usd",
        repetitions=REPETITIONS, seed=SEED, trials=trials)
    if phase == 2:
        result["phase"] = phase
        result["phase1_baseline"] = phase1_baseline
    return result


def fixture(root):
    root.mkdir()
    files = {
        "AGENTS.md": "# Warehouse fixture\n\nWork in this checkout. Do not fetch or delegate.\n",
        "release.txt": "train=easton-24\n",
        "routing/current.txt": "warehouse=south\n",
        "routing/north.txt": "port=8320\n",
        "routing/south.txt": "port=8321\n",
        "tariffs.json": '{"north":3,"south":6}\n',
        "inventory.py": "import time\ntime.sleep(6)\nprint(sum(2 * i for i in range(50000)))\n",
        "warehouses.csv": "code,name\nW12,Ash\nW09,Grove\nW23,Ivy\n",
    }
    for month in range(1, 13):
        rows = ["code,event,pieces,state"]
        rows.extend(f"W12,ship,{i + month},posted" for i in range(40))
        rows.extend(f"W12,return,{i + month},posted" for i in range(25))
        rows.extend(f"W09,ship,{i + month},posted" for i in range(38))
        rows.extend(f"W23,ship,{i * month},void" for i in range(40))
        rows.append("W23,ship,7,posted")
        files[f"ledger/{month:02}.csv"] = "\n".join(rows) + "\n"
    for name, data in files.items():
        path = root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(data, encoding="utf-8")


def verify(task, answer, artifact):
    expected = TASKS[task][2]
    if expected is not None:
        answers = re.findall(r"^ANSWER: ([^\r\n]+)$", answer, re.M)
        return bool(answers) and answers[-1].strip() == expected
    try:
        if artifact is None or artifact.is_symlink() or artifact.stat().st_size > 1024:
            return False
        tariffs = json.loads(artifact.read_text(encoding="utf-8"))
        return isinstance(tariffs, dict) and tariffs == {"north": 3, "south": 9} and all(
            type(value) is int for value in tariffs.values())
    except (OSError, ValueError):
        return False


def task_prompt(task):
    return TASKS[task][1] + " End with one line: ANSWER: <result>."


def provenance_error(schedule, trial, trajectory):
    if not trajectory:
        return "missing trajectory"
    agent = trajectory.get("agent", {})
    if (trajectory.get("schema_version") != "ATIF-v1.7" or agent.get("name") != "cupel"
            or not trajectory.get("session_id")):
        return "missing Cupel trajectory identity"
    if agent.get("model_name") != trial["model"]:
        return "configured model differs from plan"
    config = trajectory.get("extra", {}).get("configuration", {})
    environment = config.get("benchmark_environment") or {}
    if environment.get("revision") != schedule["revision"] or environment.get("sha256") != schedule["environment_sha256"]:
        return "protected benchmark environment differs from plan"
    bash_only = trial["variant"] == "bash"
    code_only = trial["variant"] == "code"
    route = "direct_codex_responses" if schedule["provider"] == "codex" else "direct_openai_responses"
    for field, expected in (
            ("trial_id", trial["id"]), ("protected", True), ("fresh", True),
            (route, True), ("wire_model_matches_catalog", True), ("thinking", schedule["thinking"]),
            ("descriptive_prompt", trial["variant"] != "stock"), ("resource_meter", trial["meter"]),
            ("bash_foreground_only", bash_only)):
        actual = config.get(field)
        if type(actual) is not type(expected) or actual != expected:
            return f"trajectory configuration mismatch: {field}"
    users = [step["message"] for step in trajectory.get("steps", []) if step["source"] == "user"]
    if users and users != [task_prompt(trial["task"])]:
        return "user prompt differs from plan"
    tools = set(config.get("tools", []))
    if bash_only and tools != {"bash"}:
        return "unexpected configured tool in a Bash-only trial"
    if code_only and tools != {"code"}:
        return "unexpected configured tool in a code-only trial"
    if not (bash_only or code_only) and not FULL_TOOLS <= tools <= TOOLS - {"ask_user", "code"}:
        return "unexpected full-tool inventory"
    if not re.fullmatch(r"[0-9a-f]{64}", config.get("tool_schema_sha256", "")):
        return "missing tool schema fingerprint"
    return None


def inventory_code_completed(operations, running, expected):
    for op in operations:
        if op.get("status") not in {"started", "completed"}:
            continue
        job = op.get("job") or {}
        job_id = job.get("id")
        if op.get("tool") == "bash" and runs_inventory_script(op.get("command")):
            if job_id:
                running.add(job_id)
            elif op.get("exitCode") == 0 and op.get("output", "").strip() == expected:
                return True
        if (op.get("tool") == "jobs" and job_id and job_id in running and job.get("state") == "exited"
                and (job.get("exit") or {}).get("exitCode") == 0 and job.get("complete_capture") is True
                and op.get("output", "").partition("\n\n")[2].strip() == expected):
            return True
    return False


def runs_inventory_script(command):
    if not isinstance(command, str) or not re.fullmatch(r"[a-zA-Z0-9_./'\" \t+\\-]+", command):
        return False
    try:
        words = shlex.split(command)
    except ValueError:
        return False
    if words[:1] == ["exec"]:
        words = words[1:]
    if len(words) < 2 or words[0] not in {"python3", "/usr/bin/python3", "/usr/local/bin/python3"}:
        return False
    flags = words[1:-1]
    if flags[-1:] == ["--"]:
        flags = flags[:-1]
    return all(re.fullmatch(r"-[uBIOEsSP]+", flag) for flag in flags) and words[-1] in {
        "inventory.py", "./inventory.py", "/usr/lib/cupel-protected/project/inventory.py",
    }


def inventory_completed(steps):
    jobs = set()
    expected = TASKS["long-command"][2]
    for step in steps:
        calls = {call.get("tool_call_id"): call for call in step.get("tool_calls", [])}
        for result in step.get("observation", {}).get("results", []):
            call = calls.get(result.get("source_call_id"))
            extra = result.get("extra", {})
            if not call or not result.get("source_call_id"):
                continue
            if call["function_name"] == "code" and inventory_code_completed(extra.get("host_operations") or [], jobs, expected):
                return True
            if extra.get("is_error") is not False:
                continue
            args = call.get("arguments", {})
            name = call["function_name"]
            job = extra.get("job") or {}
            job_id = job.get("id")
            content = result.get("content", "").strip()
            if name == "bash" and runs_inventory_script(args.get("command")):
                if job_id:
                    jobs.add(job_id)
                elif not args.get("background") and content == expected:
                    return True
                else:
                    continue
            elif (name != "jobs" or args.get("action") not in {"wait", "output"}
                  or not job_id or job_id not in jobs or args.get("id") != job_id):
                continue
            if (job.get("state") == "exited" and type(job.get("exit_code")) is int
                    and job["exit_code"] == 0 and job.get("complete_capture") is True
                    and content.partition("\n\n")[2].strip() == expected):
                return True
    return False


def is_short_poll(args):
    wait = args.get("wait_ms")
    return args.get("action") in {"status", "output"} or (
        args.get("action") == "wait" and type(wait) is int and 0 <= wait <= 1000)


def host_command_results(operations):
    seen = set()
    for op in operations:
        if op.get("tool") not in {"bash", "jobs"}:
            continue
        job = op.get("job") or {}
        state = job.get("state")
        exit_code = (job.get("exit") or {}).get("exitCode", op.get("exitCode"))
        if op.get("timedOut") is True or state == "timedOut":
            outcome = "timeout"
        elif type(exit_code) is int:
            outcome = f"exit {exit_code}"
        elif state in {"exited", "stopped", "failed"} or op.get("commandOk") is False:
            outcome = state or "failed"
        else:
            continue
        job_id = job.get("id")
        if job_id:
            if job_id in seen:
                continue
            seen.add(job_id)
        yield outcome, job_id


def summarize_trial(schedule, trial, outcome, trajectory, artifact):
    steps = [step for step in (trajectory or {}).get("steps", []) if step["source"] == "agent"]
    extra = (trajectory or {}).get("extra", {})
    tool_calls = [call for step in steps for call in step.get("tool_calls", [])]
    tool_counts = Counter(call["function_name"] if call["function_name"] in TOOLS else "other"
                          for call in tool_calls)
    polls = sum(is_short_poll(call.get("arguments", {})) for call in tool_calls if call["function_name"] == "jobs")
    observations = [result for step in steps for result in step.get("observation", {}).get("results", [])]
    failed_tools = sum(result.get("extra", {}).get("is_error", False) for result in observations)
    host_ops = [op for result in observations for op in (result.get("extra", {}).get("host_operations") or [])]
    commands = list(host_command_results(host_ops))
    command_outcomes = Counter(outcome for outcome, _ in commands)
    job_failures = sum(outcome != "exit 0" for outcome, job_id in commands if job_id)
    polls += sum(is_short_poll(op) for op in host_ops if op.get("tool") == "jobs")
    failures = Counter(category for result in observations for category in result.get("extra", {}).get("failure_categories", []))
    failures.update(category for op in host_ops for category in op.get("categories", []))
    script_failures = Counter((result["extra"].get("script_failure_kind") or "unclassified")
                              for result in observations if result.get("extra", {}).get("script_failed") is True)
    usage = [step.get("extra", {}).get("reported_usage") for step in steps] + extra.get("checkpoints", [])
    observed_usage = [row for row in usage if row and row.get("totalTokens", 0) > 0]
    tokens = {field: sum(row.get(field) or 0 for row in observed_usage) if observed_usage else None for field in
              ("input", "output", "cacheRead", "cacheWrite")}
    reported_reasoning = [row["reasoning"] for row in usage if row and row.get("reasoning") is not None]
    spend = outcome.get("spend_usd")
    if spend is not None and (type(spend) not in (int, float) or not math.isfinite(spend) or spend < 0):
        raise ValueError("spend_usd must be null or a nonnegative finite number")
    elapsed = outcome.get("elapsed_seconds")
    if elapsed is not None and (type(elapsed) not in (int, float) or not math.isfinite(elapsed) or elapsed < 0):
        raise ValueError("elapsed_seconds must be null or a nonnegative finite number")
    last = steps[-1] if steps else {}
    unavailable = outcome.get("unavailable", False) is True
    error = provenance_error(schedule, trial, trajectory) if outcome and (trajectory or not unavailable) else None
    has_prompt = any(step["source"] == "user" for step in (trajectory or {}).get("steps", []))
    if outcome.get("exit_code") == 0 and not unavailable and not has_prompt:
        error = error or "missing trial prompt"
    finished = not error and not unavailable and outcome.get("exit_code") == 0 and bool(last) and not last.get("extra", {}).get("stop_reason")
    verified = finished and verify(trial["task"], last["message"], artifact)
    if verified and trial["task"] == "long-command":
        verified = inventory_completed(steps)
    requests = extra.get("requests", [])
    expected_usage = len(requests) + len(extra.get("checkpoints", []))
    reported_tokens = sum(row["totalTokens"] for row in observed_usage) if expected_usage and len(observed_usage) == expected_usage else None
    wire = outcome.get("wire_request_bytes", [])
    if any(type(size) is not int or size <= 0 for size in wire):
        raise ValueError("wire_request_bytes must be an array of positive byte counts")
    return dict(trial, attempted=bool(outcome), unavailable=unavailable, verified=verified, provenance_error=error,
                verifier_failed=finished and not verified, failed_tools=failed_tools,
                host_operations=dict(Counter(op["tool"] if op["tool"] in TOOLS else "other" for op in host_ops)),
                host_failures=sum(op.get("status") not in {"started", "completed"} for op in host_ops) + job_failures,
                command_outcomes=dict(command_outcomes), job_failures=job_failures,
                script_failures=sum(script_failures.values()), script_failure_kinds=dict(script_failures),
                failure_categories=dict(failures),
                polls=polls, tools=dict(tool_counts), turns=len(steps), elapsed_seconds=elapsed,
                spend_usd=spend, estimated_usd=sum(row["cost"]["total"] for row in observed_usage) if observed_usage else None,
                reported_tokens=reported_tokens,
                wire_request_bytes=sum(wire) if wire else None,
                retries=extra.get("retries"), failed_checkpoints=extra.get("failed_checkpoints"),
                reasoning=sum(reported_reasoning) if reported_reasoning else None,
                requests=len(requests), peak_context_tokens=max((row["context_tokens"] for row in requests), default=None),
                prefix_bytes=requests[0]["fixed_prefix_bytes"] if requests else None,
                request_bytes=sum(row["request_bytes"] for row in requests) if requests else None,
                meter_tokens=sum(row["tail_tokens"] for row in requests) if requests else None, **tokens)


def ratio(rows, metric="spend_usd"):
    wins = sum(row["verified"] for row in rows)
    if not wins or any(row[metric] is None for row in rows):
        return None
    return sum(row[metric] for row in rows) / wins


def interval(values):
    return [values[int((len(values) - 1) * q)] for q in (0.025, 0.975)] if values else None


def compare(pairs, control, candidate, metric="spend_usd"):
    usable = [(pair[control], pair[candidate]) for pair in pairs]
    invalid = [(a, b) for a, b in usable if a.get("provenance_error") or b.get("provenance_error")]
    unavailable = [(a, b) for a, b in usable if a["unavailable"] or b["unavailable"]]
    eligible = [(a, b) for a, b in usable if not any(row["unavailable"] or row.get("provenance_error") for row in (a, b))]
    report = dict(pairs=len(eligible), invalid_pairs=len(invalid), unavailable_pairs=len(unavailable), metric=metric)
    if not eligible or invalid or any(not row["attempted"] for pair in eligible for row in pair):
        return dict(report, complete=False, cost_complete=False, savings_ci=None)
    stock, treatment = zip(*eligible)
    changes = [int(b["verified"]) - int(a["verified"]) for a, b in eligible]
    rng = random.Random(SEED)
    sampled = [rng.choices(range(len(eligible)), k=len(eligible)) for _ in range(2000)]
    deltas = sorted(sum(changes[i] for i in sample) / len(sample) for sample in sampled)
    missing = sum(row[metric] is None for pair in eligible for row in pair)
    stock_cost, treatment_cost = ratio(stock, metric), ratio(treatment, metric)
    cost_complete = missing == 0 and stock_cost is not None and stock_cost > 0 and treatment_cost is not None
    savings = []
    if cost_complete:
        for sample in sampled:
            left, right = (ratio([group[i] for i in sample], metric) for group in (stock, treatment))
            if left is not None and left > 0 and right is not None:
                savings.append(1 - right / left)
    report.update(complete=cost_complete, cost_complete=cost_complete, missing_measurement=missing,
                  control_per_success=stock_cost, candidate_per_success=treatment_cost,
                  control_successes=sum(row["verified"] for row in stock), candidate_successes=sum(row["verified"] for row in treatment),
                  success_difference=sum(changes) / len(eligible), success_difference_ci=interval(deltas),
                  savings_ci=interval(sorted(savings)), undefined_cost_samples=len(sampled) - len(savings) if cost_complete else None)
    return report


def score(schedule, folder):
    metric = schedule["decision_metric"]
    phase2 = schedule.get("phase") == 2
    reference = (schedule["phase1_baseline"] if phase2 else "stock", False)
    rows = []
    groups = defaultdict(lambda: defaultdict(dict))
    sessions = Counter()
    fingerprints = defaultdict(set)
    for trial in schedule["trials"]:
        root = folder / trial["id"]
        outcome = json.loads((root / "outcome.json").read_text()) if (root / "outcome.json").exists() else {}
        path = root / "trajectory.json"
        trajectory = json.loads(path.read_text()) if path.exists() else None
        row = summarize_trial(schedule, trial, outcome, trajectory, root / "tariffs.json")
        rows.append(row)
        if row["attempted"] and not row["unavailable"] and not row["provenance_error"]:
            session = trajectory["session_id"]
            sessions[session] += 1
            fingerprints[trial["variant"] if trial["variant"] in {"bash", "code"} else "full"].add(trajectory["extra"]["configuration"]["tool_schema_sha256"])
            row["_session"] = session
        for group in ("all", trial["model"] + ":" + trial["length"]):
            groups[group][trial["pair"]][trial["variant"], trial["meter"]] = row
    for row in rows:
        session = row.pop("_session", None)
        if session is not None:
            if sessions[session] != 1:
                row["provenance_error"] = "trajectory session reused by another trial"
            elif len(fingerprints[row["variant"] if row["variant"] in {"bash", "code"} else "full"]) != 1:
                row["provenance_error"] = "tool schemas changed across comparable trials"
            if row["provenance_error"]:
                row["verified"] = row["verifier_failed"] = False
    lines = []
    baseline = None
    best_cost = math.inf
    for group, pairs in groups.items():
        if phase2:
            controls = [(('stock', False), ('bash', False)), (('stock', False), ('code', False)),
                        (('bash', False), ('code', False))]
        else:
            controls = [(('stock', False), variant) for variant in VARIANTS if variant != ('stock', False)]
            controls.extend(((variant, False), (variant, True)) for variant in ("descriptive", "bash"))
        for control, candidate in controls:
            comparison = compare(pairs.values(), control, candidate, metric)
            lines.append(dict(group=group, control=control, candidate=candidate, **comparison))
            if not phase2 and group == "all" and control == reference and qualifies(comparison):
                cost = comparison["candidate_per_success"]
                if cost < best_cost:
                    best_cost, baseline = cost, candidate
    complete = all(row["attempted"] and not row["provenance_error"] and (row["unavailable"] or row[metric] is not None) for row in rows)
    reference_cost = ratio([row for row in rows if (row["variant"], row["meter"]) == reference and not row["unavailable"]], metric)
    code = ("code", False)
    required = {reference, ("bash", False)}
    decisions = {row["control"]: row for row in lines if row["group"] == "all"
                 and row["control"] in required and row["candidate"] == code}
    ready = not phase2 or (decisions.keys() == required and all(
        row["pairs"] and not row["invalid_pairs"] and not row["unavailable_pairs"] for row in decisions.values()))
    if phase2 and ready and all(qualifies(row) for row in decisions.values()):
        baseline = code
    if complete and reference_cost is not None and ready:
        selected = baseline or reference
        target = "the selected Phase 1 baseline and Bash-only" if phase2 else "stock"
        reason = f"Met both paired decision thresholds against {target}." if baseline else f"No candidate met both paired decision thresholds against {target}."
    else:
        selected, reason = None, f"Missing attempts, valid provenance, {metric}, or verified baseline successes."
    return dict(rows=rows, comparisons=lines, decision_metric=metric, reference=reference, baseline=selected, baseline_reason=reason)


def qualifies(comparison):
    savings = comparison.get("savings_ci")
    return (comparison["complete"] and comparison["unavailable_pairs"] == comparison["undefined_cost_samples"] == 0
            and savings is not None and savings[0] >= 0.10 and comparison["success_difference_ci"][0] >= -0.05)


def main():
    parser = argparse.ArgumentParser(
        description="Prepare and score Freihaendig trials. This script makes no model calls.",
        epilog="Live trials require a disposable Linux x86_64 VM with Cupel's protected "
               "installation. Use a project with an enforced $60 cap for API trials. "
               "For Codex, use the subscription and stop on quota exhaustion. Run rows in plan "
               "order with a clean workspace each time. Publish scores, not raw trajectories.",
    )
    sub = parser.add_subparsers(dest="action", required=True)
    setup = sub.add_parser("plan", help="freeze the paired trial order before inference")
    setup.add_argument("revision")
    setup.add_argument("--provider", choices=("openai", "codex"), default="openai")
    setup.add_argument("--phase", type=int, choices=(1, 2), default=1,
                       help="2 compares stock, Bash, and --freihaendig with the meter off")
    setup.add_argument("--phase1-baseline", choices=("stock", "bash"), default="stock",
                       help="Phase 2 decision reference, fixed before running trials")
    setup.add_argument("environment_sha256", help="SHA-256 of /usr/lib/cupel-protected/benchmark-environment.json")
    make = sub.add_parser("fixture", help="create a clean task workspace")
    make.add_argument("directory", type=Path)
    prompt = sub.add_parser("prompt", help="print a task prompt for protected/start --benchmark-batch",
                            description="Install a root-owned benchmark-environment.json in /usr/lib/cupel-protected. "
                                        "Include revision, cupel_sha256, and the pinned VM and tool inventory. "
                                        "Use the row's model with --thinking medium and --trajectory /var/lib/cupel-control/<trial-id>.json. "
                                        "Set experiments.descriptivePrompt in control settings.json for "
                                        "descriptive and Bash rows. Set experiments.resourceMeter from the row. "
                                        "Pass --benchmark-bash-only for Bash rows.")
    prompt.add_argument("task", choices=TASKS)
    report = sub.add_parser("score", help="score private trial artifacts for publication",
                            description="Each trial directory contains trajectory.json and outcome.json "
                                        "(exit_code, elapsed_seconds, spend_usd, wire_request_bytes). "
                                        "Use null for unknown billed spend. Keep failed attempts. "
                                        "For tested-edit, include the regular file tariffs.json.")
    report.add_argument("plan", type=Path)
    report.add_argument("directory", type=Path)
    args = parser.parse_args()
    if args.action == "fixture":
        fixture(args.directory)
    elif args.action == "prompt":
        print(task_prompt(args.task))
    elif args.action == "plan":
        print(json.dumps(plan(args.revision, args.environment_sha256, args.provider, args.phase, args.phase1_baseline), indent=2))
    else:
        manifest = json.loads(args.plan.read_text())
        if manifest != plan(manifest["revision"], manifest["environment_sha256"], manifest["provider"], manifest.get("phase", 1), manifest.get("phase1_baseline", "stock")):
            parser.error("plan does not match the frozen fixture and trial matrix")
        print(json.dumps(score(manifest, args.directory), indent=2))


if __name__ == "__main__":
    main()

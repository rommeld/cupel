import argparse
from collections import Counter, defaultdict
from hashlib import sha256
import itertools
import json
import math
from pathlib import Path
import random
import re


MODELS = ("gpt-6.2-sol", "gpt-6-luna")
VARIANTS = tuple(itertools.product(("stock", "descriptive", "bash"), (False, True)))
TASKS = {
    "known-file": ("short", "Find the release train in release.txt.", "easton-24"),
    "cross-file": ("short", "Find the port for the active warehouse. Follow routing/current.txt.", "8321"),
    "tested-edit": ("short", "In tariffs.json set south to 9, leave north at 3, and validate both values.", None),
    "long-command": ("long", "Run python3 inventory.py to completion. Report its result.", "2499950000"),
    "investigation": ("long", "Find the warehouse with the largest net shipment total. Join ledger/*.csv to warehouses.csv by code. Count ship as positive and return as negative. Ignore rows marked void. Report the warehouse name.", "Grove"),
}
TOOLS = {"read", "grep", "apply_patch", "explore", "bash", "jobs", "restore_history", "mcp", "ask_user"}
REPETITIONS = 4
SEED = 177180


def plan(revision, environment):
    if not re.fullmatch(r"[0-9a-f]{40}", revision) or not re.fullmatch(r"[0-9a-f]{64}", environment):
        raise ValueError("pin a full commit SHA and SHA-256 environment manifest")
    rng = random.Random(SEED)
    pairs = list(itertools.product(MODELS, TASKS, range(REPETITIONS)))
    rng.shuffle(pairs)
    trials = []
    for pair, (model, task, repetition) in enumerate(pairs):
        order = list(VARIANTS)
        rng.shuffle(order)
        for variant, meter in order:
            trials.append(dict(id=f"trial-{len(trials):03}", pair=pair, repetition=repetition,
                               model=model, task=task, length=TASKS[task][0], variant=variant, meter=meter))
    return dict(revision=revision, environment_sha256=environment, fixture_sha256=sha256(
        Path(__file__).read_bytes()).hexdigest(), thinking="medium", timeout_seconds=240,
        spend_limit_usd=60, repetitions=REPETITIONS, seed=SEED, trials=trials)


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


def summarize_trial(trial, outcome, trajectory, artifact):
    steps = [step for step in (trajectory or {}).get("steps", []) if step["source"] == "agent"]
    extra = (trajectory or {}).get("extra", {})
    tool_calls = [call for step in steps for call in step.get("tool_calls", [])]
    tool_counts = Counter(call["function_name"] if call["function_name"] in TOOLS else "other"
                          for call in tool_calls)
    polls = 0
    for call in tool_calls:
        if call["function_name"] == "jobs":
            args = call.get("arguments", {})
            wait = args.get("wait_ms")
            polls += args.get("action") in {"status", "output"} or (
                args.get("action") == "wait" and type(wait) is int and 0 <= wait <= 1000)
    observations = [result for step in steps for result in step.get("observation", {}).get("results", [])]
    failed_tools = sum(result.get("extra", {}).get("is_error", False) for result in observations)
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
    finished = not unavailable and outcome.get("exit_code") == 0 and bool(last) and not last.get("extra", {}).get("stop_reason")
    verified = finished and verify(trial["task"], last["message"], artifact)
    if verified and trial["task"] == "long-command":
        verified = any(not row.get("extra", {}).get("is_error", False)
                       and TASKS["long-command"][2] in row.get("content", "") for row in observations)
    requests = extra.get("requests", [])
    wire = outcome.get("wire_request_bytes", [])
    if any(type(size) is not int or size <= 0 for size in wire):
        raise ValueError("wire_request_bytes must be an array of positive byte counts")
    return dict(trial, attempted=bool(outcome), unavailable=unavailable, verified=verified,
                verifier_failed=finished and not verified, failed_tools=failed_tools,
                polls=polls, tools=dict(tool_counts), turns=len(steps), elapsed_seconds=elapsed,
                spend_usd=spend, estimated_usd=sum(row["cost"]["total"] for row in observed_usage) if observed_usage else None,
                wire_request_bytes=sum(wire) if wire else None,
                retries=extra.get("retries"), failed_checkpoints=extra.get("failed_checkpoints"),
                reasoning=sum(reported_reasoning) if reported_reasoning else None,
                requests=len(requests), peak_context_tokens=max((row["context_tokens"] for row in requests), default=None),
                prefix_bytes=requests[0]["fixed_prefix_bytes"] if requests else None,
                request_bytes=sum(row["request_bytes"] for row in requests) if requests else None,
                meter_tokens=sum(row["tail_tokens"] for row in requests) if requests else None, **tokens)


def ratio(rows):
    wins = sum(row["verified"] for row in rows)
    if not wins or any(row["spend_usd"] is None for row in rows):
        return None
    return sum(row["spend_usd"] for row in rows) / wins


def interval(values):
    return [values[int((len(values) - 1) * q)] for q in (0.025, 0.975)] if values else None


def compare(pairs, control, candidate):
    usable = [(pair[control], pair[candidate]) for pair in pairs]
    eligible = [(a, b) for a, b in usable if not a["unavailable"] and not b["unavailable"]]
    report = dict(pairs=len(eligible), unavailable_pairs=len(usable) - len(eligible))
    if not eligible or any(not row["attempted"] for pair in eligible for row in pair):
        return dict(report, complete=False)
    stock, treatment = zip(*eligible)
    changes = [int(b["verified"]) - int(a["verified"]) for a, b in eligible]
    rng = random.Random(SEED)
    sampled = [rng.choices(range(len(eligible)), k=len(eligible)) for _ in range(2000)]
    deltas = sorted(sum(changes[i] for i in sample) / len(sample) for sample in sampled)
    savings = []
    for sample in sampled:
        left, right = (ratio([group[i] for i in sample]) for group in (stock, treatment))
        if left is not None and left > 0 and right is not None:
            savings.append(1 - right / left)
    report.update(complete=True, control_cost_per_success=ratio(stock), candidate_cost_per_success=ratio(treatment),
                  control_successes=sum(row["verified"] for row in stock), candidate_successes=sum(row["verified"] for row in treatment),
                  success_difference=sum(changes) / len(eligible), success_difference_ci=interval(deltas),
                  savings_ci=interval(sorted(savings)), undefined_cost_samples=len(sampled) - len(savings))
    return report


def score(schedule, folder):
    rows = []
    groups = defaultdict(lambda: defaultdict(dict))
    for trial in schedule["trials"]:
        root = folder / trial["id"]
        outcome = json.loads((root / "outcome.json").read_text()) if (root / "outcome.json").exists() else {}
        path = root / "trajectory.json"
        trajectory = json.loads(path.read_text()) if path.exists() else None
        row = summarize_trial(trial, outcome, trajectory, root / "tariffs.json")
        rows.append(row)
        for group in ("all", trial["model"] + ":" + trial["length"]):
            groups[group][trial["pair"]][trial["variant"], trial["meter"]] = row
    lines = []
    baseline = None
    best_cost = math.inf
    for group, pairs in groups.items():
        controls = [(('stock', False), variant) for variant in VARIANTS if variant != ('stock', False)]
        controls.extend(((variant, False), (variant, True)) for variant in ("descriptive", "bash"))
        for control, candidate in controls:
            comparison = compare(pairs.values(), control, candidate)
            lines.append(dict(group=group, control=control, candidate=candidate, **comparison))
            if group == "all" and control == ('stock', False) and comparison.get("complete"):
                savings = comparison["savings_ci"]
                cost = comparison["candidate_cost_per_success"]
                if (comparison["unavailable_pairs"] == comparison["undefined_cost_samples"] == 0
                        and savings and savings[0] >= 0.10 and comparison["success_difference_ci"][0] >= -0.05
                        and cost is not None and cost < best_cost):
                    best_cost, baseline = cost, candidate
    complete = all(row["attempted"] and (row["unavailable"] or row["spend_usd"] is not None) for row in rows)
    stock_cost = ratio([row for row in rows if row["variant"] == "stock" and not row["meter"] and not row["unavailable"]])
    if complete and stock_cost is not None:
        selected = baseline or ("stock", False)
        reason = "Met both paired decision thresholds." if baseline else "No variant met both paired decision thresholds."
    else:
        selected, reason = None, "Missing attempts, billed spend, or verified stock successes."
    return dict(rows=rows, comparisons=lines, baseline=selected, baseline_reason=reason)


def main():
    parser = argparse.ArgumentParser(
        description="Prepare and score Freihaendig trials. This script makes no model calls.",
        epilog="Live trials require a disposable Linux x86_64 VM with Cupel's protected "
               "installation and a provider project with an enforced $60 cap. Run rows in plan "
               "order with a clean workspace each time. Publish scores, not raw trajectories.",
    )
    sub = parser.add_subparsers(dest="action", required=True)
    setup = sub.add_parser("plan", help="freeze the paired trial order before inference")
    setup.add_argument("revision")
    setup.add_argument("environment_sha256", help="hash of the pinned VM, binaries, tools, and model version manifest")
    make = sub.add_parser("fixture", help="create a clean task workspace")
    make.add_argument("directory", type=Path)
    prompt = sub.add_parser("prompt", help="print a task prompt for protected/start --benchmark-batch",
                            description="Use the row's model with --thinking medium and --trajectory. "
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
        print(TASKS[args.task][1] + " End with one line: ANSWER: <result>.")
    elif args.action == "plan":
        print(json.dumps(plan(args.revision, args.environment_sha256), indent=2))
    else:
        manifest = json.loads(args.plan.read_text())
        if manifest != plan(manifest["revision"], manifest["environment_sha256"]):
            parser.error("plan does not match the frozen fixture and trial matrix")
        print(json.dumps(score(manifest, args.directory), indent=2))


if __name__ == "__main__":
    main()

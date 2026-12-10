import argparse
from collections import Counter
import json
from pathlib import Path


def load_session(path, before):
    with path.open(encoding="utf-8") as source:
        header = json.loads(next(source, "{}"))
        if "sessionId" not in header or (before is not None and header["startedAt"] >= before):
            return None
        rows = (json.loads(line) for line in source)
        return [row for row in rows if before is None or row.get("timestamp", 0) < before]


def polled_job(call):
    args = call["arguments"]
    if call["name"] != "jobs" or not isinstance(args, dict):
        return None
    timeout = args.get("wait_ms")
    if args.get("action") in {"status", "output"} or (
        args.get("action") == "wait" and type(timeout) is int and 0 <= timeout <= 1000
    ):
        return args.get("id")
    return None


def score(rows):
    attempts = Counter()
    results = {}
    ambiguous = set()
    for index, row in enumerate(rows):
        if row.get("role") == "assistant":
            attempts.update(call["id"] for call in row["content"] if call["type"] == "toolCall")
        elif row.get("role") == "toolResult":
            call_id = row["toolCallId"]
            if call_id in results:
                ambiguous.add(call_id)
            results[call_id] = (index, row)

    prior = None
    for index, row in enumerate(rows):
        if row.get("role") == "user":
            prior = None
        if row.get("role") != "assistant":
            continue
        calls = [call for call in row["content"] if call["type"] == "toolCall"]
        if not calls:
            continue
        next_prior = None
        for call in calls:
            call_id = call["id"]
            result_index, result = results.get(call_id, (-1, None))
            if attempts[call_id] != 1 or call_id in ambiguous:
                yield "ambiguous", index
                continue
            if result_index <= index or result["toolName"] != call["name"]:
                yield "unpaired", index
                continue
            yield "paired", index
            job_id = polled_job(call)
            if len(calls) != 1 or not job_id:
                continue
            now = row["timestamp"]
            start = now
            if prior is not None:
                prev_id, prev_index, prev_timestamp, prev_start = prior
                if (job_id == prev_id and prev_index < index
                        and 0 <= now - prev_timestamp <= 5000 and 0 <= now - prev_start < 30_000):
                    yield "repeat_short_poll", index
                    start = prev_start
            if not result["isError"] and (result.get("details") or {}).get("state") == "running":
                next_prior = (job_id, result_index, result["timestamp"], start)
        prior = next_prior


def main():
    parser = argparse.ArgumentParser(description="Count rapid repeat job polls in Cupel sessions.")
    parser.add_argument("directories", type=Path, nargs="+", help="Cupel session directories")
    parser.add_argument("--before-ms", type=int, help="exclude data at or after this Unix timestamp")
    args = parser.parse_args()
    paths = {path.resolve() for directory in args.directories for path in directory.rglob("*.jsonl")}
    totals = Counter()
    affected = 0
    sessions = 0
    for path in sorted(paths):
        rows = load_session(path, args.before_ms)
        if rows is None:
            continue
        sessions += 1
        counts = Counter(kind for kind, _ in score(rows))
        totals.update(counts)
        affected += bool(counts["repeat_short_poll"])
    paired = totals["paired"]
    flagged = totals["repeat_short_poll"]
    print(json.dumps({
        "sessions": sessions,
        "attempts": paired + totals["ambiguous"] + totals["unpaired"],
        "paired": paired,
        "ambiguous": totals["ambiguous"],
        "unpaired": totals["unpaired"],
        "repeat_short_polls": flagged,
        "sessions_with_repeat_short_polls": affected,
        "repeat_short_polls_per_1000_paired": round(1000 * flagged / paired, 3) if paired else None,
    }, indent=2))


if __name__ == "__main__":
    main()

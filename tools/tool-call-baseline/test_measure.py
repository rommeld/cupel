from collections import Counter
import unittest

from measure import score


def poll(call_id, timestamp, *, job="J1", state="running", wait_ms=1000):
    args = {"action": "wait", "id": job}
    if wait_ms is not None:
        args["wait_ms"] = wait_ms
    return [
        {"role": "assistant", "timestamp": timestamp, "content": [
            {"type": "toolCall", "id": call_id, "name": "jobs", "arguments": args},
        ]},
        {"role": "toolResult", "timestamp": timestamp + 1000, "toolCallId": call_id,
         "toolName": "jobs", "isError": False, "details": {"state": state}},
    ]


class ScoreTest(unittest.TestCase):
    def test_only_pairable_rapid_repeats_count(self):
        for label, rows, expected in [
            ("completion on repeat", poll("a", 0) + poll("b", 3000, state="exited"),
             {"paired": 2, "repeat_short_poll": 1}),
            ("default wait", poll("a", 0) + poll("b", 3000, wait_ms=None), {"paired": 2}),
            ("different job", poll("a", 0) + poll("b", 3000, job="J2"), {"paired": 2}),
            ("job already done", poll("a", 0, state="exited") + poll("b", 3000), {"paired": 2}),
            ("new request", poll("a", 0) + [{"role": "user"}] + poll("b", 3000), {"paired": 2}),
            ("time between calls", poll("a", 0) + poll("b", 7000), {"paired": 2}),
            ("missing result", poll("a", 0) + poll("b", 3000)[:1], {"paired": 1, "unpaired": 1}),
            ("reused ID", poll("a", 0) + poll("a", 3000), {"ambiguous": 2}),
        ]:
            with self.subTest(label=label):
                self.assertEqual(Counter(label for label, _ in score(rows)), expected)

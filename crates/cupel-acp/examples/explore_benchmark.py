"""Replay paired tool strategies through cupel-acp and a local scripted model."""

import asyncio
import json
from pathlib import Path
import re
from statistics import median
import sys
import tempfile
from time import perf_counter

import tiktoken

from mcp_smoke import serve
from stdio_smoke import connect, prompt, write_model


TASKS = {
    "known": ("What is the default backend in settings.txt?", "sqlite"),
    "symbol": ("Which file defines the Backend trait?", "backend.rs"),
    "trace": ("List the sorted route names returned by all Backend implementations.",
              [f"route{i:02}" for i in range(12)]),
    "compare": ("Which files have RETRIES higher than 4? Sort the paths.",
                [f"client{i:02}.rs" for i in range(60) if i % 7 > 4]),
}
QUERIES = {
    "symbol": {"pattern": "Backend", "outputMode": "files", "limit": 1},
    "trace": {"pattern": "impl Backend for", "glob": "*.rs"},
    "compare": {"pattern": "const RETRIES", "glob": "*.rs"},
}
SCRIPTS = {
    "known": "read({'path':'settings.txt'})['text'].strip()",
    "symbol": "hits[0]['path']",
    "trace": "sorted([read({'path':h['path'],'offset':h['line'],'limit':4})['text'].split('\"')[1] for h in hits])",
    "compare": "[h['path'] for h in hits if int(h['text'].split('=')[1].strip(' ;')) > 4]",
}


def fixture(project):
    (project / "settings.txt").write_text("sqlite\n")
    (project / "backend.rs").write_text("pub trait Backend { fn route() -> &'static str; }\n")
    for i in range(60):
        code = f"pub const RETRIES: usize = {i % 7};\n"
        if i < 12:
            code += (f"impl Backend for Client{i} {{\n    fn route() -> &'static str {{\n"
                     f'        "route{i:02}"\n    }}\n}}\n')
        (project / f"client{i:02}.rs").write_text(code)


def strategy(task, mode, outputs):
    if mode == "explore":
        if outputs:
            return [], json.loads(outputs[0].splitlines()[0])
        prefix = f"hits = grep({QUERIES[task]!r})\n" if task in QUERIES else ""
        return [("explore", {"code": prefix + SCRIPTS[task]})], None
    if not outputs:
        if task == "known":
            return [("read", {"path": "settings.txt"})], None
        return [("grep", QUERIES[task])], None
    if task == "known":
        return [], outputs[0].split("\n\n")[1].strip()
    if task == "symbol":
        return [], outputs[0].split(":")[0]
    if task == "compare":
        return [], [path for path, retries in re.findall(r"(\w+\.rs):\d+: .*RETRIES.*= (\d+);", outputs[0])
                    if int(retries) > 4]
    if len(outputs) == 1:
        return [("read", {"path": path, "offset": int(line), "limit": 4})
                for path, line in re.findall(r"(\w+\.rs):(\d+): impl Backend", outputs[0])], None
    return [], sorted(re.findall(r'"(route\d+)"', "".join(outputs[1:])))


def compact(value):
    return json.dumps(value, separators=(",", ":"), ensure_ascii=False)


class Replay:
    def reply(self, path, body):
        assert path == "/v1/chat/completions"
        names = {tool["function"]["name"] for tool in body["tools"]}
        assert {"read", "grep", "explore"} <= names, "install Monty next to cupel-acp"
        outputs = [m["content"] for m in body["messages"] if m["role"] == "tool"]
        calls, answer = strategy(self.task, self.mode, outputs)
        delta = {"role": "assistant"}
        if calls:
            delta["tool_calls"] = [
                {"index": i, "id": f"call_{len(outputs)}_{i}", "type": "function",
                 "function": {"name": name, "arguments": compact(args)}}
                for i, (name, args) in enumerate(calls)
            ]
        else:
            delta["content"] = compact(answer)
        self.turns.append((body, delta))
        chunk = {"choices": [{"index": 0, "delta": delta, "finish_reason": "tool_calls" if calls else "stop"}]}
        return "text/event-stream", f"data: {compact(chunk)}\n\ndata: [DONE]\n\n".encode()


async def benchmark(binary, home, project, model):
    tokenizer = tiktoken.get_encoding("o200k_base")
    for task, (question, expected) in TASKS.items():
        samples = {"direct": [], "explore": []}
        for iteration in range(6):
            for mode in (samples if iteration % 2 else reversed(samples)):
                model.task, model.mode, model.turns = task, mode, []
                async with connect(binary, home, project) as request:
                    start = perf_counter()
                    reason, answer, _ = await prompt(request, project, question)
                    elapsed = (perf_counter() - start) * 1000
                success = reason == "end_turn" and json.loads(answer) == expected
                tokens = sum(len(tokenizer.encode_ordinary(compact(part)))
                             for turn in model.turns for part in turn)
                samples[mode].append((tokens, len(model.turns), elapsed, success))
        for mode, rows in samples.items():
            tokens, trips, ms, passed = zip(*rows)
            print(task, mode, median(tokens), median(trips), round(median(ms), 2), f"{sum(passed)}/{len(rows)}")
            assert all(passed), (task, mode, rows)


async def main(binary):
    model = Replay()
    with tempfile.TemporaryDirectory() as root, serve(model.reply) as port:
        home, project = Path(root).resolve() / "home", Path(root).resolve() / "project"
        home.mkdir()
        project.mkdir()
        fixture(project)
        write_model(home, port)
        await benchmark(binary, home, project, model)


if __name__ == "__main__":
    asyncio.run(asyncio.wait_for(main(Path(sys.argv[1]).resolve()), timeout=120))

"""Compare three tool strategies against one fixture. Inference is offline by default."""

import argparse
import asyncio
from contextlib import AsyncExitStack
from dataclasses import dataclass
import json
import os
from pathlib import Path
import platform
import ssl
from statistics import median
import tempfile
from time import perf_counter
from urllib.error import HTTPError
from urllib.parse import urlsplit
from urllib.request import build_opener, HTTPRedirectHandler, HTTPSHandler, ProxyHandler, Request

from mcp_smoke import make_tls, object_schema, serve
from stdio_smoke import connect, prompt, write_model


MODES = ("eager", "searchable", "code")
PAGE_SIZE = 20
REVISION_EXTENSION = "com.cupel/catalog-revision"
CATALOG_REVISION = "fixture-v1"
MAX_TURNS = 8
MAX_OUTPUT_TOKENS = 1024
SYSTEM = "Use the synthetic tracker tools to verify your answer. Return only the requested JSON object."
OWNERS = {"u73": "Ada", "u14": "Bo", "u92": "Lin"}
ISSUES = [
    {"id": f"CUPEL-{n}", "owner_id": owner, "priority": ("high" if n == 17 else "normal"),
     "title": f"Workspace review {n}",
     "notes": "Review the open workspace request and confirm the affected files before closing the issue."}
    for n, owner in enumerate(["u73", "u14", "u73", "u92", "u14", "u73"] * 4, start=1)
]
TASKS = {
    "lookup": ("What is the priority of tracker issue CUPEL-17? Return {\"priority\": ...}.",
               {"priority": "high"}),
    "join": ("Count all open tracker issues by owner name. Return a JSON object mapping names to counts.",
             {"Ada": 12, "Bo": 8, "Lin": 4}),
}
READS = {"lookup": ["get_issue"], "join": ["list_issues", "get_owners"]}


def compact(value):
    return json.dumps(value, separators=(",", ":"))


def function(name, description, parameters):
    return {"type": "function", "function": {"name": name, "description": description, "parameters": parameters}}


def catalog():
    def tool(name, description, inputs, outputs):
        return {"name": name, "description": description, "inputSchema": inputs, "outputSchema": outputs,
                "annotations": {"readOnlyHint": True}}

    issue = object_schema(id="string", owner_id="string", priority="string", title="string", notes="string")
    owner = object_schema(id="string", name="string")
    ids = {"type": "array", "items": {"type": "string"}}
    yield tool("get_issue", "Look up one issue by its exact ID, including priority.", object_schema(id="string"), issue)
    yield tool("list_issues", "List all open issues for a workload report.", object_schema(),
               {"type": "object", "additionalProperties": False, "required": ["issues"],
                "properties": {"issues": {"type": "array", "items": issue}}})
    yield tool("get_owners", "Resolve owner names from IDs for a workload report.",
               {"type": "object", "additionalProperties": False, "required": ["ids"], "properties": {"ids": ids}},
               {"type": "object", "additionalProperties": False, "required": ["owners"],
                "properties": {"owners": {"type": "array", "items": owner}}})
    distractors = [(action, resource) for resource in (
        "builds", "milestones", "labels", "comments", "deployments", "releases", "reviews", "repositories",
    ) for action in ("audit", "count", "export", "filter", "inspect", "summarize")]
    for action, resource in distractors[:47]:
        yield tool(f"{action}_{resource}", f"{action.capitalize()} {resource} by workspace and date range.",
                   object_schema(workspace="string", since="string", until="string"), object_schema(total="integer"))


class Fixture:
    def __init__(self, conditional_catalog):
        self.tools = {tool["name"]: tool for tool in catalog()}
        assert len(self.tools) == 50
        self.calls = []
        self.requests = []
        self.conditional_catalog = conditional_catalog

    def reply(self, path, request):
        assert path == "/mcp" and request["jsonrpc"] == "2.0", (path, request)
        method = request["method"]
        params = request["params"]
        condition = params.get("_meta", {}).get(REVISION_EXTENSION, {}).get("ifRevision")
        match method:
            case "server/discover":
                result = {"supportedVersions": ["2026-07-28"], "capabilities": {"tools": {}}}
                if self.conditional_catalog:
                    result["capabilities"]["extensions"] = {REVISION_EXTENSION: {"version": 1}}
            case "tools/list":
                unchanged = self.conditional_catalog and condition == CATALOG_REVISION and "cursor" not in params
                if unchanged:
                    result = {}
                else:
                    start = int(params.get("cursor", "0"))
                    end = start + PAGE_SIZE
                    result = {"tools": list(self.tools.values())[start:end]}
                    if end < len(self.tools):
                        result["nextCursor"] = str(end)
                if self.conditional_catalog:
                    result["_meta"] = {REVISION_EXTENSION: {"revision": CATALOG_REVISION, "unchanged": unchanged}}
            case "tools/call":
                assert condition is None or condition == CATALOG_REVISION, condition
                name = params["name"]
                args = params["arguments"]
                result = self.call(name, args)
                self.calls.append((name, not result.get("isError")))
            case method:
                raise ValueError(f"unexpected MCP method: {method}")
        body = compact({"jsonrpc": "2.0", "id": request["id"], "result": result}).encode()
        self.requests.append((method, len(body), "tools" in result))
        return "application/json", body

    def call(self, name, args):
        data = None
        if name == "get_issue":
            data = next((row for row in ISSUES if row["id"] == args.get("id")), None)
        elif name == "list_issues" and not args:
            data = {"issues": ISSUES}
        elif name == "get_owners":
            ids = args.get("ids")
            if isinstance(ids, list) and all(isinstance(key, str) and key in OWNERS for key in ids):
                data = {"owners": [{"id": key, "name": OWNERS[key]} for key in ids]}
        elif name in self.tools:
            data = {"total": 0}
        if data is None:
            return {"isError": True, "content": [{"type": "text", "text": "unknown tool or invalid arguments"}]}
        return {"structuredContent": data, "content": []}


class NoRedirect(HTTPRedirectHandler):
    def redirect_request(self, *args, **kwargs):
        return None


def post(opener, url, body, headers=None):
    request = Request(url, compact(body).encode(), {"Content-Type": "application/json", **(headers or {})})
    try:
        with opener.open(request, timeout=30) as response:
            return json.load(response)
    except HTTPError as error:
        raise RuntimeError(f"HTTP {error.code} from {urlsplit(url).hostname}") from None


def rpc_client(url, ca):
    opener = build_opener(ProxyHandler({}), NoRedirect(), HTTPSHandler(context=ssl.create_default_context(cadata=ca)))
    next_id = 0

    def rpc(method, params):
        nonlocal next_id
        next_id += 1
        response = post(opener, url, {"jsonrpc": "2.0", "id": next_id, "method": method, "params": params})
        assert response["id"] == next_id, response
        return response["result"]

    return rpc


def live_provider(api_base, model, key):
    opener = build_opener(ProxyHandler({}), NoRedirect())
    url = f"{api_base.rstrip('/')}/chat/completions"

    def complete(messages, tools):
        return post(opener, url, {"model": model, "messages": messages, "tools": tools,
                                  "max_completion_tokens": MAX_OUTPUT_TOKENS, "stream": False},
                    {"Authorization": f"Bearer {key}"})

    return complete


def tool_call(name, args, index):
    return {"id": f"bench_{index}", "type": "function", "function": {"name": name, "arguments": compact(args)}}


def scripted_provider(messages, tools):
    lookup = any(message["role"] == "user" and message["content"] == TASKS["lookup"][0] for message in messages)
    exposed = {tool["function"]["name"] for tool in tools}
    results = []
    for message in messages:
        if message["role"] == "tool":
            try:
                results.append(json.loads(message["content"]))
            except json.JSONDecodeError as error:
                raise ValueError(f"non-JSON tool result: {message['content']}") from error
    required = READS["lookup" if lookup else "join"]
    query = "priority" if lookup else "workload"
    call = None
    if "mcp" in exposed:
        if not results:
            call = tool_call("mcp", {"operation": "describe", "query": query}, 0)
        elif len(results) == 1:
            entries = results[0]["tools"]
            selected = [next(entry for entry in entries if f"_{wire}__" in entry["name"]) for wire in required]
            if lookup:
                script = f"{{'priority': {selected[0]['name']}({{'id': 'CUPEL-17'}})['data']['priority']}}"
            else:
                script = (f"issues = {selected[0]['name']}({{}})['data']['issues']\n"
                          "ids = sorted({row['owner_id'] for row in issues})\n"
                          f"owners = {selected[1]['name']}({{'ids': ids}})['data']['owners']\n"
                          "{owner['name']: sum(1 for row in issues if row['owner_id'] == owner['id']) for owner in owners}")
            call = tool_call("mcp", {"operation": "run", "server": selected[0]["server"],
                                     "revision": selected[0]["revision"], "code": script}, 1)
        else:
            answer = results[-1]
    elif not set(required) <= exposed:
        call = tool_call("search_tools", {"query": query}, 0)
    else:
        data = [result for result in results if "tools" not in result]
        if not data:
            call = tool_call(required[0], {"id": "CUPEL-17"} if lookup else {}, len(results))
        elif lookup:
            answer = {"priority": data[0]["priority"]}
        elif len(data) == 1:
            ids = sorted({row["owner_id"] for row in data[0]["issues"]})
            call = tool_call(required[1], {"ids": ids}, len(results))
        else:
            answer = {owner["name"]: sum(row["owner_id"] == owner["id"] for row in data[0]["issues"])
                      for owner in data[1]["owners"]}
    message = {"role": "assistant", "content": None, "tool_calls": [call]} if call else {
        "role": "assistant", "content": compact(answer),
    }
    return {"choices": [{"message": message, "finish_reason": "tool_calls" if call else "stop"}]}


@dataclass
class Sample:
    provider: object
    model: str
    turns: int = 0
    input_tokens: int | None = 0
    cached_input_tokens: int | None = 0
    stop: str | None = None

    def complete(self, messages, tools):
        if self.turns >= MAX_TURNS:
            raise RuntimeError("benchmark reached the model turn limit")
        response = self.provider(messages, tools)
        self.turns += 1
        if response.get("model", self.model) != self.model:
            raise RuntimeError("provider returned a different model; use its exact model ID")
        usage = response.get("usage") or {}
        self.input_tokens = accumulate(self.input_tokens, usage.get("prompt_tokens"))
        self.cached_input_tokens = accumulate(self.cached_input_tokens, (usage.get("prompt_tokens_details") or {}).get("cached_tokens"))
        choice, = response["choices"]
        return choice


def accumulate(total, tokens):
    return total + tokens if total is not None and type(tokens) is int and tokens >= 0 else None


def direct(mode, sample, rpc, question):
    rpc("server/discover", {})
    catalog = []
    params = {}
    while True:
        page = rpc("tools/list", params)
        catalog.extend(page["tools"])
        if not (cursor := page.get("nextCursor")):
            break
        params = {"cursor": cursor}
    available = {tool["name"]: function(tool["name"], tool["description"], tool["inputSchema"])
                 for tool in catalog}
    search = function("search_tools", "Find relevant tracker tools by keyword.", object_schema(query="string"))
    exposed = available.copy() if mode == "eager" else {"search_tools": search}
    messages = [{"role": "system", "content": SYSTEM}, {"role": "user", "content": question}]
    while sample.turns < MAX_TURNS:
        choice = sample.complete(messages, list(exposed.values()))
        message = choice["message"]
        calls = message.get("tool_calls") or []
        if not calls:
            return choice["finish_reason"], message.get("content") or ""
        messages.append({"role": "assistant", "content": message.get("content"), "tool_calls": calls})
        for call in calls:
            name = call["function"]["name"]
            try:
                args = json.loads(call["function"]["arguments"])
            except json.JSONDecodeError:
                args = None
            if name not in exposed or not isinstance(args, dict):
                result = {"error": "unknown tool or invalid arguments"}
            elif name == "search_tools":
                query = str(args.get("query", "")).casefold().split()
                hits = [tool for tool in available.values() if all(
                    word in str(tool["function"]).casefold() for word in query
                )][:6]
                exposed.update((tool["function"]["name"], tool) for tool in hits)
                result = {"tools": [tool["function"]["name"] for tool in hits]}
            else:
                reply = rpc("tools/call", {"name": name, "arguments": args})
                result = reply.get("structuredContent", reply)
            messages.append({"role": "tool", "tool_call_id": call["id"], "content": compact(result)})
    return "turn_limit", ""


def relay(sample, path, request):
    assert path == "/v1/chat/completions", path
    tools = [tool for tool in request["tools"] if tool["function"]["name"] == "mcp"]
    if not tools or "run" not in tools[0]["function"]["parameters"]["properties"]["operation"]["enum"]:
        raise RuntimeError("installed ACP did not advertise mcp.run; check its sibling worker")
    messages = [{"role": "system", "content": SYSTEM}]
    messages.extend(message for message in request["messages"] if message["role"] != "system")
    delta, reason = {"role": "assistant", "content": ""}, "stop"
    if sample.turns >= MAX_TURNS:
        sample.stop = "turn_limit"
    else:
        choice = sample.complete(messages, tools)
        message = choice["message"]
        calls = message.get("tool_calls") or []
        if any(call["function"]["name"] != "mcp" for call in calls):
            sample.stop = "unadvertised_tool"
        else:
            delta, reason = {"role": "assistant", "content": message.get("content")}, choice["finish_reason"]
            if calls:
                delta["tool_calls"] = [dict(call, index=index) for index, call in enumerate(calls)]
    chunk = {"choices": [{"index": 0, "delta": delta, "finish_reason": reason}]}
    return "text/event-stream", f"data: {compact(chunk)}\n\ndata: [DONE]\n\n".encode()


async def matrix(args, provider, report, root):
    fixture = Fixture(args.conditional_catalog)
    tls = make_tls(root)
    ca = (root / "ca.pem").read_text()
    current = None
    with serve(fixture.reply, tls) as mcp_port, serve(lambda path, req: relay(current, path, req)) as port:
        endpoint = f"https://127.0.0.1:{mcp_port}/mcp"
        home, project = root / "home", root / "project"
        home.mkdir()
        project.mkdir()
        grants = compact(list(fixture.tools))
        (home / "config.toml").write_text(f'''
[mcp]
default = ["tracker"]
[mcp.servers.tracker]
url = "{endpoint}"
auth = "none"
allow_read = {grants}
tls_ca_pem = """
{ca}"""
''')
        write_model(home, port)
        for round_number in range(args.rounds):
            for task, (question, expected) in TASKS.items():
                for mode in MODES[round_number % 3:] + MODES[:round_number % 3]:
                    async with AsyncExitStack() as stack:
                        for index in range(1 + args.warm_runs):
                            start = perf_counter()
                            calls_before = len(fixture.calls)
                            requests_before = len(fixture.requests)
                            current = Sample(provider, args.model)
                            if mode == "code":
                                if index == 0:
                                    request = await stack.enter_async_context(connect(args.acp, home, project))
                                reason, answer, _ = await asyncio.wait_for(
                                    prompt(request, project, question), timeout=MAX_TURNS * 32,
                                )
                                reason = current.stop or reason
                            else:
                                if index == 0:
                                    rpc = rpc_client(endpoint, ca)
                                reason, answer = direct(mode, current, rpc, question)
                            elapsed = perf_counter() - start
                            try:
                                selected = json.loads(answer)
                            except json.JSONDecodeError:
                                selected = None
                            attempts = fixture.calls[calls_before:]
                            requests = fixture.requests[requests_before:]
                            catalog_sizes = [size for method, size, _ in requests if method == "tools/list"]
                            order = (name for name, succeeded in attempts if succeeded)
                            report["samples"].append({
                                "task": task, "mode": mode, "phase": "warm" if index else "cold",
                                "round": round_number + 1, "sample": index + 1,
                                "correct": reason in ("stop", "end_turn") and selected == expected,
                                "verified_reads": all(name in order for name in READS[task]),
                                "answer": selected, "stop_reason": reason,
                                "model_turns": current.turns, "remote_calls": len(attempts),
                                "discovery_requests": sum(method == "server/discover" for method, _, _ in requests),
                                "catalog_requests": len(catalog_sizes), "catalog_reply_bytes": sum(catalog_sizes),
                                "catalog_pages": sum(has_tools for _, _, has_tools in requests),
                                "remote_tools": [name for name, _ in attempts],
                                "provider_input_tokens": current.input_tokens if current.turns else None,
                                "provider_cached_input_tokens": current.cached_input_tokens if current.turns else None,
                                "wall_ms": round(elapsed * 1000, 3),
                            })


def summarize(samples):
    result = {}
    for task in TASKS:
        result[task] = {}
        for phase in ("cold", "warm"):
            by_mode = result[task][phase] = {}
            for mode in MODES:
                rows = [row for row in samples if (row["task"], row["mode"], row["phase"]) == (task, mode, phase)]
                summary = by_mode[mode] = {"samples": len(rows), "correct": sum(row["correct"] for row in rows)}
                for metric in ("model_turns", "remote_calls", "discovery_requests", "catalog_requests",
                               "catalog_pages", "catalog_reply_bytes", "provider_input_tokens", "wall_ms"):
                    values = [row[metric] for row in rows]
                    summary[metric] = median(values) if values and all(value is not None for value in values) else None
    return result


def compare(summary, task):
    comparisons = {}
    for phase in ("cold", "warm"):
        test = summary[task][phase]["code"]
        for name in ("eager", "searchable"):
            baseline = summary[task][phase][name]
            comparisons[f"{phase}:{name}"] = {
                metric: test[metric] - baseline[metric] if None not in (test[metric], baseline[metric]) else None
                for metric in ("model_turns", "provider_input_tokens", "wall_ms")
            }
    return comparisons


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--acp", type=lambda path: Path(path).resolve(), required=True, help="installed cupel-acp")
    parser.add_argument("--output", type=Path, required=True, help="write a new JSON report")
    parser.add_argument("--conditional-catalog", action="store_true", help="advertise catalog revisions in the fixture")
    parser.add_argument("--live", action="store_true", help="allow potentially billable HTTPS inference")
    parser.add_argument("--api-base", help="OpenAI-compatible HTTPS base URL for --live")
    parser.add_argument("--model", help="exact provider model ID for --live")
    parser.add_argument("--rounds", type=int, default=1)
    parser.add_argument("--warm-runs", type=int, default=1, help="fresh conversations per warm client")
    args = parser.parse_args()
    if not 1 <= args.rounds <= 8 or not 1 <= args.warm_runs <= 8:
        parser.error("--rounds and --warm-runs must each be between 1 and 8")
    if not args.acp.is_file() or not os.access(args.acp, os.X_OK):
        parser.error("--acp must be an executable Cupel ACP frontend with an installed sibling worker")
    provider = scripted_provider
    if args.live:
        base = urlsplit(args.api_base or "")
        if base.scheme != "https" or not base.hostname or base.username is not None or base.query or base.fragment:
            parser.error("--live requires an HTTPS --api-base without userinfo, query, or fragment")
        key = os.environ.get("CUPEL_BENCHMARK_API_KEY")
        if not args.model or not key:
            parser.error("--live requires an exact --model and CUPEL_BENCHMARK_API_KEY in the environment")
        provider = live_provider(args.api_base, args.model, key)
    elif args.api_base or args.model:
        parser.error("--api-base and --model require explicit --live authorization")
    else:
        args.model = "scripted-offline"
    report = {
        "format": 1, "inference": "live" if args.live else "scripted", "model": args.model,
        "host": {"system": platform.system(), "release": platform.release(), "arch": platform.machine()},
        "tools": 50, "catalog_page_size": PAGE_SIZE, "conditional_catalog": args.conditional_catalog,
        "rounds": args.rounds, "warm_runs": args.warm_runs,
        "max_turns": MAX_TURNS, "max_output_tokens": MAX_OUTPUT_TOKENS,
        "system_prompt": SYSTEM,
        "prompts": {task: spec[0] for task, spec in TASKS.items()}, "samples": [],
    }
    with args.output.open("x", encoding="utf-8") as output:
        completed = False
        try:
            with tempfile.TemporaryDirectory(prefix="cupel-mcp-benchmark-") as temp:
                asyncio.run(matrix(args, provider, report, Path(temp).resolve()))
            completed = True
        finally:
            rows = report["samples"]
            summary = report["summary"] = summarize(rows)
            report["lookup_deltas_vs_direct"] = compare(summary, "lookup")
            join = report["join_deltas_vs_direct"] = compare(summary, "join")
            if not completed:
                gate = "incomplete"
            elif not args.live or any(row["provider_input_tokens"] is None for row in rows):
                gate = "pending_provider_evidence"
            elif all(row["correct"] and row["verified_reads"] for row in rows if row["task"] == "join") and all(
                delta["model_turns"] < 0 and delta["provider_input_tokens"] < 0 for delta in join.values()
            ):
                gate = "passed"
            else:
                gate = "failed"
            report["join_gate"] = gate
            json.dump(report, output, indent=2)
            output.write("\n")
    print(f"{len(rows)} samples written to {args.output}; join gate: {gate}")
    if not args.live and not all(
        row["correct"] and row["verified_reads"] and row["remote_tools"] == READS[row["task"]] for row in rows
    ):
        raise SystemExit(1)


if __name__ == "__main__":
    main()

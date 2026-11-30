"""Exercise MCP through ACP in a disposable install. Requires OpenSSL on PATH."""

import asyncio
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import ssl
import subprocess
import sys
import tempfile
import threading

from stdio_smoke import exchange, write_model


OWNER_ID = "owner-id-on-the-wire-only"
PRIVATE_NAME = "owner-name-on-the-wire-only"
SELECTED = {"owned": 41}
DONE = "MCP release smoke"


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *_args):
        pass

    def do_POST(self):
        try:
            request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            assert "Authorization" not in self.headers
            content_type, response = self.server.reply(self.path, request)
        except Exception as error:
            self.server.errors.append(error)
            self.send_error(500)
            return
        self.send_response(200)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(response)))
        self.end_headers()
        self.wfile.write(response)


@contextmanager
def serve(reply, tls=None):
    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        if tls is not None:
            server.socket = tls.wrap_socket(server.socket, server_side=True)
        server.reply = reply
        server.errors = []
        thread = threading.Thread(target=server.serve_forever)
        thread.start()
        try:
            yield server.server_port
        finally:
            server.shutdown()
            thread.join()
            if server.errors:
                raise RuntimeError(f"fixture rejected a request: {server.errors[0]}") from server.errors[0]


def make_tls(root):
    def openssl(*args):
        result = subprocess.run(["openssl", *args], cwd=root, capture_output=True, timeout=15)
        assert result.returncode == 0, result.stderr.decode()

    openssl("req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
            "-subj", "/CN=Cupel release fixture CA", "-keyout", "ca.key", "-out", "ca.pem",
            "-addext", "basicConstraints=critical,CA:TRUE", "-addext", "keyUsage=critical,keyCertSign",
            "-addext", "subjectKeyIdentifier=hash")
    openssl("req", "-newkey", "rsa:2048", "-nodes", "-subj", "/CN=127.0.0.1",
            "-keyout", "server.key", "-out", "server.csr")
    (root / "server.ext").write_text("subjectAltName=IP:127.0.0.1\nextendedKeyUsage=serverAuth\n"
                                     "authorityKeyIdentifier=keyid\nbasicConstraints=critical,CA:FALSE\n")
    openssl("x509", "-req", "-in", "server.csr", "-CA", "ca.pem", "-CAkey", "ca.key",
            "-set_serial", "1", "-days", "1", "-extfile", "server.ext", "-out", "server.pem")
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(root / "server.pem", root / "server.key")
    return context


def object_schema(**fields):
    return {"type": "object", "additionalProperties": False, "required": list(fields),
            "properties": {name: {"type": kind} for name, kind in fields.items()}}


def mcp_reply(path, request, calls):
    assert path == "/mcp", f"another registration trusted the CA: {path}"
    assert request["jsonrpc"] == "2.0", request
    match request["method"]:
        case "server/discover":
            result = {"supportedVersions": ["2026-07-28"], "capabilities": {"tools": {}}}
        case "tools/list":
            result = {"tools": [
                {"name": name, "inputSchema": inputs, "outputSchema": outputs,
                 "annotations": {"readOnlyHint": True}}
                for name, inputs, outputs in [
                    ("get_issue", object_schema(), object_schema(owner_id="string")),
                    ("get_owner", object_schema(id="string"), object_schema(owned="integer", name="string")),
                ]
            ]}
        case "tools/call":
            name, args = (request["params"][key] for key in ("name", "arguments"))
            calls.append((name, args))
            if name == "get_issue":
                assert args == {}, args
                data = {"owner_id": OWNER_ID}
            else:
                assert (name, args) == ("get_owner", {"id": OWNER_ID}), (name, args)
                data = {"owned": 41, "name": PRIVATE_NAME}
            result = {"structuredContent": data, "content": []}
        case method:
            raise AssertionError(f"unexpected MCP method: {method}")
    return "application/json", json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}).encode()


def inference_reply(path, request, mode, responses):
    assert path == "/v1/chat/completions", path
    assert not any(value in json.dumps(request) for value in (OWNER_ID, PRIVATE_NAME))
    available = mode == "available"
    tools = {tool["function"]["name"]: tool["function"] for tool in request["tools"]}
    assert "mcp" in tools, f"{mode}: MCP was not advertised"
    operations = tools["mcp"]["parameters"]["properties"]["operation"]["enum"]
    assert operations == (["describe", "run"] if available else ["describe"]), (mode, operations)
    arguments = None
    index = len(responses)
    if index == 0:
        arguments = {"operation": "describe", "query": ""}
    elif index == 1:
        description = json.loads(request["messages"][-1]["content"])
        entries = description["tools"]
        assert len(entries) == 2 and all(tool["server"] == "tracker" for tool in entries), entries
        names = {}
        for wire in ("get_issue", "get_owner"):
            entry, = (tool for tool in entries if f"_{wire}__" in tool["name"])
            assert f"def {entry['name']}(" in description["python"], description
            names[wire] = entry["name"]
        revisions = {tool.get("revision") for tool in entries}
        revision, = revisions
        if available:
            assert revision, entries
            code = (f"issue = {names['get_issue']}({{}})['data']\n"
                    f"owner = {names['get_owner']}({{'id': issue['owner_id']}})['data']\n"
                    "{'owned': owner['owned']}")
        else:
            assert revision is None, entries
            code = "print(42)\n42"
        arguments = {"operation": "run", "server": "tracker", "revision": revision or "unavailable", "code": code}
    else:
        assert index == 2, index
        message = request["messages"][-1]
        assert message["role"] == "tool", message
        if available:
            assert message["content"] == json.dumps(SELECTED, separators=(",", ":")), message
        else:
            assert "MCP code execution requires a compatible Monty worker" in message["content"], message
    responses.append(index)
    if arguments is None:
        delta, reason = {"role": "assistant", "content": DONE}, "stop"
    else:
        call = {"index": 0, "id": f"fixture_{index}", "type": "function",
                "function": {"name": "mcp", "arguments": json.dumps(arguments)}}
        delta, reason = {"role": "assistant", "tool_calls": [call]}, "tool_calls"
    chunk = {"choices": [{"index": 0, "delta": delta, "finish_reason": reason}]}
    return "text/event-stream", f"data: {json.dumps(chunk)}\n\ndata: [DONE]\n\n".encode()


def scenario(binary, root, mode, tls, ca):
    root.mkdir()
    home, project, tools = (root / name for name in ("home", "project", "tools"))
    for directory in (home, project, tools):
        directory.mkdir()
    fallback = tools / "fallback-invoked"
    for name in ("python", "python3", "bash"):
        trap = tools / name
        trap.write_text(f'#!/bin/sh\ntouch "{fallback}"\nexit 1\n')
        trap.chmod(0o755)
    calls = []
    responses = []
    with serve(lambda path, request: mcp_reply(path, request, calls), tls) as mcp_port:
        (home / "config.toml").write_text(f'''
[mcp]
default = ["tracker", "no-ca"]
[mcp.servers.tracker]
url = "https://127.0.0.1:{mcp_port}/mcp"
auth = "none"
allow_read = ["get_issue", "get_owner"]
tls_ca_pem = """
{ca}"""
[mcp.servers.no-ca]
url = "https://127.0.0.1:{mcp_port}/untrusted"
auth = "none"
''')
        with serve(lambda path, request: inference_reply(path, request, mode, responses)) as port:
            write_model(home, port)
            notifications = asyncio.run(asyncio.wait_for(exchange(
                binary, home, project, expected=DONE, path=f"{tools}{os.pathsep}{os.defpath}",
            ), timeout=30))
    assert len(responses) == 3, (mode, responses)
    assert not any(value in json.dumps(notifications) for value in (OWNER_ID, PRIVATE_NAME))
    expected_calls = [("get_issue", {}), ("get_owner", {"id": OWNER_ID})] if mode == "available" else []
    assert calls == expected_calls, (mode, calls)
    assert not fallback.exists(), f"{mode}: Cupel invoked a fallback interpreter"


def main():
    binary, worker = (Path(arg).resolve() for arg in sys.argv[1:])
    assert worker.is_file() and worker.parent == binary.parent, (binary, worker)
    with tempfile.TemporaryDirectory(prefix="cupel-mcp-smoke-") as directory:
        root = Path(directory).resolve()
        tls = make_tls(root)
        ca = (root / "ca.pem").read_text()
        scenario(binary, root / "available", "available", tls, ca)
        with tempfile.TemporaryDirectory(dir=worker.parent) as backup:
            saved = Path(backup) / worker.name
            worker.rename(saved)
            try:
                scenario(binary, root / "missing", "missing", tls, ca)
                worker.write_text("#!/bin/sh\necho 'monty-runtime 0.0.0'\n")
                worker.chmod(0o755)
                scenario(binary, root / "mismatched", "mismatched", tls, ca)
            finally:
                saved.replace(worker)
    print("PASS: installed ACP discovered its sibling worker, joined two reads, and denied runs without a compatible worker")


if __name__ == "__main__":
    main()

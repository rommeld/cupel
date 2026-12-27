"""Measure editor paint and first-request readiness with isolated fixtures."""

import argparse
import codecs
import importlib.util
import json
import math
from pathlib import Path
import platform
import re
import socket
import statistics
import sys
import tempfile
import time
import unicodedata

spec = importlib.util.spec_from_file_location(
    "installation_probe", Path(__file__).with_name("probe-macos-installation.py"))
probe = importlib.util.module_from_spec(spec)
spec.loader.exec_module(probe)

MCP = '''\
import json, socket, sys, time

delay = sys.argv[1]
for line in sys.stdin:
    request = json.loads(line)
    method = request["method"]
    if method == "server/discover":
        if not delay.startswith("gate:"):
            time.sleep(float(delay))
        result = {"supportedVersions": ["2026-07-28"], "capabilities": {"tools": {}}}
    elif method == "initialize":
        time.sleep(float(delay))
        result = {"protocolVersion": request["params"]["protocolVersion"],
                  "serverInfo": {"name": "Fixture"}, "capabilities": {"tools": {}}}
    elif method == "notifications/initialized":
        continue
    elif method == "tools/list":
        if delay.startswith("gate:"):
            with socket.create_connection(("127.0.0.1", int(delay[5:])), timeout=10) as gate:
                gate.recv(1)
        result = {"tools": [{"name": "fixture_lookup", "inputSchema": {"type": "object"},
                             "annotations": {"readOnlyHint": True}}]}
    else:
        raise ValueError(method)
    print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}), flush=True)
'''
TERMINAL_TOKEN = re.compile(
    r"\x1b\[([0-?]*)[ -/]*([@-~])|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)"
    r"|[^\x00-\x1f\x7f]+|[\x00-\x1a\x1c-\x1f\x7f]"
)
REPLY = "fixture responded"
SKILL = "startup fixture skill description"


class Screen:
    """Apply the cursor-addressed frame diffs emitted by the benchmark TUI."""

    def __init__(self, watch=None):
        self.decoder = codecs.getincrementaldecoder("utf-8")(errors="replace")
        self.pending = ""
        self.watch = watch
        self.seen_watch = False
        self.clear()

    def clear(self):
        self.rows = [[" "] * 120 for _ in range(35)]
        self.row = self.column = 0

    def __contains__(self, text):
        return any(text in "".join(row) for row in self.rows)

    def feed(self, chunk):
        data = self.pending + self.decoder.decode(chunk)
        offset = 0
        while match := TERMINAL_TOKEN.match(data, offset):
            offset = match.end()
            token = match[0]
            params, command = match.groups()
            if command in ("H", "f"):
                row, _, column = params.partition(";")
                self.row = min(len(self.rows) - 1, max(0, int(row or 1) - 1))
                self.column = min(len(self.rows[0]) - 1, max(0, int(column or 1) - 1))
            elif (command, params) in (("h", "?1049"), ("l", "?1049"), ("J", "2")):
                self.clear()
            elif token == "\r":
                self.column = 0
            elif token == "\n":
                self.row = min(len(self.rows) - 1, self.row + 1)
            elif token[0] >= " " and token != "\x7f":
                row = self.rows[self.row]
                for char in token:
                    if self.column >= len(row):
                        break  # ratatui positions the cursor explicitly for the next row
                    if unicodedata.combining(char):
                        if self.column:
                            row[self.column - 1] += char
                        continue
                    row[self.column] = char
                    self.column += 1
                    if unicodedata.east_asian_width(char) in ("W", "F") and self.column < len(row):
                        row[self.column] = " "
                        self.column += 1
                if self.watch and not self.seen_watch:
                    self.seen_watch = self.watch in "".join(row)
        self.pending = data[offset:]


class Inference(probe.Inference):
    def do_GET(self):
        probe.require(self.path == "/api/tags", f"unexpected GET {self.path}")
        time.sleep(self.server.ollama_delay)
        body = b'{"models":[{"name":"fixture"},{"name":"fixture-ollama"}]}'
        self.send_response(200)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        try:
            self.wfile.write(body)
        except (BrokenPipeError, ConnectionResetError):
            pass  # The editor may quit before the optional probe finishes.

    def check_request(self, body):
        self.server.arrivals.append(time.monotonic())
        if self.server.default_profile:
            tools = [tool["function"]["name"] for tool in body["tools"]]
            probe.require(tools == ["code"], f"expected only code, got {tools}")
            return
        probe.require(any(message["role"] in ("system", "developer") and SKILL in message["content"]
                          for message in body["messages"]), "first request is missing the configured skill")


def make_history(home, workspace, count, size):
    slug = re.sub(r"[^a-zA-Z0-9_-]", "-", str(workspace))
    directory = home / "sessions" / slug
    directory.mkdir(parents=True)
    tail = json.dumps({"kind": "fixture", "timestamp": 0, "payload": "x" * (size - 80)})
    opening = json.dumps({"role": "user", "timestamp": 0, "content": "opening prompt fixture"})
    for i in range(count):
        key = f"history-{i}"
        header = {"version": 1, "sessionId": key, "cwd": str(workspace), "model": "fixture",
                  "startedAt": i}
        (directory / f"{key}.jsonl").write_text(f"{json.dumps(header)}\n{opening}\n{tail}\n")


def configure_mcp(home, script, delay, name="fixture"):
    command = json.dumps(sys.executable)
    argv = json.dumps([str(script), str(delay)])
    (home / "config.toml").write_text(
        f'[mcp]\ndefault = ["{name}"]\n[mcp.servers.{name}]\ncommand = {command}\nargs = {argv}\n')


def check(binary, root, scenario):
    home = root / "home"
    workspace = root / "workspace"
    home.mkdir()
    workspace.mkdir()
    script = root / "mcp.py"
    script.write_text(MCP)
    prompt = b"startup-check-prompt"
    second = b"queued-second-prompt"
    draft = b"draft-kept-during-discovery"
    with probe.loopback(Inference) as server, socket.create_server(("127.0.0.1", 0)) as gate:
        probe.configure(home, server, [workspace])
        skills = home / "skills" / "startup-fixture"
        skills.mkdir(parents=True)
        (skills / "SKILL.md").write_text(f"---\nname: startup-fixture\ndescription: {SKILL}\n---\n")
        delay = f"gate:{gate.getsockname()[1]}"
        for text, reply in [(prompt, REPLY), (second, "second fixture response")]:
            server.scripts[text.decode()] = ([], reply)
            server.operations[text.decode()] = ["describe", "call"]
        server.default_profile = False
        server.arrivals = []
        gate.settimeout(5)
        if scenario == "reload":
            check_reload(binary, home, workspace, script, gate, delay)
            return

        configure_mcp(home, script, delay)
        log = workspace / "hooks.jsonl"
        for event in ("session-start", "user-prompt-submit"):
            hook = workspace / ".cupel" / "hooks" / event / "log"
            hook.parent.mkdir(parents=True)
            hook.write_text('#!/bin/sh\ncat >> hooks.jsonl\nprintf "\\n" >> hooks.jsonl\n')
            hook.chmod(0o700)
        for dispatch in (True, False):
            screen = Screen()
            with probe.open_terminal(binary, home, workspace, observe=screen.feed, direct_tools=True) as term:
                child, pending, wait_for, write, editor_ready, _ = term
                wait_for(editor_ready, "raw editor while MCP is blocked", timeout=4)
                with gate.accept()[0] as connection:
                    def visible(text):
                        return text.decode() in screen

                    write(prompt)
                    wait_for(lambda: visible(prompt), "unsubmitted prompt to appear", timeout=4)
                    pending.clear()
                    write(b"\r")
                    wait_for(lambda: visible(b"Connecting MCP servers"), "early submission wait", timeout=4)
                    pending.clear()
                    write(second + (b"\r" if dispatch else b"\x1b[13;5u"))
                    prefix = b"Follow-up: " if dispatch else b"Steer now: "
                    wait_for(lambda: visible(prefix + second), "second submission queued", timeout=4)
                    if dispatch:
                        pending.clear()
                        write(draft)
                        wait_for(lambda: visible(draft), "editing during the wait", timeout=4)
                        probe.require(not server.arrivals, "request started before discovery")
                        connection.sendall(b"1")
                        wait_for(lambda: visible(b"second fixture response") or server.errors,
                                 "reply to queued prompt", timeout=4)
                        probe.require(not server.errors, str(server.errors))
                        wait_for(lambda: b"\x1b]7501;state=done:" in pending, "turn completion", timeout=4)
                        pending.clear()
                        write(b"\x01!")  # Home, then insert before the existing draft.
                        wait_for(lambda: visible(b"!" + draft), "draft retained after discovery", timeout=4)
                    else:
                        pending.clear()
                        write(b"\x1b")
                        wait_for(lambda: visible(prompt) and visible(second), "Esc restores both prompts", timeout=4)
                        connection.sendall(b"1")
                        wait_for(lambda: visible(b"fixture [Local MCP server]"), "discovery after Esc", timeout=4)
                    write(b"\x03")
                    wait_for(lambda: child.poll() is not None, "clean exit", timeout=1.5)
                    probe.require(child.returncode == 0, f"exit={child.returncode}")
            events = [(event["event"], event.get("prompt"))
                      for event in map(json.loads, log.read_text().splitlines())] if log.exists() else []
            expected = ([("session-start", None), ("user-prompt-submit", prompt.decode()),
                         ("user-prompt-submit", second.decode())] if dispatch else [])
            probe.require(events == expected, f"expected hooks {expected!r}, got {events!r}")
            log.unlink(missing_ok=True)
        probe.require(len(server.arrivals) == 2, f"expected two requests, got {len(server.arrivals)}")


def check_reload(binary, home, workspace, script, gate, delay):
    for finish in (True, False):
        configure_mcp(home, script, delay, "stale-fixture")
        screen = Screen(watch="stale-fixture")
        with probe.open_terminal(binary, home, workspace, observe=screen.feed, direct_tools=True) as term:
            child, pending, wait_for, write, editor_ready, _ = term
            wait_for(editor_ready, "raw editor before reload", timeout=4)
            with gate.accept()[0] as stale:
                configure_mcp(home, script, delay, "fresh-fixture")
                pending.clear()
                write(b"/hot-reload")
                wait_for(lambda: "/hot-reload" in screen, "reload command typed", timeout=4)
                write(b"\r")
                with gate.accept()[0] as replacement:
                    stale.settimeout(2)
                    probe.require(stale.recv(1) == b"", "reload did not cancel old discovery")
                    pending.clear()
                    draft = b"editing-during-replacement"
                    write(draft)
                    wait_for(lambda: draft.decode() in screen, "editor during replacement discovery", timeout=4)
                    if finish:
                        replacement.sendall(b"1")
                        wait_for(lambda: "fresh-fixture" in screen, "replacement MCP status", timeout=4)
                    write(b"\x03")
                    wait_for(lambda: child.poll() is not None, "clean exit during reload", timeout=1.5)
                    probe.require(child.returncode == 0, f"exit={child.returncode}")
        probe.require(not screen.seen_watch, "old MCP discovery result was installed")


def measure(binary, home, workspace, server, marker, ollama):
    server.scripts[marker] = ([], REPLY)
    server.arrivals = []
    server.ollama_delay = ollama
    env = {"OLLAMA_HOST": f"http://127.0.0.1:{server.server_port}"}
    screen = Screen()
    with probe.open_terminal(binary, home, workspace, env=env, observe=screen.feed) as term:
        child, pending, wait_for, write, editor_ready, started = term
        wait_for(editor_ready, "raw editor with echo off")
        pending.clear()
        write(marker.encode())
        wait_for(lambda: marker in screen, "editor to paint unsubmitted text")
        first_input = time.monotonic()
        pending.clear()
        submitted = time.monotonic()
        write(b"\r")
        wait_for(lambda: REPLY in screen or server.errors, "first fixture response")
        probe.require(not server.errors, str(server.errors))
        write(b"\x04")
        wait_for(lambda: child.poll() is not None, "clean exit")
        probe.require(child.returncode == 0, f"exit={child.returncode}")
    probe.require(len(server.arrivals) == 1, f"expected one request, got {len(server.arrivals)}")
    (arrival,) = server.arrivals
    return tuple((end - start) * 1000 for end, start in
                 [(first_input, started), (arrival, started), (arrival, submitted)])


def run(args, root):
    cases = [
        ("control", False, 0, 0),
        ("large history", True, 0, 0),
        ("delayed MCP", False, args.mcp_delay, 0),
        ("history + MCP", True, args.mcp_delay, 0),
        ("history + MCP + stalled Ollama", True, args.mcp_delay, 0.4),
    ]
    script = root / "mcp.py"
    script.write_text(MCP)
    print(f"{platform.platform()} · {args.binary} · 120×35 PTY · {args.runs} measured launches/case")
    print("Case                               Editor (ms)      Request (ms)      Submit → request (ms)")
    print("                                   median / p95     median / p95      median / p95")
    with probe.loopback(Inference) as server:
        server.default_profile = True
        for case, (label, history, mcp, ollama) in enumerate(cases):
            home = root / f"home-{case}"
            workspace = root / f"workspace-{case}"
            home.mkdir()
            workspace.mkdir()
            probe.configure(home, server, [workspace])
            skills = home / "skills" / "startup-fixture"
            skills.mkdir(parents=True)
            (skills / "SKILL.md").write_text(f"---\nname: startup-fixture\ndescription: {SKILL}\n---\n")
            if history:
                make_history(home, workspace, args.history_count, args.history_bytes)
            if mcp:
                configure_mcp(home, script, mcp)
            samples = [measure(args.binary, home, workspace, server, f"startup{case}mark{i}", ollama)
                       for i in range(args.runs + 1)][1:]  # One warm-up launch per case.
            columns = [f"{statistics.median(values):7.1f} / {sorted(values)[math.ceil(.95 * len(values)) - 1]:7.1f}"
                       for values in zip(*samples)]
            print(f"{label:<33}" + "  ".join(columns), flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path, help="path to the release or installed cupel executable")
    parser.add_argument("--check", nargs="?", const="all", choices=("all", "hooks", "reload"),
                        help="check early submission and reload with gated MCP")
    parser.add_argument("--runs", type=int, default=20)
    parser.add_argument("--mcp-delay", type=float, default=1.25, help="seconds, below discovery timeout")
    parser.add_argument("--history-count", type=int, default=433)
    parser.add_argument("--history-bytes", type=int, default=590_000)
    args = parser.parse_args()
    if args.runs < 1 or args.history_count < 1 or args.history_bytes < 100 or not 0 < args.mcp_delay < 2:
        parser.error("use positive run/history counts, history bytes ≥100, and 0 < MCP delay < 2 s")
    args.binary = args.binary.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="cupel-startup-") as directory:
        root = Path(directory).resolve()
        if args.check:
            for scenario in (("hooks", "reload") if args.check == "all" else (args.check,)):
                fixture = root / scenario
                fixture.mkdir()
                check(args.binary, fixture, scenario)
        else:
            run(args, root)


if __name__ == "__main__":
    main()

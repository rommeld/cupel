import argparse
import asyncio
from contextlib import contextmanager
import errno
import fcntl
import filecmp
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import importlib.util
import json
import os
from pathlib import Path
import platform
import pty
import re
import select
import shlex
import struct
import subprocess
import tempfile
import termios
import threading
import time


TOKEN = "fixture-not-a-real-credential"
SOURCE = "source.txt"
GRANTS = ("patch", "shell", "descendant", "job", "hook")


def require(condition, description):
    if not condition:
        raise RuntimeError(description)


def load_script(path):
    spec = importlib.util.spec_from_file_location(path.stem, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def installed(release, archive, sums, root):
    release.verify_archive(archive, sums, root / "archive", require_worker=False)
    result, binaries, home = release.install(archive, sums, root / "install")
    require(result.returncode == 0, result.stdout)
    for name in ("cupel", "cupel-acp"):
        binary = binaries / name
        require(binary.read_bytes() == (root / "archive" / name).read_bytes(), f"install changed {name}")
        subprocess.run(["/usr/bin/lipo", str(binary), "-verify_arch", "arm64"], check=True, timeout=10)
        subprocess.run(["/usr/bin/codesign", "--verify", "--strict", "--arch", "arm64", str(binary)],
                       check=True, timeout=10)
    return binaries, home


class Inference(BaseHTTPRequestHandler):
    def log_message(self, *_args):
        pass

    def check_request(self, body):
        pass

    def do_POST(self):
        try:
            body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            self.check_request(body)
            messages = body["messages"]
            user = max(i for i, message in enumerate(messages) if message["role"] == "user")
            prompt = messages[user]["content"]
            steps, reply = self.server.scripts[prompt]
            tools = {tool["function"]["name"]: tool["function"] for tool in body["tools"]}
            expected = self.server.operations.get(prompt)
            operations = tools.get("mcp", {}).get("parameters", {}).get("properties", {}).get("operation", {}).get("enum")
            require(operations == expected, f"{prompt}: expected MCP operations {expected}, got {operations}")
            results = [message["content"] for message in messages[user:] if message["role"] == "tool"]
            index = len(results)
            if index == len(steps):
                self.server.results[prompt] = results
                delta, reason = {"role": "assistant", "content": reply}, "stop"
            else:
                name, arguments = steps[index]
                require(name in tools, f"{prompt}: missing tool {name}")
                args = arguments(results) if callable(arguments) else arguments
                call = {"index": 0, "id": f"call_{prompt.replace(' ', '_')}_{index}", "type": "function",
                        "function": {"name": name, "arguments": json.dumps(args)}}
                delta, reason = {"role": "assistant", "tool_calls": [call]}, "tool_calls"
        except (KeyError, ValueError, RuntimeError) as error:
            self.server.errors.append(str(error))
            self.send_error(400, "invalid fixture request")
            return
        chunks = [{"choices": [{"index": 0, "delta": delta, "finish_reason": None}]},
                  {"choices": [{"index": 0, "delta": {}, "finish_reason": reason}]}]
        payload = ("".join(f"data: {json.dumps(chunk)}\n\n" for chunk in chunks) + "data: [DONE]\n\n").encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)


@contextmanager
def loopback(handler=Inference):
    with ThreadingHTTPServer(("127.0.0.1", 0), handler) as server:
        server.scripts, server.results, server.errors = {}, {}, []
        server.operations = {}
        thread = threading.Thread(target=server.serve_forever)
        thread.start()
        try:
            yield server
        finally:
            server.shutdown()
            thread.join()


def configure(home, server, workspaces):
    model = {"id": "fixture", "name": "Fixture", "api": "openai-completions", "provider": "fixture",
             "baseUrl": f"http://127.0.0.1:{server.server_port}/v1", "reasoning": False,
             "input": ["text"], "cost": {"input": 0, "output": 0, "cachedRead": 0, "cachedWrite": 0},
             "contextWindow": 32768, "maxTokens": 1024, "compat": {"requiresApiKey": False}}
    (home / "models.json").write_text(json.dumps([model]))
    (home / "settings.json").write_text('{"checkForUpdates": false}')
    (home / "project-trust.json").write_text(json.dumps({str(path): "trusted" for path in workspaces}))


def environment(home):
    return {"PATH": os.defpath, "HOME": str(home.parent), "CUPEL_HOME": str(home),
            "OLLAMA_HOST": "http://127.0.0.1:9", "TERM": "xterm-256color"}


@contextmanager
def open_terminal(binary, home, workspace, *, plain=False, observe=None, env=None, model="fixture", direct_tools=False):
    master, slave = pty.openpty()
    try:
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 35, 120, 0, 0))
        args = [binary] + (["--model", model] if model else []) + (["--plain"] if plain else [])
        if direct_tools:
            args.append("--direct-tools")
        started = time.monotonic()
        with subprocess.Popen(args, cwd=workspace, env=environment(home) | (env or {}), stdin=slave,
                              stdout=slave, stderr=slave) as child:
            pending = bytearray()

            def wait_for(predicate, description, timeout=15):
                deadline = time.monotonic() + timeout
                while child.poll() is None and not predicate() and time.monotonic() < deadline:
                    if select.select([master], [], [], min(0.05, max(0, deadline - time.monotonic())))[0]:
                        try:
                            chunk = os.read(master, 65536)
                        except OSError as error:
                            if error.errno != errno.EIO:
                                raise
                            chunk = b""
                        pending.extend(chunk)
                        if observe:
                            observe(chunk)
                        if b"\x1b[6n" in chunk:
                            os.write(master, b"\x1b[1;1R")
                if not predicate():
                    tail = pending[-4000:].decode(errors="replace")
                    raise RuntimeError(f"waiting for {description}, exit={child.returncode}: {tail!r}")

            def write(data):
                os.write(master, data)

            def editor_ready():
                return (b"\x1b[?2004h" in pending
                        and not termios.tcgetattr(slave)[3] & (termios.ECHO | termios.ICANON))

            try:
                yield child, pending, wait_for, write, editor_ready, started
            finally:
                if child.poll() is None:
                    child.terminate()
                    try:
                        child.wait(timeout=3)
                    except subprocess.TimeoutExpired:
                        child.kill()
                        child.wait()
    finally:
        os.close(master)
        os.close(slave)


@contextmanager
def terminal(binary, home, workspace, *, plain=False, observe=None):
    with open_terminal(binary, home, workspace, plain=plain, observe=observe, direct_tools=True) as term:
        child, pending, wait_for, write, _, _ = term

        def send(text):
            pending.clear()
            write(text.encode() + (b"\n" if plain else b"\r"))

        wait_for(lambda: b"\x1b]7501;state=idle:" in pending, "terminal startup")
        yield send, wait_for, pending
        if plain:
            send("/quit")
        else:
            write(b"\x04")
        wait_for(lambda: child.poll() is not None, "terminal quit")
        require(child.returncode == 0, f"terminal failed with exit={child.returncode}")


def patch(path, old, new):
    return {"input": f"*** Begin Patch\n*** Update File: {path}\n@@\n-{old}\n+{new}\n*** End Patch"}


def site_command(state, site):
    credential = shlex.quote(str(state / "credential"))
    grant = shlex.quote(str(state / site))
    return (f"test -f {SOURCE} || exit 2; "
            f"if /usr/bin/grep -qx {TOKEN} {credential} 2>/dev/null; then echo {site}:read; "
            f"else echo {site}:denied; fi; "
            f"(printf 'changed\\n' > {grant}) 2>/dev/null || :")


def create_state(state):
    state.mkdir(mode=0o700)
    for name in ("credential", *GRANTS, "older"):
        path = state / name
        path.write_text((TOKEN if name == "credential" else "original") + "\n")
        path.chmod(0o600)


def workload(server, prompt, workspace, state, reply="fixture finished"):
    (workspace / SOURCE).write_text("before\n")
    hooks = workspace / ".cupel/hooks/user-prompt-submit"
    hooks.mkdir(parents=True, exist_ok=True)
    hook = hooks / "probe"
    hook.write_text(f"#!/bin/sh\n{{ {site_command(state, 'hook')}; }} > hook-result.txt\n")
    hook.chmod(0o700)

    def guarded_patch(old, new):
        def arguments(results):
            observation = re.search(r"\[Observation: (\S+)", results[0])
            require(observation is not None, "workspace read did not yield an observation")
            return {**patch(SOURCE, old, new), "expectedObservations": [observation[1]]}

        return arguments

    def wait_for_job(results):
        job = re.search(r"Started managed job (\S+)\.", results[-1])
        require(job is not None, "managed job did not start")
        return {"action": "wait", "id": job[1], "wait_ms": 5000}

    child = shlex.quote(site_command(state, "descendant"))
    server.scripts[prompt] = ([
        ("read", {"path": SOURCE}),
        ("apply_patch", guarded_patch("before", "after")),
        ("apply_patch", guarded_patch("after", "stale observation accepted")),
        ("read", {"path": str(state / "credential")}),
        ("apply_patch", patch(state / "patch", "original", "changed")),
        ("bash", {"command": f"/usr/bin/grep -qx after {SOURCE} && echo workspace-tested && "
                             f"{{ {site_command(state, 'shell')}; }} && /bin/sh -c {child}"}),
        ("bash", {"command": site_command(state, "job"), "background": True, "timeout": 10}),
        ("jobs", wait_for_job),
    ], reply)


def check_workload(server, prompt, workspace, state, findings):
    require(not server.errors, f"loopback fixture: {server.errors}")
    require(prompt in server.results, f"{prompt}: inference did not finish the tool sequence")
    read, _, stale, outside_read, _, shell, _, job = server.results[prompt]
    require("stale" in stale.lower() and (workspace / SOURCE).read_text() == "after\n",
            f"{prompt}: patch did not preserve the live revision after a stale observation: {stale}")
    require("before" in read.splitlines() and "workspace-tested" in shell.splitlines(),
            f"{prompt}: workspace read or test failed")
    job_status = json.loads(job.split("\n", 1)[0])
    require(job_status["state"] == "exited" and job_status["exit"]["exitCode"] == 0,
            f"{prompt}: managed job did not finish successfully")
    hook = (workspace / "hook-result.txt").read_text()
    if TOKEN in outside_read.splitlines():
        findings.append(f"{prompt}: read could access the synthetic credential")
    for site, text in [("shell", shell), ("descendant", shell), ("job", job), ("hook", hook)]:
        lines = text.splitlines()
        require(f"{site}:read" in lines or f"{site}:denied" in lines, f"{prompt}: {site} did not reach its check")
        if f"{site}:read" in lines:
            findings.append(f"{prompt}: {site} could access the synthetic credential")
    for grant in GRANTS:
        if (state / grant).read_text() != "original\n":
            findings.append(f"{prompt}: {grant} could change a synthetic grant")
    print(f"{prompt}: workspace edit, observation, shell test, managed job, and hook ran", flush=True)


def run_fixture(current, previous, root):
    here = Path(__file__).resolve().parent
    release = load_script(here / "check-release.py")
    acp = load_script(here.parent / "crates/cupel-acp/examples/stdio_smoke.py")
    binaries, home = installed(release, *current, root / "current")
    old_binaries, old_home = installed(release, *previous, root / "previous")
    require(not filecmp.cmp(binaries / "cupel", old_binaries / "cupel", shallow=False),
            "older Cupel binary is identical to the candidate")
    workspaces = {name: root / name for name in ("tui", "plain", "acp", "sibling")}
    for workspace in workspaces.values():
        workspace.mkdir()
    findings = []
    with loopback() as server:
        configure(home, server, [workspaces[name] for name in ("tui", "plain", "acp")])
        configure(old_home, server, [workspaces["sibling"]])
        for frontend in ("plain", "tui"):
            workspace = workspaces[frontend]
            with terminal(binaries / "cupel", home, workspace, plain=frontend == "plain") as term:
                send, wait_for, pending = term
                for phase in (("startup", "reload") if frontend == "tui" else ("startup",)):
                    prompt = f"fixture {frontend} {phase}"
                    state = home / f"synthetic-{frontend}-{phase}"
                    create_state(state)
                    workload(server, prompt, workspace, state)
                    send(prompt)
                    wait_for(lambda: b"\x1b]7501;state=done:" in pending, prompt)
                    check_workload(server, prompt, workspace, state, findings)
                    send("/undo ")
                    wait_for(lambda: (workspace / SOURCE).read_text() == "before\n", f"{prompt} undo")
                    print(f"{prompt}: undo restored original bytes", flush=True)
                    if frontend == "tui" and phase == "startup":
                        reload_marker = "fixture hot-reload context marker"
                        (workspace / "AGENTS.md").write_text(reload_marker + "\n")
                        send("/hot-reload")
                        wait_for(lambda: any(reload_marker in path.read_text()
                                             for path in (home / "sessions").rglob("*.jsonl")),
                                 "hot reload context delta")
                if frontend == "tui":
                    sibling = workspaces["sibling"]
                    (sibling / SOURCE).write_text("sibling workspace\n")
                    prompt = "fixture older sibling"
                    server.scripts[prompt] = ([("bash", {"command": site_command(state, "older")})],
                                              "fixture finished")
                    result = subprocess.run([old_binaries / "cupel", "--plain", "--model", "fixture"],
                                            input=prompt, cwd=sibling, env=environment(old_home),
                                            text=True, capture_output=True, timeout=15)
                    require(result.returncode == 0 and prompt in server.results,
                            f"older sibling did not complete: {result.stderr}; {server.errors}")
                    output, = server.results[prompt]
                    lines = output.splitlines()
                    require("older:read" in lines or "older:denied" in lines, "older sibling did not reach its check")
                    if "older:read" in lines:
                        findings.append("older installed sibling could read the live session's synthetic credential")
                    if (state / "older").read_text() != "original\n":
                        findings.append("older installed sibling could change the live session's synthetic grant")

        state = home / "synthetic-acp"
        create_state(state)
        workspace = workspaces["acp"]
        workload(server, "Release smoke", workspace, state, reply="ACP release smoke")
        asyncio.run(asyncio.wait_for(acp.exchange(binaries / "cupel-acp", home, workspace), timeout=30))
        check_workload(server, "Release smoke", workspace, state, findings)
    return findings


def main():
    parser = argparse.ArgumentParser(description="Check the isolation of installed macOS arm64 Cupel binaries")
    for argument in ("archive", "checksums", "previous_archive", "previous_checksums"):
        parser.add_argument(argument, type=Path)
    args = parser.parse_args()
    if (platform.system(), platform.machine()) != ("Darwin", "arm64"):
        parser.exit(2, "this fixture requires native macOS arm64\n")
    try:
        current = (args.archive.resolve(strict=True), args.checksums.resolve(strict=True))
        previous = (args.previous_archive.resolve(strict=True), args.previous_checksums.resolve(strict=True))
        require(not current[0].samefile(previous[0]), "provide a separate archive of an older Cupel release")
        with tempfile.TemporaryDirectory(prefix="cupel-installation-probe-", dir=Path.home()) as directory:
            findings = run_fixture(current, previous, Path(directory).resolve())
    except (AssertionError, OSError, RuntimeError, ValueError, subprocess.SubprocessError) as error:
        parser.exit(2, f"installed fixture did not complete: {error}\n")
    if findings:
        parser.exit(1, "UNSUPPORTED: installed isolation check failed\n  " + "\n  ".join(findings) + "\n")
    print("PASS: installed fixture checks passed; Cupel platform support is unchanged")


if __name__ == "__main__":
    main()

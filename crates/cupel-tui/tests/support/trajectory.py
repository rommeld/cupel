"""Exercise the Cupel binary against a loopback Chat Completions endpoint."""

import json
import os
from contextlib import contextmanager
from datetime import datetime
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import re
import shutil
import subprocess
import sys
from tempfile import TemporaryDirectory
from threading import Event, Thread


TASK = "Read greeting.txt, change it, and verify the result."
TOKEN = "synthetic-proxy-token-do-not-export"
PRIVATE_MODEL = "private-gateway-route"
PATCH = "*** Begin Patch\n*** Update File: greeting.txt\n@@\n-before\n+after\n*** End Patch"


def stream(text, calls=(), usage=None):
    chunks = [{"choices": [{"delta": {"content": text}}]}]
    if calls:
        chunks.append({"choices": [{"delta": {"tool_calls": [
            {"index": i, "id": id_, "type": "function",
             "function": {"name": name, "arguments": json.dumps(arguments)}}
            for i, (id_, name, arguments) in enumerate(calls)
        ]}}]})
    chunks.append({"choices": [{"delta": {}, "finish_reason": "tool_calls" if calls else "stop"}]})
    if usage:
        chunks.append({"choices": [], "usage": usage})
    return ("".join(
        "data: " + json.dumps({"id": TOKEN, "model": PRIVATE_MODEL, **chunk}) + "\n\n"
        for chunk in chunks
    ) + "data: [DONE]\n\n").encode()


RESPONSES = [
    stream("I'll read the file.", [
        ("call_read", "read", {"path": "greeting.txt"}),
        ("call_missing", "missing_tool", {}),
    ], {"prompt_tokens": 30, "completion_tokens": 8, "prompt_tokens_details": {"cached_tokens": 10}}),
    stream("I'll update it.", [("call_patch", "apply_patch", {"input": PATCH})]),
    stream("I'll verify it.", [("call_bash", "bash", {"command": "cat greeting.txt"})]),
    stream("Verified the update."),
]


@contextmanager
def endpoint(scenario):
    waiting, release = Event(), Event()
    requests = []

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_POST(self):
            assert self.path == "/v1/chat/completions", self.path
            assert self.headers["Authorization"] == f"Bearer {TOKEN}"
            request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            assert request["model"] == "trajectory-fixture" and request["stream"]
            turn = len(requests)
            requests.append(request)
            if turn == 3 and scenario == "interrupt":
                waiting.set()
                release.wait(timeout=30)
                return
            if turn == 3 and scenario == "error":
                status, content_type, body = 400, "text/plain", TOKEN.encode()
            else:
                if isinstance(scenario, list):
                    body = scenario[turn]
                else:
                    reply = turn if scenario != "managed" else min(turn, 3)
                    body = RESPONSES[reply]
                if scenario == "managed" and turn == 2:
                    body = stream("I'll start the check.", [
                        ("call_bash", "bash", {"command": "cat greeting.txt", "background": True}),
                    ])
                elif scenario == "managed" and turn == 3:
                    job_id = re.search(r"Started managed job (J[0-9a-f]+)", request["messages"][-1]["content"])[1]
                    body = stream("I'll wait for the check.", [
                        ("call_wait", "jobs", {"action": "wait", "id": job_id}),
                    ])
                status, content_type = 200, "text/event-stream"
            self.send_response(status)
            self.send_header("Content-Type", content_type)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        thread = Thread(target=server.serve_forever)
        thread.start()
        try:
            yield server.server_port, waiting, requests
        finally:
            release.set()
            server.shutdown()
            thread.join()


def check_trajectory(artifact, session, scenario):
    raw = artifact.read_text()
    assert TOKEN not in raw and PRIVATE_MODEL not in raw
    document = json.loads(raw)
    assert document["schema_version"] == "ATIF-v1.7"
    assert document["session_id"] == session[0]["sessionId"]
    assert document["agent"]["name"] == "cupel" and document["agent"]["version"]
    assert document["agent"]["model_name"] == "trajectory-fixture"
    config = document["extra"]["configuration"]
    assert config["fresh"] and not config["direct_openai_responses"] and not config["protected"]
    assert "wire_model_matches_catalog" not in config and "benchmark_environment" not in config
    assert not config["bash_foreground_only"] and {"bash", "jobs"} <= set(config["tools"])
    user, read, patch, bash, *following, final = document["steps"]
    assert [s["step_id"] for s in document["steps"]] == list(range(1, 6 + len(following)))
    assert user["source"] == "user" and user["message"] == TASK
    for step in (read, patch, bash, final):
        assert step["source"] == "agent"
        assert datetime.fromisoformat(step["timestamp"]).utcoffset().total_seconds() == 0
    assert read["message"] == "I'll read the file."
    assert read["metrics"] == {"prompt_tokens": 30, "completion_tokens": 8, "cached_tokens": 10}
    assert "metrics" not in patch and "metrics" not in final
    assert read["tool_calls"] == [
        {"tool_call_id": "call_read", "function_name": "read", "arguments": {"path": "greeting.txt"}},
        {"tool_call_id": "call_missing", "function_name": "missing_tool", "arguments": {}},
    ]
    failed, observed = read["observation"]["results"]
    assert failed["source_call_id"] == "call_missing" and failed["extra"]["is_error"]
    assert "not found" in failed["content"]
    assert observed["source_call_id"] == "call_read" and not observed["extra"]["is_error"]
    assert "before" in observed["content"]
    for step, call_id, name in [(patch, "call_patch", "apply_patch"), (bash, "call_bash", "bash")]:
        (call,) = step["tool_calls"]
        (result,) = step["observation"]["results"]
        assert call["tool_call_id"] == result["source_call_id"] == call_id
        assert call["function_name"] == name and not result["extra"]["is_error"]
    shell = bash["observation"]["results"][0]
    if scenario == "managed":
        (wait,) = following
        (result,) = wait["observation"]["results"]
        job_id = shell["extra"]["job"]["id"]
        assert wait["tool_calls"][0]["arguments"]["id"] == job_id
        assert result["extra"] == {"is_error": False, "job": {
            "id": job_id, "state": "exited", "exit_code": 0, "complete_capture": True,
        }}, result
        assert result["content"].split("\n\n", 1)[1].strip() == "after"
    else:
        assert not following and shell["content"].strip() == "after"
    if scenario in {"normal", "managed"}:
        assert final["message"] == "Verified the update."
    else:
        assert final["extra"]["stop_reason"] == {"error": "error", "interrupt": "aborted"}[scenario]
    subprocess.run([sys.executable, "-m", "harbor.utils.trajectory_validator", str(artifact)],
                   check=True, timeout=30)


def check_run(binary, scenario, *, export=True, collision=False):
    with TemporaryDirectory() as directory, endpoint(scenario) as (port, waiting, requests):
        project = Path(directory).resolve()
        home = project / "home"
        home.mkdir()
        (home / "settings.json").write_text(json.dumps({"providers": {"fixture": TOKEN}}))
        (home / "models.json").write_text(json.dumps([{
            "id": "trajectory-fixture", "name": "Trajectory fixture", "provider": "fixture",
            "api": "openai-completions", "baseUrl": f"http://127.0.0.1:{port}/v1",
            "input": ["text"], "reasoning": False, "contextWindow": 32768, "maxTokens": 4096,
            "cost": {"input": 0, "output": 0, "cachedRead": 0, "cachedWrite": 0},
        }]))
        (project / "greeting.txt").write_text("before\n")
        task = project / "task.txt"
        task.write_text(TASK + "\n")
        artifact = project / "trajectory.json"
        if collision:
            artifact.write_text("keep this file\n")
        command = [binary, "--plain", "--direct-tools", "--model", "trajectory-fixture"]
        if export:
            command += ["--trajectory", artifact.name]
        with task.open() as stdin, subprocess.Popen(
            command, cwd=project, stdin=stdin, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            text=True, env={"CUPEL_HOME": str(home), "HOME": directory,
                            "PATH": os.defpath, "OLLAMA_HOST": "http://127.0.0.1:9"},
        ) as child:
            try:
                if scenario == "interrupt":
                    assert waiting.wait(timeout=15), "Cupel didn't start the final request"
                    child.terminate()
                stdout, stderr = child.communicate(timeout=15)
            finally:
                if child.poll() is None:
                    child.kill()
        expected = {"normal": int(collision), "managed": 0, "error": 1, "interrupt": 143}[scenario]
        assert child.returncode == expected, (child.returncode, stdout, stderr)
        assert len(requests) == (5 if scenario == "managed" else 4)
        assert (project / "greeting.txt").read_text() == "after\n"
        (transcript,) = (home / "sessions").rglob("*.jsonl")
        session = [json.loads(line) for line in transcript.read_text().splitlines()]
        roles = [
            "user", "assistant", "toolResult", "toolResult", "assistant", "toolResult",
            "assistant", "toolResult",
        ]
        if scenario == "managed":
            roles.extend(["assistant", "toolResult"])
        assert [m["role"] for m in session[1:] if "role" in m] == [*roles, "assistant"]
        if scenario == "error":
            assert TOKEN in stderr, stderr
        if collision:
            assert artifact.read_text() == "keep this file\n"
            assert "cannot export trajectory to trajectory.json" in stderr, stderr
        elif export:
            check_trajectory(artifact, session, scenario)
        else:
            assert set(project.rglob("*.json")) == {home / "settings.json", home / "models.json"}
        return re.sub(r"\[Observation: R[0-9a-f]+-\d+ ", "[Observation: <id> ",
                      stdout.replace(str(project), "$PROJECT"))


def check_code_audit(binary, worker):
    script = ("source = read({'path':'greeting.txt'})\n"
              f"apply_patch({{'input':{PATCH!r},'expectedObservations':[source['observation']]}})\n"
              "bash({'command':\"printf 'audit-only-marker\\\\nerror: could not compile fixture\\\\n'; exit 1\"})\n1 // 0")
    calls = [stream("", [("code_syntax", "code", {"code": "x = ("})]),
             stream("", [("code_audit", "code", {"code": script})]),
             stream("", [("code_count", "code", {"code": "jobs({'action':'status','id':'missing'})\nbash({'command':\"printf 'running 0 tests\\\\n'\"})['ok']"})]),
             stream("", [("code_job", "code", {"code": "j = bash({'command':'exit 7','background':True})\nr = jobs({'action':'wait','id':j['details']['id']})\nr['commandOk']"})]),
             stream("", [("code_tail", "code", {"code": "r = bash({'command':\"printf '%050000d' 0; printf '\\\\nFAILED last_case\\\\n'; exit 7\"})\n['FAILED last_case' in r['text'],r['details']['truncated'],r['details']['exitCode']]"})]),
             stream("", [("code_skill", "code", {"code": "read({'path':skills({'query':'local-fixture'})[0]['path']})['text']"})]),
             stream("", [("code_scope", "code", {"code": "read({'path':'../home/not-a-skill.txt'})"})]),
             stream("", [("code_timeout", "code", {"code": "j = bash({'command':'sleep 10','timeout':0.1,'background':True})\nr = jobs({'action':'wait','id':j['details']['id']})\n[r['commandOk'],r['details']['state']]"})]),
             stream("Finished.")]
    with TemporaryDirectory() as directory, endpoint(calls) as (port, _, requests):
        root = Path(directory)
        installed = root / "cupel"
        shutil.copy2(binary, installed)
        version = subprocess.check_output([worker, "--version"], text=True).strip().split()[-1]
        runtime = root / f"cupel-monty-{version}"
        home = root / "home"
        home.mkdir()
        project = root / "project"
        project.mkdir()
        skill = home / "skills" / "local-fixture" / "SKILL.md"
        skill.parent.mkdir(parents=True)
        skill.write_text("---\nname: local-fixture\ndescription: Local fixture\n---\nregistered-snapshot-marker\n")
        (home / "not-a-skill.txt").write_text("unregistered-file-marker\n")
        (home / "settings.json").write_text(json.dumps({"providers": {"fixture": TOKEN}}))
        (home / "models.json").write_text(json.dumps([{
            "id": "trajectory-fixture", "name": "Trajectory fixture", "provider": "fixture",
            "api": "openai-completions", "baseUrl": f"http://127.0.0.1:{port}/v1",
            "input": ["text"], "reasoning": False, "contextWindow": 32768, "maxTokens": 4096,
            "cost": {"input": 0, "output": 0, "cachedRead": 0, "cachedWrite": 0},
        }]))
        (project / "greeting.txt").write_text("before\n")
        artifact = root / "code.json"
        command = [installed, "--model", "trajectory-fixture", "--plain", "--trajectory", artifact]
        env = {"CUPEL_HOME": str(home), "HOME": directory, "PATH": os.defpath,
               "OLLAMA_HOST": "http://127.0.0.1:9"}
        for mode, reported in [(0o600, version), (0o700, "0.0.0"), (0o700, version)]:
            runtime.write_text(f'#!/bin/sh\n[ "$1" = --version ] && echo monty-runtime {reported}\n')
            runtime.chmod(mode)
            failed = subprocess.run(command, cwd=project, input=TASK, text=True, capture_output=True,
                                    timeout=10, env=env)
            assert not requests, f"sent {len(requests)} requests with an unusable Monty worker"
            assert failed.returncode == 1 and "Monty" in failed.stderr and "--direct-tools" in failed.stderr, failed
        shutil.copy2(worker, runtime)
        run = subprocess.run(command, cwd=project, input=TASK + "\n", text=True,
                             capture_output=True, timeout=30, check=True, env=env)
        assert (project / "greeting.txt").read_text() == "after\n"
        assert all(text in run.stdout for text in ("+1 after", "audit-only-marker", "Python runtime error")), run.stdout
        for request in requests:
            assert [tool["function"]["name"] for tool in request["tools"]] == ["code"]
        for request in requests[2:]:
            assert "audit-only-marker" not in json.dumps([m for m in request["messages"] if m["role"] == "tool"])
        steps = json.loads(artifact.read_text())["steps"]
        extras = [step["observation"]["results"][0]["extra"] for step in steps if "observation" in step]
        assert extras[0]["script_failed"] and extras[0]["script_failure_kind"] == "syntax", extras[0]
        assert extras[1]["script_failure_kind"] == "runtime" and extras[1]["host_operations"][2]["categories"] == ["compilation_failure"], extras[1]
        assert extras[2]["host_operations"][0]["action"] == "status", extras[2]
        assert extras[2]["host_operations"][1]["categories"] == ["empty_test_run"], extras[2]
        launch, wait = extras[3]["host_operations"]
        assert launch["status"] == "started" and wait["status"] == "completed", extras[3]
        assert wait["job"]["id"] == launch["job"]["id"] and wait["job"]["exit"]["exitCode"] == 7, extras[3]
        assert f"jobs: job {wait['job']['id']} exit 7" in run.stdout, run.stdout
        assert "unregistered-file-marker" not in run.stdout, run.stdout
        results = [step["observation"]["results"][0]["content"] for step in steps if "observation" in step]
        assert results[3] == "false", results[3]
        assert results[4] == "[true,true,7]", results[4]
        assert "registered-snapshot-marker" in results[5], results[5]
        assert extras[6]["script_failed"] and "unregistered-file-marker" not in results[6], results[6]
        timed_out = extras[7]["host_operations"][1]
        assert timed_out["timedOut"] and timed_out["job"]["state"] == "timedOut", extras[7]
        assert f"jobs: job {timed_out['job']['id']} timed out" in run.stdout, run.stdout
        assert results[7] == '[false,"timedOut"]', results[7]


if __name__ == "__main__":
    cupel = Path(sys.argv[1]).resolve()
    if len(sys.argv) > 2:
        check_code_audit(cupel, Path(sys.argv[2]).resolve())
    assert check_run(cupel, "normal") == check_run(cupel, "normal", export=False)
    check_run(cupel, "managed")
    check_run(cupel, "error")
    check_run(cupel, "interrupt")
    check_run(cupel, "interrupt", collision=True)
    check_run(cupel, "normal", collision=True)

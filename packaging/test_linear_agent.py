"""Linear bridge tests with local delivery, inference, and GitHub fixtures."""

import asyncio
from contextlib import asynccontextmanager, contextmanager
import hmac
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import subprocess
import tempfile
import threading
import time
import unittest
import urllib.error
import urllib.parse
import urllib.request
import uuid

from linear_agent import Bridge, Linear, Reject, Store, handler
from linear_agent_worker import ACP, Publisher, Runner, WorkerError, changes_between


def uid():
    return str(uuid.uuid4())


@contextmanager
def http_server(handler_class):
    with ThreadingHTTPServer(("127.0.0.1", 0), handler_class) as http:
        thread = threading.Thread(target=http.serve_forever)
        thread.start()
        try:
            yield http
        finally:
            http.shutdown()
            thread.join()


class ActivitySink:
    def __init__(self):
        self.activities = []
        self.links = []
        self.config = {"client_id": uid()}

    def activity(self, session, key, kind, body):
        self.activities.append((session, key, kind, body))

    def delegated(self, session):
        return True

    def link(self, session, url):
        self.links.append((session, url))


class OAuthTest(unittest.TestCase):
    def test_oauth_state_is_one_use_and_rotated_token_is_saved(self):
        class FakeLinear(Linear):
            def exchange(self, **params):
                exchanges.append(params)
                return {"access_token": "fixture", "refresh_token": "rotated", "expires": time.time() + 3600}

            def graph(self, *_):
                return {"viewer": {"id": app, "app": True, "organization": {"id": organization}}}

        exchanges = []
        organization, app = uid(), uid()
        with tempfile.TemporaryDirectory() as tmp:
            store = Store(Path(tmp) / "test.db")
            linear = FakeLinear(store, {"workspace": organization, "client_id": uid(), "redirect_uri":
                "https://bridge.test/linear/oauth/callback"}, "synthetic")
            query = urllib.parse.parse_qs(urllib.parse.urlsplit(linear.authorize()).query)
            self.assertEqual(query["actor"], ["app"])
            with self.assertRaises(Reject):
                linear.install("wrong", "code")
            linear.install(query["state"][0], "code")
            with self.assertRaises(Reject):
                linear.install(query["state"][0], "again")
            saved = store.one("SELECT * FROM installation")
            self.assertEqual((saved["workspace"], saved["app"]), (organization, app))
            store.save("UPDATE installation SET token=?", json.dumps({"expires": 0, "refresh_token": "expired"}))
            self.assertEqual(linear.token(), "fixture")
            self.assertEqual(exchanges[-1], {"grant_type": "refresh_token", "refresh_token": "expired"})
            self.assertEqual(json.loads(store.one("SELECT token FROM installation")["token"])["refresh_token"], "rotated")


class PublisherTest(unittest.TestCase):
    def test_only_a_fork_ref_and_draft_pr_are_written(self):
        class FakePublisher(Publisher):
            def api(self, repo, path, token, body=None):
                if body is not None:
                    writes.append((repo, path, token, body))
                match path:
                    case "" if repo == "bot/code":
                        return {"fork": True, "private": True, "parent": {"full_name": "team/code"}}
                    case "":
                        return {"default_branch": "main", "private": True}
                    case "/git/ref/heads/main":
                        return {"object": {"sha": "base"}}
                    case "/git/commits/base":
                        return {"tree": {"sha": "tree"}}
                    case "/pulls":
                        return {"html_url": "https://github.com/team/code/pull/42"}
                    case _:
                        return {"sha": "new"}

        writes = []
        publisher = FakePublisher("upstream", "fork")
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            before, after = root / "before", root / "after"
            before.mkdir()
            after.mkdir()
            (after / ".github").mkdir()
            (after / ".github" / "blocked").write_text("no")
            with self.assertRaises(WorkerError):
                changes_between(before, after)
            (after / ".github" / "blocked").unlink()
            (after / "README.md").write_text("An update.\n")
            self.assertEqual(publisher.publish({"github": "team/code", "fork": "bot/code", "branch": "main"},
                "base", changes_between(before, after), lambda: False), "https://github.com/team/code/pull/42")
        self.assertEqual([(repo, path, token) for repo, path, token, _ in writes],
                         [("bot/code", route, "fork") for route in
                          ("/git/blobs", "/git/trees", "/git/commits", "/git/refs")] +
                         [("team/code", "/pulls", "upstream")])
        self.assertTrue(writes[-1][3]["draft"])
        self.assertTrue(writes[-2][3]["ref"].startswith("refs/heads/cupel-linear/"))


class Inference(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        data = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.requests.append(data)
        user = [msg["content"] for msg in data["messages"] if msg["role"] == "user"]
        tool = [msg["content"] for msg in data["messages"] if msg["role"] == "tool"]
        if user[-1] == "Wait for stop":
            self.server.waiting.set()
            self.server.release.wait(10)
            return
        if user[-1] == "Update the color" and not tool:
            patch = "*** Begin Patch\n*** Update File: README.md\n@@\n-color: blue\n+color: green\n*** End Patch"
            delta = {"tool_calls": [{"index": 0, "id": "edit", "type": "function",
                "function": {"name": "apply_patch", "arguments": json.dumps({"input": patch})}}]}
            finish = "tool_calls"
        elif user[-1] == "Update the color":
            delta, finish = {"content": "Updated the color."}, "stop"
        elif len(user) > 1:
            delta, finish = {"content": "The first answer was blue."}, "stop"
        elif len(tool) < 2:
            path = "@" + str(self.server.private) if not tool else "README.md"
            delta = {"tool_calls": [{"index": 0, "id": f"fixture_{len(tool)}", "type": "function",
                "function": {"name": "read", "arguments": json.dumps({"path": path})}}]}
            finish = "tool_calls"
        else:
            delta, finish = {"content": "The repository answer is blue."}, "stop"
        chunks = [{"choices": [{"index": 0, "delta": delta, "finish_reason": None}]},
                  {"choices": [{"index": 0, "delta": {}, "finish_reason": finish}]}]
        reply = ("".join(f"data: {json.dumps(chunk)}\n\n" for chunk in chunks) + "data: [DONE]\n\n").encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(reply)))
        self.end_headers()
        self.wfile.write(reply)


@unittest.skipUnless(os.environ.get("CUPEL_LINEAR_TEST_ACP"), "set CUPEL_LINEAR_TEST_ACP to the built binary")
class PilotTest(unittest.IsolatedAsyncioTestCase):
    async def test_signed_webhooks_resume_real_acp_and_cancel_without_leaking_tools(self):
        class CapturePublisher:
            def publish(self, repo, revision, changes, cancelled):
                published.append(changes)
                return "https://github.com/test/source/pull/42"

        class LocalWorker:
            @asynccontextmanager
            async def connect(self, checkout, state, edit):
                home = state.parent / (state.name + "-home")
                home.mkdir(exist_ok=True)
                (home / "models.json").write_text(json.dumps([model]))
                if not (home / "sessions").exists():
                    (home / "sessions").symlink_to(state, target_is_directory=True)
                process = await asyncio.create_subprocess_exec(binary, "--model", "fixture", "--worker", "edit" if edit else "read",
                    cwd=checkout, env={"HOME": str(home), "CUPEL_HOME": str(home), "PATH": os.defpath},
                    stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.DEVNULL)
                acp = ACP(process)
                request = acp.request

                async def local_cwd(method, params, **kwargs):
                    if "cwd" in params:
                        stable = checkout if edit else root / "stable-repo"
                        if not edit:
                            stable.mkdir(exist_ok=True)
                            (stable / "README.md").write_bytes((checkout / "README.md").read_bytes())
                        params = params | {"cwd": str(stable)}
                    return await request(method, params, **kwargs)

                acp.request = local_cwd
                try:
                    yield acp
                finally:
                    process.stdin.close()
                    await asyncio.wait_for(process.wait(), 4)

        binary = str(Path(os.environ["CUPEL_LINEAR_TEST_ACP"]).resolve(strict=True))
        with tempfile.TemporaryDirectory() as tmp, http_server(Inference) as inference:
            root = Path(tmp).resolve()
            inference.requests = []
            inference.waiting, inference.release = threading.Event(), threading.Event()
            inference.private = root / "private.txt"
            inference.private.write_text("unrelated-secret")
            model = {"id": "fixture", "name": "Fixture", "api": "openai-completions", "provider": "fixture",
                "baseUrl": f"http://127.0.0.1:{inference.server_port}/v1", "reasoning": False, "input": ["text"],
                "cost": {"input": 0, "output": 0, "cachedRead": 0, "cachedWrite": 0}, "contextWindow": 32768,
                "maxTokens": 1024, "compat": {"requiresApiKey": False}}
            repo = root / "source"
            repo.mkdir()
            (repo / "README.md").write_text("color: blue")
            for arguments in (["init", "-b", "main"], ["add", "README.md"], ["commit", "-m", "Fixture"]):
                subprocess.run(["git", "-C", str(repo), "-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid",
                    "-c", "commit.gpgsign=false", "-c", f"core.hooksPath={os.devnull}", *arguments], check=True,
                    stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            store = Store(root / "bridge.db")
            linear = ActivitySink()
            workspace, app, session, user = (uid() for _ in range(4))
            store.save("INSERT INTO installation VALUES(1,?,?,?)", workspace, app, "{}")
            published = []
            runner = Runner(root, LocalWorker(), {"test/source": {"mirror": repo / ".git", "branch": "main",
                            "fork": "bot/source"}}, CapturePublisher())
            bridge = Bridge(store, linear, runner, set())
            secret = b"fixture-only"

            def deliver(http, action, *, body="", stop=False, valid=True, activity_id=None, organization=None, age=0):
                payload = {"type": "AgentSessionEvent", "action": action, "oauthClientId": linear.config["client_id"],
                    "organizationId": organization or workspace, "appUserId": app, "webhookTimestamp": time.time()*1000-age,
                    "agentSession": {"id": session, "appUserId": app, "organizationId": workspace}}
                if action == "created":
                    payload["promptContext"] = body
                else:
                    payload["agentActivity"] = {"id": activity_id or uid(), "agentSessionId": session, "userId": user,
                        "content": {"type": "prompt", "body": body}, "signal": "stop" if stop else None}
                raw = json.dumps(payload).encode()
                request = urllib.request.Request(f"http://127.0.0.1:{http.server_port}/linear/webhook", data=raw,
                    headers={"Linear-Signature": hmac.digest(secret if valid else b"other", raw, "sha256").hex()})
                try:
                    with urllib.request.urlopen(request, timeout=4) as response:
                        return response.status
                except urllib.error.HTTPError as error:
                    with error:
                        return error.code

            async def until(predicate):
                async with asyncio.timeout(12):
                    while not predicate():
                        await asyncio.sleep(0.01)

            with http_server(handler(store, linear, secret)) as http:
                tasks = [asyncio.create_task(task()) for task in (bridge.ack, bridge.replies, bridge.work)]
                try:
                    for params, status in [({"valid": False}, 401), ({"age": 70000}, 401), ({"organization": uid()}, 403)]:
                        self.assertEqual(await asyncio.to_thread(deliver, http, "created", **params), status)
                    self.assertIsNone(store.one("SELECT 1 FROM event"))
                    for _ in range(2):
                        self.assertEqual(await asyncio.to_thread(deliver, http, "created", body="What color?"), 200)
                    await until(lambda: len(linear.activities) >= 2)
                    self.assertEqual([(kind, body) for _, _, kind, body in linear.activities][1:],
                                     [("response", "The repository answer is blue.")])
                    self.assertEqual({tool["function"]["name"] for tool in inference.requests[0]["tools"]}, {"read", "grep"})
                    self.assertIn("path outside worker checkout", str(inference.requests[1]))
                    self.assertNotIn("unrelated-secret", str(inference.requests))
                    self.assertIn("color: blue", str(inference.requests[2]))
                    typed = uid()
                    for _ in range(2):
                        self.assertEqual(await asyncio.to_thread(deliver, http, "prompted", body="Repeat the answer", activity_id=typed), 200)
                    await until(lambda: len(linear.activities) >= 3)
                    self.assertIn("The repository answer is blue.", str(inference.requests[3]))
                    self.assertEqual(await asyncio.to_thread(deliver, http, "prompted", body="Wait for stop"), 200)
                    await until(inference.waiting.is_set)
                    self.assertEqual(await asyncio.to_thread(deliver, http, "prompted", stop=True), 200)
                    await until(lambda: len(linear.activities) >= 4)
                    self.assertTrue(linear.activities[-1][3].startswith("Stopped."))
                    self.assertEqual(len(inference.requests), 5)
                    self.assertEqual(len({entry[1] for entry in linear.activities}), 4)
                    command = "/implement test/source Update the color"
                    self.assertEqual(await asyncio.to_thread(deliver, http, "prompted", body=command), 200)
                    await until(lambda: len(linear.activities) >= 5)
                    self.assertEqual(linear.activities[-1][2], "error")
                    self.assertEqual(published, [])
                    bridge.delegates.add(user)
                    self.assertEqual(await asyncio.to_thread(deliver, http, "prompted", body=command), 200)
                    await until(lambda: len(linear.activities) >= 6)
                    self.assertEqual(published, [[("README.md", "100644", b"color: green\n")]])
                    self.assertEqual((repo / "README.md").read_text(), "color: blue")
                    self.assertEqual(linear.links, [(session, "https://github.com/test/source/pull/42")])
                finally:
                    inference.release.set()
                    for task in tasks:
                        task.cancel()
                    await asyncio.gather(*tasks, return_exceptions=True)


if __name__ == "__main__":
    unittest.main()

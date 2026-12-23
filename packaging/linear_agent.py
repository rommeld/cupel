"""Private, single-workspace Linear agent bridge. Run behind an HTTPS proxy."""

import argparse
import asyncio
from contextlib import contextmanager
import fcntl
import hmac
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
import secrets
import signal
import sqlite3
import sys
import threading
import time
import urllib.error
import urllib.parse
import uuid

from linear_agent_worker import Docker, Publisher, Runner, Stopped, WorkerError, request_json


MAX_BODY = 768 * 1024
ID = re.compile(r"[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}", re.I)
REPO = re.compile(r"[a-zA-Z0-9][a-zA-Z0-9-]*/[a-zA-Z0-9_.-]+")
ACK = "Cupel received the request. Repository access is read-only unless an authorized user explicitly requests a draft PR."


class Reauthorize(Exception):
    pass


class Reject(Exception):
    def __init__(self, status):
        self.status = status


class Store:
    def __init__(self, path):
        self.path = path
        with self.db() as db:
            db.execute("PRAGMA journal_mode=WAL")
            db.executescript("""
                CREATE TABLE IF NOT EXISTS installation (
                    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
                    workspace TEXT NOT NULL, app TEXT NOT NULL, token TEXT NOT NULL
                );
                CREATE TABLE IF NOT EXISTS oauth (
                    singleton INTEGER PRIMARY KEY CHECK(singleton=1), state TEXT NOT NULL, expires REAL NOT NULL
                );
                CREATE TABLE IF NOT EXISTS session (
                    id TEXT PRIMARY KEY, repo TEXT, revision TEXT, acp TEXT
                );
                CREATE TABLE IF NOT EXISTS event (
                    seq INTEGER PRIMARY KEY, key TEXT UNIQUE NOT NULL, session TEXT NOT NULL,
                    action TEXT NOT NULL, actor TEXT, text TEXT NOT NULL,
                    ack TEXT, acknowledged INTEGER NOT NULL, reply TEXT NOT NULL,
                    state TEXT NOT NULL DEFAULT 'queued', kind TEXT, body TEXT, url TEXT
                );
                CREATE INDEX IF NOT EXISTS event_session ON event(session, seq);
                CREATE INDEX IF NOT EXISTS event_work ON event(state, seq);
            """)

    @contextmanager
    def db(self):
        db = sqlite3.connect(self.path, timeout=1)
        db.row_factory = sqlite3.Row
        try:
            with db:
                yield db
        finally:
            db.close()

    def one(self, query, *args):
        with self.db() as db:
            row = db.execute(query, args).fetchone()
            return dict(row) if row is not None else None

    def save(self, query, *args):
        with self.db() as db:
            return db.execute(query, args).rowcount

    def admit(self, session, action, actor, text, key):
        with self.db() as db:
            db.execute("INSERT OR IGNORE INTO session(id) VALUES (?)", (session,))
            db.execute("""INSERT OR IGNORE INTO event(key,session,action,actor,text,ack,acknowledged,reply)
                          VALUES (?,?,?,?,?,?,?,?)""", (key, session, action, actor, text,
                          str(uuid.uuid4()) if action == "created" else None,
                          int(action != "created"), str(uuid.uuid4())))

    def stopped(self, event):
        return bool(self.one("SELECT 1 FROM event WHERE session=? AND seq>? AND action='stop' LIMIT 1",
                             event["session"], event["seq"]))


class Linear:
    def __init__(self, store, config, client_secret):
        self.store, self.config, self.secret = store, config, client_secret
        self.lock = threading.Lock()

    def authorize(self):
        state = secrets.token_urlsafe(32)
        self.store.save("INSERT OR REPLACE INTO oauth VALUES (1,?,?)", state, time.time() + 600)
        return "https://linear.app/oauth/authorize?" + urllib.parse.urlencode({
            "client_id": self.config["client_id"], "redirect_uri": self.config["redirect_uri"],
            "response_type": "code", "state": state, "actor": "app",
            "scope": "read,write,app:mentionable,app:assignable", "prompt": "consent",
        })

    def exchange(self, **params):
        params |= {"client_id": self.config["client_id"], "client_secret": self.secret}
        try:
            reply = request_json("https://api.linear.app/oauth/token", data=urllib.parse.urlencode(params).encode(),
                                 headers={"Content-Type": "application/x-www-form-urlencoded"})
        except urllib.error.HTTPError as error:
            if error.code in (400, 401, 403):
                raise Reauthorize from error
            raise
        return {"access_token": reply["access_token"], "refresh_token": reply["refresh_token"],
                "expires": time.time() + int(reply["expires_in"])}

    def install(self, state, code):
        if self.store.save("DELETE FROM oauth WHERE singleton=1 AND state=? AND expires>?", state, time.time()) != 1:
            raise Reject(403)
        with self.lock:
            token = self.exchange(grant_type="authorization_code", code=code, redirect_uri=self.config["redirect_uri"])
            viewer = self.graph("{ viewer { id app organization { id } } }", {}, token["access_token"])["viewer"]
            workspace = viewer["organization"]["id"]
            if workspace != self.config["workspace"] or not viewer["app"] or not ID.fullmatch(viewer["id"]):
                raise Reject(403)
            self.store.save("INSERT OR REPLACE INTO installation VALUES (1,?,?,?)",
                            workspace, viewer["id"], json.dumps(token))

    @staticmethod
    def graph(query, variables, token):
        data = json.dumps({"query": query, "variables": variables}).encode()
        result = request_json("https://api.linear.app/graphql", data=data,
                              headers={"Authorization": f"Bearer {token}", "Content-Type": "application/json"})
        if result.get("errors") or not result.get("data"):
            raise WorkerError("Linear rejected the request.")
        return result["data"]

    def token(self):
        with self.lock:
            installation = self.store.one("SELECT * FROM installation WHERE singleton=1")
            if not installation:
                raise Reauthorize
            token = json.loads(installation["token"])
            if token["expires"] <= time.time() + 60:
                token = self.exchange(grant_type="refresh_token", refresh_token=token["refresh_token"])
                self.store.save("UPDATE installation SET token=? WHERE singleton=1", json.dumps(token))
            return token["access_token"]

    def activity(self, session, identifier, kind, body):
        variables = {"input": {"agentSessionId": session, "id": identifier, "content": {"type": kind, "body": body}}}
        token = self.token()
        try:
            result = self.graph("mutation($input: AgentActivityCreateInput!) { agentActivityCreate(input:$input) { success } }",
                                variables, token)
            if result["agentActivityCreate"]["success"]:
                return
        except WorkerError:
            pass
        # A previous attempt can have committed before its response was lost.
        existing = self.graph("query($id: String!) { agentActivity(id:$id) { id agentSession { id } } }",
                              {"id": identifier}, token)["agentActivity"]
        if not existing or existing["agentSession"]["id"] != session:
            raise WorkerError("Linear did not confirm the activity.")

    def link(self, session, url):
        result = self.graph("mutation($id: String!, $input: AgentSessionUpdateInput!) { agentSessionUpdate(id:$id,input:$input) { success } }",
                            {"id": session, "input": {"addedExternalUrls": [{"label": "Draft PR", "url": url}]}}, self.token())
        if not result["agentSessionUpdate"]["success"]:
            raise WorkerError("Linear did not confirm the PR link.")

    def delegated(self, session):
        result = self.graph("""query($id: String!) { agentSession(id:$id) {
            appUser { id } issue { delegate { id } }
        } }""", {"id": session}, self.token())["agentSession"]
        issue = result.get("issue") or {}
        return (issue.get("delegate") or {}).get("id") == result["appUser"]["id"]


def identifier(value):
    if not isinstance(value, str) or not ID.fullmatch(value):
        raise Reject(400)
    return value.lower()


def webhook(store, client, secret, headers, raw):
    signature = headers.get("Linear-Signature", "")
    digest = hmac.digest(secret, raw, "sha256").hex()
    if not re.fullmatch(r"[0-9a-f]{64}", signature) or not hmac.compare_digest(signature, digest):
        raise Reject(401)
    try:
        payload = json.loads(raw)
        if not isinstance(payload, dict):
            raise Reject(400)
    except (ValueError, RecursionError) as error:
        raise Reject(400) from error
    sent = payload.get("webhookTimestamp")
    if type(sent) not in (int, float) or not -60000 <= sent - time.time() * 1000 <= 60000:
        raise Reject(401)
    if payload.get("type") != "AgentSessionEvent":
        raise Reject(400)
    install = store.one("SELECT workspace,app FROM installation WHERE singleton=1")
    if (not install or payload.get("oauthClientId") != client or
            payload.get("organizationId") != install["workspace"] or payload.get("appUserId") != install["app"]):
        raise Reject(403)
    session = payload.get("agentSession")
    if (not isinstance(session, dict) or session.get("appUserId") != install["app"] or
            session.get("organizationId") != install["workspace"]):
        raise Reject(403)
    sid = identifier(session.get("id"))
    action = payload.get("action")
    if action == "created":
        actor = None
        text = payload.get("promptContext") or "Summarize what you can help with in the repository."
        key = f"created-{sid}"
    elif action == "prompted":
        activity = payload.get("agentActivity")
        if not isinstance(activity, dict) or activity.get("agentSessionId") != sid:
            raise Reject(400)
        actor = identifier(activity.get("userId"))
        if actor == install["app"].lower():
            raise Reject(403)
        key = identifier(activity.get("id"))
        content = activity.get("content")
        if not isinstance(content, dict) or content.get("type") != "prompt":
            raise Reject(400)
        if activity.get("signal") == "stop":
            action, text = "stop", ""
        else:
            text = content.get("body")
            if not text:
                raise Reject(400)
    else:
        raise Reject(400)
    if not isinstance(text, str) or len(text) > 160000:
        raise Reject(400)
    store.admit(sid, action, actor, text, key)


class Bridge:
    def __init__(self, store, linear, runner, delegates):
        self.store, self.linear, self.runner, self.delegates = store, linear, runner, delegates

    async def ack(self):
        while True:
            row = self.store.one("SELECT * FROM event WHERE acknowledged=0 ORDER BY seq LIMIT 1")
            if row:
                try:
                    await asyncio.to_thread(self.linear.activity, row["session"], row["ack"], "thought", ACK)
                    self.store.save("UPDATE event SET acknowledged=1 WHERE seq=?", row["seq"])
                    continue
                except Exception as error:
                    report(error, "acknowledgement")
            await asyncio.sleep(0.25 if not row else 2)

    async def replies(self):
        while True:
            row = self.store.one("""SELECT * FROM event AS pending WHERE state='reply' AND NOT EXISTS
                (SELECT 1 FROM event WHERE session=pending.session AND acknowledged=0)
                ORDER BY seq LIMIT 1""")
            if row:
                try:
                    if row["url"]:
                        await asyncio.to_thread(self.linear.link, row["session"], row["url"])
                    await asyncio.to_thread(self.linear.activity, row["session"], row["reply"], row["kind"], row["body"])
                    self.store.save("UPDATE event SET state='done', text='', body=NULL WHERE seq=?", row["seq"])
                    continue
                except Exception as error:
                    report(error, "activity delivery")
            await asyncio.sleep(0.25 if not row else 2)

    async def work(self):
        while True:
            row = self.store.one("SELECT * FROM event WHERE state='queued' ORDER BY seq LIMIT 1")
            if not row:
                await asyncio.sleep(0.1)
                continue
            self.store.save("UPDATE event SET state='running' WHERE seq=?", row["seq"])
            try:
                kind, body, url = await self.handle(row)
            except Stopped:
                # The durable stop event will report the cancellation once.
                self.store.save("UPDATE event SET state='done', text='' WHERE seq=?", row["seq"])
                continue
            except WorkerError as error:
                kind, body, url = "error", str(error), None
            except Exception as error:
                report(error, "worker")
                kind, body, url = "error", "Cupel could not complete this request. Ask the pilot operator to check the bridge.", None
            self.store.save("UPDATE event SET state='reply',kind=?,body=?,url=? WHERE seq=?", kind, body, url, row["seq"])

    async def handle(self, row):
        if row["action"] == "stop":
            return "response", "Stopped. No further work will run for the cancelled requests.", None

        def cancelled():
            return self.store.stopped(row)

        if cancelled():
            raise Stopped
        text = row["text"].strip()
        args = text.split(maxsplit=2)
        command = args[0] if args and row["action"] == "prompted" else ""
        edit = command == "/implement"
        if edit and (row["actor"] not in self.delegates or not self.runner.publisher):
            return "error", "You are not authorized to request implementation in this pilot.", None
        session = self.store.one("SELECT * FROM session WHERE id=?", row["session"])
        name = session["repo"]
        repos = self.runner.repos
        if command in ("/repo", "/implement"):
            name = args[1] if len(args) > 1 else None
            text = args[2] if len(args) > 2 else ""
            if not name or name not in repos or (edit and (not text or not repos[name].get("fork"))):
                return "elicitation", "Specify an authorized repository and task. Use `/repo OWNER/REPO question` or, for authorized delegates, `/implement OWNER/REPO task`.", None
        elif not name and len(repos) == 1:
            (name,) = repos
        if not name:
            return "elicitation", "Which authorized repository should I read? Reply with `/repo OWNER/REPO question`.", None
        if not text:
            return "elicitation", "What should I investigate in that repository?", None
        if edit and not await asyncio.to_thread(self.linear.delegated, row["session"]):
            return "elicitation", "Delegate the issue to Cupel before asking it to open a draft PR.", None
        if cancelled():
            raise Stopped
        same = not edit and name == session["repo"]
        revision = session["revision"] if same else await asyncio.to_thread(self.runner.revision, repos[name])
        acp = session["acp"] if same else None

        def remember(identifier):
            self.store.save("UPDATE session SET repo=?,revision=?,acp=? WHERE id=?", name, revision, identifier, row["session"])

        answer, url = await self.runner.run(row | {"text": text}, name, revision, acp, remember, cancelled, edit)
        return "response", answer, url


def report(error, action):
    if isinstance(error, Reauthorize) or isinstance(error, urllib.error.HTTPError) and error.code in (401, 403):
        print(f"Linear agent: {action} failed. Check credentials; reauthorize the app if revoked.", file=sys.stderr)
    else:
        print(f"Linear agent: {action} failed ({type(error).__name__}).", file=sys.stderr)


def handler(store, linear, secret):
    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def answer(self, status, message=""):
            body = message.encode()
            self.send_response(status)
            self.send_header("Content-Type", "text/plain; charset=utf-8")
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Cache-Control", "no-store")
            self.end_headers()
            self.wfile.write(body)

        def do_POST(self):
            if self.path != "/linear/webhook":
                return self.answer(404)
            try:
                length = int(self.headers.get("Content-Length", "0"))
                if not 0 < length <= MAX_BODY or self.headers.get("Transfer-Encoding"):
                    raise Reject(413)
                self.connection.settimeout(3)
                body = self.rfile.read(length)
                if len(body) != length:
                    raise Reject(400)
                webhook(store, linear.config["client_id"], secret, self.headers, body)
                self.answer(200)
            except (ValueError, TimeoutError):
                self.answer(400)
            except Reject as error:
                self.answer(error.status)
            except sqlite3.Error as error:
                report(error, "enqueue")
                self.answer(503)

        def do_GET(self):
            url = urllib.parse.urlsplit(self.path)
            if url.path != "/linear/oauth/callback":
                return self.answer(404)
            try:
                args = urllib.parse.parse_qs(url.query, max_num_fields=12)
                state, code = args.get("state", []), args.get("code", [])
                if len(state) != 1 or len(code) != 1:
                    raise Reject(400)
                linear.install(state[0], code[0])
                self.answer(200, "Cupel installed. Return to Linear.")
            except Reject as error:
                self.answer(error.status, "Installation rejected.")
            except Exception as error:
                report(error, "installation")
                self.answer(502, "Installation failed. Ask the operator to start authorization again.")

    return Handler


def credential(config, key):
    token = Path(config[key]).read_text().strip()
    if not token:
        raise ValueError(f"empty credential: {key}")
    return token


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("config", type=Path)
    parser.add_argument("command", choices=("serve", "authorize"))
    args = parser.parse_args()
    os.umask(0o077)
    config = json.loads(args.config.read_text())
    root = Path(config["state"]).resolve()
    root.mkdir(mode=0o700, parents=True, exist_ok=True)
    if root.stat().st_uid != os.getuid() or root.stat().st_mode & 0o077:
        parser.error("state must be an operator-owned directory with mode 0700")
    store = Store(root / "bridge.sqlite3")
    redirect = urllib.parse.urlsplit(config["redirect_uri"])
    if (redirect.scheme != "https" or not redirect.hostname or redirect.username is not None or
            redirect.path != "/linear/oauth/callback" or redirect.query or redirect.fragment):
        parser.error("redirect_uri must be the public HTTPS /linear/oauth/callback URL")
    identifier(config["workspace"])
    linear = Linear(store, config, credential(config, "linear_client_secret_file"))
    if args.command == "authorize":
        print(linear.authorize())
        return

    with (root / "bridge.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        serve(root, config, store, linear)


def serve(root, config, store, linear):
    repos = config["repositories"]
    if not repos or any(not REPO.fullmatch(name) or name.split("/")[1] in (".", "..") or
            not re.fullmatch(r"[a-zA-Z0-9_-]+", repo["branch"]) or
            repo.get("fork") and not REPO.fullmatch(repo["fork"]) for name, repo in repos.items()):
        raise ValueError("invalid repository allowlist")
    for name, repo in repos.items():
        repo["github"] = name
        repo["mirror"] = Path(repo["mirror"]).resolve(strict=True)
    publisher = None
    if config.get("pr_enabled") is True:
        publisher = Publisher(credential(config, "github_upstream_token_file"), credential(config, "github_fork_token_file"))
    runner = Runner(root, Docker(config["worker_image"], config["worker_network"],
                                 Path(config["worker_config"]).resolve(strict=True), config["model"]), repos, publisher)
    bridge = Bridge(store, linear, runner, {identifier(user) for user in config.get("implementation_users", [])})
    store.save("UPDATE event SET state='reply',kind='error',body=? WHERE state='running'",
               "Cupel restarted before confirming the result. Inspect the fork for an existing draft before retrying implementation.")

    async def loop():
        stopped = asyncio.Event()
        running = asyncio.get_running_loop()
        for signum in (signal.SIGINT, signal.SIGTERM):
            running.add_signal_handler(signum, stopped.set)
        with ThreadingHTTPServer(("127.0.0.1", config.get("port", 8795)),
                handler(store, linear, credential(config, "linear_webhook_secret_file").encode())) as http:
            thread = threading.Thread(target=http.serve_forever)
            thread.start()
            tasks = [asyncio.create_task(task()) for task in (bridge.ack, bridge.replies, bridge.work, stopped.wait)]
            try:
                done, _ = await asyncio.wait(tasks, return_when=asyncio.FIRST_COMPLETED)
                for task in done:
                    task.result()
            finally:
                for task in tasks:
                    task.cancel()
                await asyncio.gather(*tasks, return_exceptions=True)
                http.shutdown()
                thread.join()

    asyncio.run(loop())


if __name__ == "__main__":
    main()

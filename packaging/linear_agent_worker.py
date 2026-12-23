"""Isolated ACP transport and the trusted draft PR publisher."""

import asyncio
import base64
from contextlib import asynccontextmanager
import json
import os
from pathlib import Path, PurePosixPath
import re
import stat
import subprocess
import tarfile
import tempfile
import urllib.request
import uuid


class WorkerError(Exception):
    pass


class Stopped(Exception):
    pass


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *args, **kwargs):
        return None


def request_json(url, *, data=None, headers=None, timeout=4):
    # Never forward OAuth/GitHub credentials to a redirect target.
    request = urllib.request.Request(url, data=data, headers=headers or {})
    with urllib.request.build_opener(NoRedirect()).open(request, timeout=timeout) as response:
        return json.loads(response.read(4 * 1024 * 1024))


def git(mirror, *args):
    return subprocess.check_output(
        ["git", "--git-dir", str(mirror), *args], timeout=30,
        env={"PATH": os.defpath, "GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": os.devnull},
        stderr=subprocess.DEVNULL,
    )


def snapshot(mirror, revision, path):
    with tempfile.TemporaryFile() as archive:
        subprocess.run(["git", "--git-dir", str(mirror), "archive", "--format=tar", revision],
                       stdout=archive, stderr=subprocess.DEVNULL, check=True, timeout=30,
                       env={"PATH": os.defpath, "GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": os.devnull})
        archive.seek(0)
        total = 0
        with tarfile.open(fileobj=archive) as files:
            for member in files:
                total += member.size
                if total > 128 * 1024 * 1024:
                    raise WorkerError("The repository snapshot exceeds the pilot size limit.")
                if member.isdir() or member.isfile():
                    files.extract(member, path, filter="data")


class ACP:
    def __init__(self, process):
        self.process = process
        self.serial = 0

    async def send(self, method, params, identifier=None):
        message = {"jsonrpc": "2.0", "method": method, "params": params}
        if identifier is not None:
            message["id"] = identifier
        self.process.stdin.write((json.dumps(message) + "\n").encode())
        await self.process.stdin.drain()

    async def request(self, method, params, *, collect=False):
        self.serial += 1
        identifier = self.serial
        await self.send(method, params, identifier)
        text = ""
        while line := await self.process.stdout.readline():
            message = json.loads(line)
            if message.get("id") == identifier:
                if "error" in message:
                    raise WorkerError("ACP rejected the request.")
                return message["result"], text
            if collect and message.get("method") == "session/update":
                update = message["params"]["update"]
                kind = update.get("sessionUpdate")
                if kind == "tool_call":
                    text = ""
                elif kind == "agent_message_chunk" and update["content"].get("type") == "text":
                    text = (text + update["content"]["text"])[:16000]
        raise WorkerError("The ACP worker exited before finishing.")

    async def turn(self, session, text, cancelled):
        turn = asyncio.create_task(self.request("session/prompt", {
            "sessionId": session, "prompt": [{"type": "text", "text": text}],
        }, collect=True))
        try:
            while not turn.done():
                if cancelled():
                    await self.send("session/cancel", {"sessionId": session})
                    try:
                        await asyncio.wait_for(turn, 3)
                    except (TimeoutError, WorkerError):
                        pass
                    raise Stopped
                await asyncio.wait({turn}, timeout=0.1)
            if cancelled():
                raise Stopped
            result, answer = turn.result()
            if result.get("stopReason") != "end_turn" or not answer.strip():
                raise WorkerError("The worker did not produce a complete answer.")
            return answer.strip()
        finally:
            if not turn.done():
                turn.cancel()
                await asyncio.gather(turn, return_exceptions=True)


class Docker:
    def __init__(self, image, network, model_config, model):
        if not re.fullmatch(r"(?:[^\s]+@)?sha256:[0-9a-f]{64}", image):
            raise ValueError("pin worker_image by digest")
        if os.getuid() == 0 or network in ("", "host", "bridge", "none") or ":" in network:
            raise ValueError("use a non-root service account and a dedicated inference network")
        network_info = subprocess.check_output(["docker", "network", "inspect", network], timeout=10)
        if not json.loads(network_info)[0]["Internal"]:
            raise ValueError("worker_network must be an internal Docker network")
        for file in ("models.json", "settings.json"):
            if not (model_config / file).is_file():
                raise ValueError("worker configuration requires models.json and settings.json")
        self.image, self.network = image, network
        self.config, self.model = model_config, model

    @asynccontextmanager
    async def connect(self, checkout, state, edit):
        if any("," in str(path) for path in (checkout, state, self.config)):
            raise WorkerError("Worker mount paths cannot contain commas.")
        name = f"cupel-linear-{uuid.uuid4().hex}"
        cmd = ["docker", "run", "--pull=never", "--rm", "-i", "--name", name,
               "--network", self.network, "--user", f"{os.getuid()}:{os.getgid()}",
               "--read-only", "--cap-drop=ALL", "--security-opt=no-new-privileges",
               "--pids-limit=64", "--memory=768m", "--cpus=1", "--log-driver=none",
               "--tmpfs", "/tmp:rw,noexec,nosuid,nodev,size=32m", "--workdir", "/repo",
               "--env", "HOME=/tmp", "--env", "CUPEL_HOME=/state",
               "--mount", f"type=bind,src={checkout},dst=/repo" + ("" if edit else ",readonly"),
               "--mount", f"type=bind,src={state},dst=/state/sessions"]
        for file in ("models.json", "settings.json"):
            cmd += ["--mount", f"type=bind,src={self.config / file},dst=/state/{file},readonly"]
        cmd += ["--entrypoint", "/usr/local/bin/cupel-acp", self.image,
                "--model", self.model, "--worker", "edit" if edit else "read"]
        process = await asyncio.create_subprocess_exec(*cmd, stdin=asyncio.subprocess.PIPE,
            stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.DEVNULL, limit=2**21)
        try:
            yield ACP(process)
        finally:
            process.stdin.close()
            try:
                await asyncio.wait_for(process.wait(), 2)
            except TimeoutError:
                cleanup = await asyncio.create_subprocess_exec("docker", "rm", "-f", name,
                    stdout=asyncio.subprocess.DEVNULL, stderr=asyncio.subprocess.DEVNULL)
                try:
                    await asyncio.wait_for(cleanup.wait(), 3)
                except TimeoutError:
                    cleanup.kill()
                    await cleanup.wait()
                if process.returncode is None:
                    process.kill()
                    await process.wait()


def files_at(root):
    result = {}
    for path in root.rglob("*"):
        mode = path.lstat().st_mode
        if stat.S_ISDIR(mode):
            continue
        if not stat.S_ISREG(mode):
            raise WorkerError("The proposed changes contain a non-regular file.")
        result[path.relative_to(root).as_posix()] = (path, "100755" if mode & 0o111 else "100644")
    return result


def changes_between(before, after):
    original, edited = files_at(before), files_at(after)
    changes = []
    total = 0
    for name in sorted(original.keys() | edited.keys()):
        old, new = original.get(name), edited.get(name)
        if old and new and old[1] == new[1] and old[0].read_bytes() == new[0].read_bytes():
            continue
        parts = [part.casefold() for part in PurePosixPath(name).parts]
        if any(part in {".git", ".github", ".cupel", ".gitmodules", ".gitattributes"} for part in parts):
            raise WorkerError("The proposed changes modify protected repository metadata.")
        if len(changes) >= 50 or any(ord(char) < 32 or ord(char) > 126 for char in name):
            raise WorkerError("The proposed changes exceed the patch policy.")
        path, mode = new or old
        total += path.stat().st_size
        if total > 2 * 1024 * 1024:
            raise WorkerError("The proposed patch is too large.")
        changes.append((name, mode, path.read_bytes() if new else None))
    if not changes:
        raise WorkerError("The worker made no changes to publish.")
    return changes


class Publisher:
    def __init__(self, upstream_token, fork_token):
        self.upstream_token, self.fork_token = upstream_token, fork_token

    @staticmethod
    def api(repo, suffix, token, body=None):
        return request_json(f"https://api.github.com/repos/{repo}{suffix}",
            data=json.dumps(body).encode() if body is not None else None,
            headers={"Authorization": f"Bearer {token}", "Accept": "application/vnd.github+json",
                     "Content-Type": "application/json", "User-Agent": "Cupel-Linear"})

    def publish(self, repo, revision, entries, cancelled):
        upstream, fork, branch = repo["github"], repo["fork"], repo["branch"]

        def call(target, endpoint, token, body=None):
            if cancelled():
                raise Stopped
            return self.api(target, endpoint, token, body)

        info = call(fork, "", self.fork_token)
        if (fork.casefold() == upstream.casefold() or not info.get("fork") or not info.get("private") or
                info.get("parent", {}).get("full_name", "").casefold() != upstream.casefold()):
            raise WorkerError("Publishing requires a private fork of the allowlisted repository.")
        up = call(upstream, "", self.upstream_token)
        if not up.get("private") or up["default_branch"] != branch:
            raise WorkerError("The configured base must be the default branch of a private repository.")
        base = call(upstream, f"/git/ref/heads/{branch}", self.upstream_token)
        if base["object"]["sha"] != revision:
            raise WorkerError("The operator's mirror is behind the GitHub default branch. Refresh it and retry.")
        head = f"cupel-linear/{uuid.uuid4().hex}"
        commit = call(upstream, f"/git/commits/{revision}", self.upstream_token)
        tree = []
        for path, mode, content in entries:
            blob = None if content is None else call(fork, "/git/blobs", self.fork_token, {
                "content": base64.b64encode(content).decode(), "encoding": "base64",
            })["sha"]
            tree.append({"path": path, "mode": mode, "type": "blob", "sha": blob})
        tree = call(fork, "/git/trees", self.fork_token, {"base_tree": commit["tree"]["sha"], "tree": tree})
        commit = call(fork, "/git/commits", self.fork_token, {"message": "Implement delegated Linear work",
            "parents": [revision], "tree": tree["sha"]})
        call(fork, "/git/refs", self.fork_token, {"ref": f"refs/heads/{head}", "sha": commit["sha"]})
        paths = "\n".join(f"- `{path.replace('`', '')}`" for path, _, _ in entries)
        pr = call(upstream, "/pulls", self.upstream_token, {
            "title": "Cupel: delegated Linear implementation", "head": f"{fork.split('/')[0]}:{head}",
            "head_repo": fork.split('/')[1], "base": branch, "draft": True, "maintainer_can_modify": False,
            "body": f"Changed files:\n{paths}\n\nChecks: patch size, file type and protected paths. No repository tests ran.",
        })
        url = pr["html_url"]
        if not re.fullmatch(rf"https://github\.com/{re.escape(upstream)}/pull/[1-9][0-9]*", url, re.I):
            raise WorkerError("GitHub returned an unexpected pull request URL.")
        return url


class Runner:
    def __init__(self, root, worker, repos, publisher=None):
        self.root, self.worker, self.repos, self.publisher = root, worker, repos, publisher

    def revision(self, repo):
        return git(repo["mirror"], "rev-parse", "--verify", f'refs/heads/{repo["branch"]}^{{commit}}').decode().strip()

    async def run(self, event, repo_name, revision, session, remember, cancelled, edit=False):
        repo = self.repos[repo_name]
        with tempfile.TemporaryDirectory(dir=self.root) as tmp:
            checkout, original = Path(tmp) / "repo", Path(tmp) / "original"
            checkout.mkdir()
            await asyncio.to_thread(snapshot, repo["mirror"], revision, checkout)
            if edit:
                original.mkdir()
                await asyncio.to_thread(snapshot, repo["mirror"], revision, original)
            if cancelled():
                raise Stopped
            state = self.root / "transcripts" / (event["key"] if edit else event["session"])
            state.mkdir(parents=True, exist_ok=True)
            async with self.worker.connect(checkout, state, edit) as acp:
                async with asyncio.timeout(300):
                    init, _ = await acp.request("initialize", {"protocolVersion": 1, "clientCapabilities": {}})
                    if init.get("protocolVersion") != 1:
                        raise WorkerError("The worker does not support ACP v1.")
                    params = {"cwd": "/repo", "mcpServers": []}
                    if cancelled():
                        raise Stopped
                    if session:
                        await acp.request("session/load", params | {"sessionId": session})
                    else:
                        opened, _ = await acp.request("session/new", params)
                        session = opened["sessionId"]
                        if not edit:
                            remember(session)
                    if cancelled():
                        raise Stopped
                    answer = await acp.turn(session, event["text"], cancelled)
            if edit:
                changes = await asyncio.to_thread(changes_between, original, checkout)
                listed = await asyncio.to_thread(git, repo["mirror"], "ls-tree", "-r", "-z", "--name-only", revision)
                tracked = set(listed.split(b"\0"))
                if any(path.encode() in tracked and not (original / path).is_file() for path, _, _ in changes):
                    raise WorkerError("The patch targets a file omitted from the repository snapshot.")
                url = await asyncio.to_thread(self.publisher.publish, repo, revision, changes, cancelled)
                paths = ", ".join(f"`{path.replace('`', '')}`" for path, _, _ in changes)
                return f"Draft PR: {url}\n\nChanged: {paths}.\n\nChecks: patch size, file type, and protected paths. No repository tests ran.", url
            return answer, None

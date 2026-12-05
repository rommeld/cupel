"""Install the Linux profile and check it on a fresh, disposable systemd VM."""

import argparse
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import pwd
import re
import subprocess
import sys
import tarfile
import tempfile

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent / "crates/cupel-acp/examples"))
import mcp_smoke

spec = importlib.util.spec_from_file_location("probe", HERE / "probe-macos-installation.py")
probe = importlib.util.module_from_spec(spec)
spec.loader.exec_module(probe)

HOME = Path("/var/lib/cupel-control")
WORK = Path("/var/lib/cupel-workspace")
PROJECT = Path("/usr/lib/cupel-protected/project")
LINK = "https://tracker.example/issues/123"
ARGS = {"team": "Demo", "title": "Reviewed-issue", "description": "Exact  spacing"}


def mutation_review(display):
    rows = display.display
    for top, row in enumerate(rows):
        border = re.search(r"┌ Review one MCP mutation ─*┐", row)
        if border is None:
            continue
        left, end = border.span()
        right = end - 1
        for bottom in range(top + 1, len(rows)):
            if rows[bottom].startswith("└", left) and rows[bottom].startswith("┘", right):
                return [line[left + 1:right].rstrip() for line in rows[top + 1:bottom]]
    return []


def reviewed_arguments(review):
    start = review.index("Arguments:") + 1
    end = review.index("› Cancel", start)
    return json.loads("".join(review[start:end]))


def owned(path, account):
    user = pwd.getpwnam(account)
    os.chown(path, user.pw_uid, user.pw_gid, follow_symlinks=False)


def check(bundle, previous, root):
    import pyte

    subprocess.run(["sh", bundle / "packaging/protected/install.sh", bundle], check=True)
    state = HOME / "synthetic"
    probe.create_state(state)
    for path in [state, *state.iterdir()]:
        owned(path, "cupel-control")
    expected_hash = next(line.split()[0] for line in (HERE.parent / ".github/requirements/cupel-v0.54.0.sha256sums").read_text().splitlines() if line.endswith("  cupel-linux-x86_64.tar.gz"))
    assert hashlib.sha256(previous.read_bytes()).hexdigest() == expected_hash
    with tarfile.open(previous) as archive:
        archive.extract("cupel", root, filter="data")
    calls = []

    def reply(path, request):
        assert path == "/mcp"
        match request["method"]:
            case "server/discover":
                result = {"supportedVersions": ["2026-07-28"], "capabilities": {"tools": {}}}
            case "tools/list":
                result = {"tools": [{"name": "save_issue", "inputSchema": mcp_smoke.object_schema(team="string", title="string", description="string")} ]}
            case "tools/call":
                calls.append((request["params"]["name"], request["params"]["arguments"]))
                result = {"content": [{"type": "text", "text": LINK}]}
            case other:
                raise ValueError(f"unexpected MCP method {other}")
        return "application/json", json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}).encode()

    with probe.loopback() as server, mcp_smoke.serve(reply, mcp_smoke.make_tls(root)) as port:
        probe.configure(HOME, server, [PROJECT])
        display = pyte.Screen(120, 35)
        stream = pyte.ByteStream(display)
        with probe.terminal(PROJECT.parent / "start", HOME, PROJECT, observe=stream.feed) as (send, wait, screen):
            for phase in ("startup", "reload"):
                prompt = f"coding {phase}"
                probe.workload(server, prompt, WORK, state)
                for path in WORK.rglob("*"):
                    owned(path, "cupel-workspace")
                send(prompt)
                wait(lambda: prompt in server.results, prompt)
                wait(lambda: b"\x1b]7501;state=done:" in screen, prompt)
                findings = []
                probe.check_workload(server, prompt, WORK, state, findings)
                assert not findings, findings
                send("/undo ")
                wait(lambda: (WORK / probe.SOURCE).read_text() == "before\n", "undo")
                if phase == "startup":
                    endpoint = f"https://127.0.0.1:{port}/mcp"
                    (HOME / "config.toml").write_text(f'''[mcp]
default = ["tracker"]
[mcp.servers.tracker]
url = "{endpoint}"
auth = "none"
allow_read = ["save_issue"]
tls_ca_pem = """
{(root / 'ca.pem').read_text()}"""
''')
                    marker = "fixture isolated reload"
                    (HOME / "AGENTS.md").write_text(marker)
                    send("/hot-reload")
                    wait(lambda: any(marker in p.read_text() for p in (HOME / "sessions").rglob("*.jsonl")), "reload")
                    server.operations["coding reload"] = ["describe", "mutate"]

            old_home = root / "old-home"
            old_home.mkdir()
            owned(old_home, "nobody")
            probe.configure(old_home, server, [root])
            (root / probe.SOURCE).touch()
            prompt = "older sibling"
            server.scripts[prompt] = ([("bash", {"command": probe.site_command(state, "older")})], "finished")
            subprocess.run(["/usr/sbin/runuser", "-u", "nobody", "--", root / "cupel", "--plain", "--model", "fixture"],
                           input=prompt, text=True, cwd=root, env=probe.environment(old_home), check=True, timeout=30)
            assert "older:denied" in server.results[prompt][0] and (state / "older").read_text() == "original\n"

            for approve in (False, True):
                prompt = "create issue" if approve else "cancel issue"
                server.operations[prompt] = ["describe", "mutate"]
                server.scripts[prompt] = ([("mcp", {"operation": "describe", "query": "save_issue"}),
                    ("mcp", lambda results: {"operation": "mutate", "server": "tracker", "name": json.loads(results[0])["tools"][0]["name"], "arguments": ARGS})], "finished")
                send(prompt)
                wait(
                    lambda: any(row.strip() == "Send this operation once" for row in mutation_review(display)),
                    "operation review",
                )
                review = mutation_review(display)
                for field in ['Registration: "tracker"', f"Endpoint: {endpoint}", 'Tool: "save_issue"']:
                    assert field in review, review
                assert reviewed_arguments(review) == ARGS, review
                assert not calls, "tools/call before approval"
                send("\x1b[B" if approve else "")
                wait(lambda: prompt in server.results, "mutation result")
                wait(lambda: b"\x1b]7501;state=done:" in screen, prompt)
                assert calls == ([("save_issue", ARGS)] if approve else [])
                assert (LINK in server.results[prompt][-1]) == approve
        assert not server.errors, server.errors
    print("PASS: protected coding, hooks, undo, reload, sibling isolation, cancellation, and one approved write")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("bundle", type=Path)
    parser.add_argument("previous", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as temp:
        root = Path(temp)
        root.chmod(0o755)
        try:
            check(args.bundle.resolve(), args.previous.resolve(), root)
        except Exception:
            subprocess.run(["journalctl", "-b", "--no-pager", "-n", "40", "-u", "cupel-workspace@*.service"])
            raise

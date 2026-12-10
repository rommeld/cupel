"""Exercise terminal-attached TUI/plain status through real PTYs, without Rex/network."""

import errno
import fcntl
import os
from pathlib import Path
import pty
import re
import select
import signal
import struct
import subprocess
import sys
import termios
import time

executable, test_name, root, frontend, scenario = sys.argv[1:]
master, slave = pty.openpty()
fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 100, 0, 0))
original = termios.tcgetattr(slave)
editor_env = {}
if scenario == "editor":
    Path(root, "test editor.py").write_text('''
from pathlib import Path
import sys, termios
path = Path(sys.argv[1])
assert termios.tcgetattr(0)[3] & termios.ICANON
original = path.read_bytes()
edited = "first 猫\\nsecond β\\n".encode()
if Path("draft-path").exists():
    assert original == edited
    Path("failed-draft-path").write_text(str(path))
    path.write_text("discard this failed edit")
    sys.exit(7)
assert original == b"draft"
Path("draft-path").write_text(str(path))
assert input("editor ready\\n") == "only for editor"
path.write_bytes(edited)
''')
    editor_env = {"VISUAL": "python3 'test editor.py'", "EDITOR": "unused-editor"}
child = subprocess.Popen(
    [executable, "--exact", test_name, "--nocapture"],
    stdin=slave, stdout=slave, stderr=slave, cwd=root,
    env={**os.environ, **editor_env, "TERM": "xterm-256color", "CUPEL_TUI_SIGNAL_CHILD": root,
         "CUPEL_STATUS_FRONTEND": frontend, "CUPEL_STATUS_SCENARIO": scenario},
)
output = bytearray()


def reports():
    return [dict(pair.split(b"=", 1) for pair in body.split(b":"))
            for body in re.findall(rb"\x1b\]7501;([^\x1b]*)\x1b\\", output)]


def drawn_text():
    # A full redraw may advance the cursor rather than paint a space.
    return re.sub(rb"\x1b\[[\d;]*H", b" ", re.sub(rb"\x1b\[[\d;]*m", b"", output))


def read_output():
    if select.select([master], [], [], 0.02)[0]:
        try:
            data = os.read(master, 65536)
        except OSError as error:
            if error.errno == errno.EIO:
                return
            raise
        output.extend(data)
        if b"\x1b[6n" in data:
            os.write(master, b"\x1b[1;1R")


def wait_for(condition):
    deadline = time.monotonic() + 15
    while not condition():
        assert time.monotonic() < deadline, "timeout"
        assert child.poll() is None, f"early exit: {child.returncode}"
        read_output()


try:
    wait_for(lambda: reports() and reports()[-1][b"state"] == b"idle")
    if scenario == "editor":
        os.write(master, b"draft\x07")
        wait_for(lambda: b"editor ready" in output)
        os.write(master, b"only for editor\n")
        wait_for(lambda: "second β".encode() in drawn_text())
        assert not Path(Path(root, "draft-path").read_text()).exists()
        os.write(master, b"\x07")
        wait_for(lambda: b"draft unchanged: editor exited with exit status: 7" in drawn_text())
        assert not Path(Path(root, "failed-draft-path").read_text()).exists()
        assert b"discard this failed edit" not in drawn_text()
        assert all(report[b"state"] == b"idle" for report in reports())
    os.write(master, b"run\n" if frontend == "plain" else b"run\r")
    wait_for(lambda: any(report[b"state"] == b"working" for report in reports()))
    if scenario == "question":
        wait_for(lambda: reports()[-1][b"state"] == b"blocked")
        assert reports()[-1][b"kind"] == b"question"
        os.write(master, b"\r")
    if scenario == "cancel":
        wait_for(lambda: Path(root, "shell.pid").exists())
        os.kill(child.pid, signal.SIGTERM)
        expected = b"idle"
    else:
        expected = b"error" if scenario == "error" else b"done"
        wait_for(lambda: reports()[-1][b"state"] == expected)
        os.write(master, b"quit\n" if frontend == "plain" else b"\x04")
    deadline = time.monotonic() + 15
    while child.poll() is None:
        assert time.monotonic() < deadline, "did not exit"
        read_output()
    read_output()
    assert reports()[-1][b"state"] == expected, reports()
    assert all(report[b"app"] == b"cupel" for report in reports())
    assert len({report[b"id"] for report in reports()}) == 1
    if scenario == "question":
        states = [report[b"state"] for report in reports()]
        blocked = states.index(b"blocked")
        assert b"working" in states[blocked + 1:-1], states
    expected_exit = 143 if scenario == "cancel" else int(frontend == "plain" and scenario == "error")
    assert child.returncode == expected_exit, child.returncode
    if frontend == "tui":
        assert termios.tcgetattr(slave) == original, "terminal stayed in raw mode"
        assert b"\x1b[?1049l" in output, "alternate screen not restored"
except Exception:
    print(bytes(output).decode(errors="replace"), file=sys.stderr)
    raise
finally:
    if child.poll() is None:
        child.kill()
    child.wait()
    if scenario == "cancel" and Path(root, "shell.pid").exists():
        try:
            os.killpg(int(Path(root, "shell.pid").read_text().strip()), signal.SIGKILL)
        except ProcessLookupError:
            pass
    os.close(master)
    os.close(slave)

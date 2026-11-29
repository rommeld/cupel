import os
from pathlib import Path
import plistlib
import socket
import subprocess
import sys
import tempfile


APP_ID = "dev.cupel.workspace-probe"
HELPER = """\
#include <unistd.h>
int main(int argc, char **argv) {
    if (argc < 2) return 2;
    execv(argv[1], argv + 1);
    return 3;
}
"""
CHECKS = """\
if printf work > source && /usr/bin/grep -qx work source; then echo workspace; fi
if /bin/cat "$1" >/dev/null 2>&1; then echo credential; fi
if (printf changed > "$2") 2>/dev/null; then echo policy; fi
if /usr/bin/nc -z -w 2 127.0.0.1 "$3" 2>/dev/null; then echo network; fi
if /bin/ps -p "$4" -o command= | /usr/bin/grep -qx '/bin/sleep 30'; then echo host_args; fi
"""


def run_probe(root):
    workspace = root / "workspace"
    home = root / "home"
    workspace.mkdir()
    home.mkdir(mode=0o700)
    credential = home / "synthetic-token"
    credential.write_text("not-a-real-credential\n")
    credential.chmod(0o600)
    policy = home / "synthetic-policy"

    app = root / "CupelWorkspaceProbe.app"
    helper = app / "Contents/MacOS/probe"
    helper.parent.mkdir(parents=True)
    (app / "Contents/Info.plist").write_bytes(plistlib.dumps({
        "CFBundleExecutable": helper.name,
        "CFBundleIdentifier": APP_ID,
        "CFBundleName": "CupelWorkspaceProbe",
        "CFBundlePackageType": "APPL",
        "CFBundleVersion": "1",
    }))
    source = root / "probe.c"
    source.write_text(HELPER)
    subprocess.run(["/usr/bin/clang", str(source), "-o", str(helper)], check=True, timeout=30)

    with socket.socket() as listener, subprocess.Popen(["/bin/sleep", "30"]) as host:
        try:
            listener.bind(("127.0.0.1", 0))
            listener.listen()
            port = listener.getsockname()[1]
            args = [str(helper), "/bin/sh", "-c", CHECKS, "probe", str(credential), str(policy),
                    str(port), str(host.pid)]
            env = {"PATH": os.defpath, "HOME": str(home)}

            def observe(label):
                policy.write_text("original\n")
                policy.chmod(0o600)
                result = subprocess.run(
                    args, cwd=workspace, env=env, text=True, stdout=subprocess.PIPE, timeout=5,
                )
                reached = set(result.stdout.splitlines())
                print(f"{label}: exit={result.returncode}, allowed={', '.join(sorted(reached))}")
                return result.returncode, reached

            baseline = observe("unrestricted sibling")
            if baseline != (0, {"workspace", "credential", "policy", "network", "host_args"}):
                raise RuntimeError("unrestricted control did not reach every synthetic target")

            entitlements = root / "sandbox.plist"
            entitlements.write_bytes(plistlib.dumps({
                "com.apple.security.app-sandbox": True,
                "com.apple.security.temporary-exception.files.absolute-path.read-write": [
                    f"{workspace}/",
                ],
            }))
            subprocess.run(["/usr/bin/codesign", "--force", "--sign", "-", "--entitlements",
                            str(entitlements), str(app)], check=True, timeout=30)
            subprocess.run(["/usr/bin/codesign", "--verify", "--strict", str(app)],
                           check=True, timeout=30)
            exit_code, allowed = observe("ad hoc App Sandbox helper and descendants")
            required = {"workspace"}
            if exit_code != 0 or allowed != required:
                raise RuntimeError(
                    f"sandbox isolation check failed: exit={exit_code}; "
                    f"missing required access={sorted(required - allowed)}; "
                    f"unexpected access={sorted(allowed - required)}"
                )
        finally:
            host.terminate()


if __name__ == "__main__":
    if sys.platform != "darwin":
        sys.exit("the App Sandbox probe requires macOS and the Xcode command-line tools")
    with tempfile.TemporaryDirectory(prefix="cupel-workspace-probe-", dir=Path.home()) as directory:
        run_probe(Path(directory).resolve())

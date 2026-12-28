"""Check the static site and installation examples without network access."""

from html import unescape
from html.parser import HTMLParser
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import textwrap
import tomllib
import unittest
from unittest.mock import patch
from urllib.parse import unquote, urljoin, urlsplit

import check_website_sftp
import website_release
import website_sftp


ROOT = Path(__file__).resolve().parents[2]
SITE = ROOT / "website"


class Page(HTMLParser):
    def __init__(self, path):
        super().__init__()
        self.ids = set()
        self.links = []
        self.feed(path.read_text())
        self.close()

    def handle_starttag(self, tag, attrs):
        for key, value in attrs:
            if key == "id":
                if value in self.ids:
                    raise ValueError(f"duplicate ID {value}")
                self.ids.add(value)
            if key in ("href", "src"):
                self.links.append(value)


class WebsiteSftpTests(unittest.TestCase):
    def test_full_site_check_is_isolated_and_cleans_up_on_failure(self):
        outcomes = {"success": None, "mismatch": RuntimeError, "missing": RuntimeError,
                    "extra": RuntimeError, "interrupted": ConnectionError, "exists": FileExistsError}
        with tempfile.TemporaryDirectory() as tmp:
            site = Path(tmp)
            (site / "index.html").write_bytes(b"homepage")
            (site / "assets/icons").mkdir(parents=True)
            icon = Path("assets/icons/image.ico")
            (site / icon).write_bytes(bytes(range(256)))
            for outcome, error in outcomes.items():
                with self.subTest(outcome=outcome), patch("website_sftp.connection") as connection:
                    calls = []

                    def run(cwd, commands):
                        self.assertNotIn("public_html", commands)
                        calls.append(commands)
                        if commands.startswith("mkdir ") and outcome == "exists":
                            raise FileExistsError
                        if commands.startswith("cd "):
                            self.assertEqual(cwd, site)
                            if outcome == "interrupted":
                                raise ConnectionError
                        if commands.startswith("get -R "):
                            received = shutil.copytree(site, cwd / "received")
                            if outcome == "mismatch":
                                (received / icon).write_bytes(b"wrong")
                            if outcome == "missing":
                                (received / icon).unlink()
                            if outcome == "extra":
                                (received / "leftover").touch()

                    connection.return_value.__enter__.return_value = (run, "/public_html/")
                    if error:
                        with self.assertRaises(error):
                            check_website_sftp.check(site)
                    else:
                        self.assertEqual(check_website_sftp.check(site), 2)
                    self.assertRegex(calls[0], r"^mkdir /cupel-si-check-[0-9a-f]{32}\n$")
                    if outcome == "exists":
                        self.assertEqual(len(calls), 1)
                        continue
                    remote = calls[0].split()[1]
                    self.assertEqual(calls[1], f"put previous {remote}/index.html\n")
                    self.assertTrue(calls[2].startswith(f"cd {remote}\n"))
                    self.assertIn(f"put {icon} ", calls[2])
                    self.assertIn("rename index.html.cupel-upload-", calls[2])
                    if outcome == "interrupted":
                        self.assertIn(f"-rm {remote}/{icon}.cupel-upload-*", calls[-1])
                    else:
                        self.assertEqual(calls[3], f"get -R {remote} received\n")
                    self.assertIn(f"-rm {remote}/{icon}\n", calls[-1])
                    self.assertTrue(calls[-1].endswith(
                        f"-rmdir {remote}/assets/icons\n-rmdir {remote}/assets\nrmdir {remote}\n"))

    def test_requires_an_explicit_web_root_and_valid_port(self):
        target = "deploy@example.com:/public_html/"
        self.assertEqual(website_sftp.destination(target, "22"), ("deploy@example.com", "/public_html/"))
        for invalid in ("-oProxyCommand=x@host:/public_html/", "user@host:/", target + "../",
                        target + "\nquit\n", target + "assets", target + "*/"):
            with self.assertRaises(ValueError):
                website_sftp.destination(invalid, "22")
        for port in ("", "0", "65536", "22\n", "22 -v"):
            with self.assertRaises(ValueError):
                website_sftp.destination(target, port)

    def test_rejects_unsafe_artifacts_before_upload(self):
        with tempfile.TemporaryDirectory() as tmp:
            site = Path(tmp)
            with self.assertRaises(ValueError):
                website_sftp.batch(site, "/public_html/")
            (site / "index.html").touch()
            for name in ("bad\nquit", "*.html", "-r", ".env"):
                path = site / name
                path.touch()
                with self.assertRaises(ValueError):
                    website_sftp.batch(site, "/public_html/")
                path.unlink()
            (site / "linked").symlink_to(site / "index.html")
            with self.assertRaises(ValueError):
                website_sftp.batch(site, "/public_html/")

    def test_stages_the_entire_site_before_replacing_pages(self):
        names = ["index.html", "documentation/index.html", "style.css"]
        with tempfile.TemporaryDirectory() as tmp:
            site = Path(tmp)
            (site / "documentation").mkdir()
            for name in names:
                (site / name).touch()
            lines = website_sftp.batch(site, "/public_html/").splitlines()
        self.assertEqual(lines[0], "cd /public_html/")
        self.assertIn("-mkdir documentation", lines)
        staged = {}
        published = []
        for line in lines[1:]:
            command, *args = line.split()
            self.assertIn(command, ("-mkdir", "put", "chmod", "rename"))
            if command == "put":
                self.assertFalse(published)
                self.assertNotEqual(args[0], args[1])
                staged[args[1]] = args[0]
            elif command == "rename":
                self.assertEqual(staged.pop(args[0]), args[1])
                published.append(args[1])
        self.assertFalse(staged)
        self.assertEqual(published, ["style.css", "documentation/index.html", "index.html"])

    def test_pins_host_and_cleans_up_keys_on_transfer_failure(self):
        config = dict(WEBSITE_TARGET="deploy@example.com:/public_html/", WEBSITE_SSH_PORT="2022",
                      WEBSITE_SSH_KEY="client", WEBSITE_KNOWN_HOSTS="host")
        with patch.dict(os.environ, config), patch("website_sftp.subprocess.run") as run:
            run.side_effect = subprocess.CalledProcessError(1, "sftp")
            with tempfile.TemporaryDirectory() as tmp:
                site = Path(tmp)
                (site / "index.html").touch()
                with self.assertRaises(subprocess.CalledProcessError):
                    website_sftp.publish(site)
            args = run.call_args.args[0]
            self.assertEqual(args[0], "sftp")
            self.assertEqual(args[-1], "deploy@example.com")
            self.assertEqual(args[args.index("-P") + 1], "2022")
            self.assertIn("-oStrictHostKeyChecking=yes", args)
            self.assertIn("-oPreferredAuthentications=publickey", args)
            self.assertTrue(any(arg.startswith("-oUserKnownHostsFile=") for arg in args))
            self.assertTrue(run.call_args.kwargs["check"])
            self.assertFalse(Path(args[args.index("-i") + 1]).parent.exists())


class WebsiteTests(unittest.TestCase):
    def test_release_uses_the_tagged_version(self):
        index = (SITE / "documentation/index.html").read_text()
        for previous, current in [("0.63.9", "0.63.10"), ("0.63.10", "0.64.0"), ("0.64.0", "1.0.0")]:
            rendered = website_release.render(index, f"v{current}", current, previous)
            self.assertIn(f'<span id="cupel-version">{current}</span>', rendered)

    def test_no_release_for_invalid_or_unchanged_versions(self):
        index = (SITE / "documentation/index.html").read_text()
        for tag, current in [("v0.63.1", "0.63.1"), ("v0.62.0", "0.62.0"), ("v0.63.3", "0.63.2")]:
            with self.assertRaises(ValueError):
                website_release.render(index, tag, current, "0.63.1")
        with self.assertRaises(ValueError):
            website_release.version('workspace.package.version = "0.64.0-rc.1"')
        with self.assertRaises(ValueError):
            website_release.render("", "v0.63.2", "0.63.2", "0.63.1")

    def test_links_and_published_files(self):
        pages = {path: Page(path) for path in SITE.rglob("*.html")}
        links = [(path, link) for path, page in pages.items() for link in page.links]
        for name in ("README.md", "CHANGELOG.md", "CONTRIBUTING.md"):
            links.extend((SITE / "index.html", link) for link in re.findall(
                r"https://cupel\.si/[^\s)`<>]*", (ROOT / name).read_text()))
        referenced = {SITE / "index.html"}
        for source, link in links:
            url = urlsplit(urljoin(f"https://cupel.si/{source.relative_to(SITE)}", link))
            if url.hostname != "cupel.si":
                continue
            target = SITE / unquote(url.path.lstrip("/"))
            if target.is_dir():
                target /= "index.html"
            self.assertTrue(target.is_file(), f"{source}: missing {link}")
            if url.fragment:
                self.assertIn(unquote(url.fragment), pages[target].ids, f"{source}: {link}")
            referenced.add(target)
        for path in SITE.rglob("*"):
            self.assertFalse(path.is_symlink(), path)
            if path.is_file() and path.name != ".DS_Store":
                self.assertIn(path, referenced, f"unreferenced website file: {path}")

    def test_install_commands(self):
        home = (SITE / "index.html").read_text()
        command = unescape(re.search(r'<code id="install-command">(.*?)</code>', home, re.S)[1])
        guide = unescape((SITE / "documentation/index.html").read_text())
        self.assertIn(f"<pre><code>{command}</code></pre>", guide)
        readme = (ROOT / "README.md").read_text()
        snippet = readme.split("```sh\n", 1)[1].split("```", 1)[0]
        self.assertEqual(textwrap.dedent(snippet).strip(), command)

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            curl = root / "curl"
            curl.write_text("""#!/bin/sh
while [ "$#" -gt 0 ] && [ "$1" != -o ]; do shift; done
[ "$1" = -o ] || exit 1
case "$TRANSFER" in
  failed) exit 22 ;;
  empty) exit 0 ;;
esac
echo 'echo ran > executed' > "$2"
[ "$TRANSFER" = complete ] || exit 18
""")
            curl.chmod(0o700)
            for transfer in ("failed", "empty", "interrupted", "complete"):
                with self.subTest(transfer=transfer):
                    env = dict(PATH=f"{tmp}:{os.defpath}", TMPDIR=tmp, TRANSFER=transfer)
                    result = subprocess.run(["sh", "-c", command], cwd=root, env=env, timeout=10)
                    self.assertEqual(result.returncode == 0, transfer == "complete")
                    self.assertEqual((root / "executed").exists(), transfer == "complete")
                    self.assertFalse(list(root.glob("cupel.*")))

    def test_unattended_read_example(self):
        guide = (SITE / "documentation/plugins.html").read_text()
        example = guide.split('id="allow-read"', 1)[1].split("<pre><code>", 1)[1].split("</code>", 1)[0]
        mcp = tomllib.loads(unescape(example))["mcp"]
        server = mcp["servers"]["tracker-read"]
        self.assertEqual(server["auth"], "bearer")
        self.assertEqual(server["bearer_token_env_var"], "TRACKER_READ_TOKEN")
        self.assertEqual(server["allow_read"], ["list_issues"])
        self.assertNotIn("permissions", server)
        self.assertEqual(mcp["projects"]["/srv/my-project"]["enable"], ["tracker-read"])


if __name__ == "__main__":
    unittest.main()

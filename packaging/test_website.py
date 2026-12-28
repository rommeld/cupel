"""Check the static site and installation examples without network access."""

from html import unescape
from html.parser import HTMLParser
import os
from pathlib import Path
import re
import subprocess
import tempfile
import textwrap
import tomllib
import unittest
from urllib.parse import unquote, urljoin, urlsplit


ROOT = Path(__file__).resolve().parents[1]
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


class WebsiteTests(unittest.TestCase):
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

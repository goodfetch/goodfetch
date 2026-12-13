"""Unit and integration tests for the Scrapy Layer 3 competitor adapter."""

from __future__ import annotations

import http.server
import importlib.util
import json
import os
import socketserver
import stat
import subprocess
import sys
import tempfile
import threading
import unittest
from pathlib import Path
from typing import TYPE_CHECKING, ClassVar

if TYPE_CHECKING:
    from types import ModuleType


def _load_adapter() -> ModuleType:
    """Load the sibling `adapter.py` regardless of working directory."""
    adapter_path = Path(__file__).resolve().parent / "adapter.py"
    spec = importlib.util.spec_from_file_location("adapter", adapter_path)
    if spec is None or spec.loader is None:
        raise RuntimeError(f"failed to load adapter module from {adapter_path}")
    module = importlib.util.module_from_spec(spec)
    sys.modules["adapter"] = module
    spec.loader.exec_module(module)
    return module


adapter = _load_adapter()


class _FixtureHandler(http.server.BaseHTTPRequestHandler):
    """Serve a deterministic linked site with `/robots.txt` and `/private`."""

    requests_log: ClassVar[list[str]] = []

    def do_GET(self) -> None:
        """Serve linked pages, `/robots.txt`, and disallowed `/private`."""
        self.requests_log.append(self.path)
        if self.path == "/robots.txt":
            body = b"User-agent: *\nDisallow: /sites/*/private\n"
            self._send(200, "text/plain", body)
            return
        if self.path == "/sites/5/private":
            self._send(200, "text/html", b"<html><body>Private</body></html>")
            return
        if self.path.startswith("/sites/5/"):
            page_str = self.path.removeprefix("/sites/5/")
            if page_str.isdigit():
                page_num = int(page_str)
                if 1 <= page_num <= 5:
                    links = []
                    if page_num < 5:
                        links.append(f'<a href="/sites/5/{page_num + 1}">next</a>')
                    links.append('<a href="/sites/5/private">private</a>')
                    joined = "".join(links)
                    html = f"<html><body><h1>Page {page_num}</h1>{joined}</body></html>"
                    self._send(200, "text/html", html.encode("utf-8"))
                    return
        self._send(404, "text/plain", b"not found")

    def _send(self, code: int, content_type: str, body: bytes) -> None:
        self.send_response(code)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, format: str, *args: object) -> None:
        """Silence HTTP server request logging during tests."""
        del format, args


class _ReuseThreadingServer(socketserver.ThreadingMixIn, http.server.HTTPServer):
    daemon_threads = True
    allow_reuse_address = True


class ScrapyAdapterTests(unittest.TestCase):
    """Verify scrapy fairness: persistent warm reactor and Chrome version parity."""

    def test_warm_mode_runs_in_process_across_multiple_trials_without_tempdirs(
        self,
    ) -> None:
        """Run two sequential warm trials under read-only TMPDIR to forbid subprocs."""
        _FixtureHandler.requests_log.clear()
        server = _ReuseThreadingServer(("127.0.0.1", 0), _FixtureHandler)
        port = server.server_address[1]
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        adapter_path = Path(__file__).resolve().parent / "adapter.py"
        try:
            with tempfile.TemporaryDirectory(prefix="gf-scrapy-ro-") as ro_tmp:
                ro_path = Path(ro_tmp)
                ro_path.chmod(0o500)
                env = dict(os.environ)
                env["TMPDIR"] = ro_tmp
                with subprocess.Popen(
                    [sys.executable, str(adapter_path), "--warm"],
                    stdin=subprocess.PIPE,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.PIPE,
                    text=True,
                    env=env,
                ) as proc:
                    try:
                        assert proc.stdin is not None
                        assert proc.stdout is not None
                        ready_line = proc.stdout.readline()
                        self.assertTrue(ready_line, "warm adapter must emit ready")
                        ready = json.loads(ready_line)
                        self.assertEqual(ready["type"], "ready")
                        self.assertEqual(ready["pid"], proc.pid)

                        # Trial 1: raw crawl
                        spec1 = {
                            "scenario": "raw",
                            "seed_url": f"http://127.0.0.1:{port}/sites/5/1",
                            "expected_pages": 5,
                            "concurrency": 4,
                            "respect_robots": False,
                            "render_js": False,
                        }
                        proc.stdin.write(
                            json.dumps({"type": "run", "id": "t1", "spec": spec1})
                            + "\n",
                        )
                        proc.stdin.flush()
                        done1 = json.loads(proc.stdout.readline())
                        self.assertEqual(done1["type"], "done", done1)
                        self.assertEqual(done1["id"], "t1")
                        self.assertTrue(done1["result"]["ok"], done1)
                        self.assertEqual(done1["result"]["pages_fetched"], 5)

                        # Trial 2: polite crawl in the same persistent warm process
                        _FixtureHandler.requests_log.clear()
                        spec2 = {
                            "scenario": "raw",
                            "seed_url": f"http://127.0.0.1:{port}/sites/5/1",
                            "expected_pages": 5,
                            "concurrency": 4,
                            "respect_robots": True,
                            "render_js": False,
                        }
                        proc.stdin.write(
                            json.dumps({"type": "run", "id": "t2", "spec": spec2})
                            + "\n",
                        )
                        proc.stdin.flush()
                        done2 = json.loads(proc.stdout.readline())
                        self.assertEqual(done2["type"], "done", done2)
                        self.assertEqual(done2["id"], "t2")
                        self.assertTrue(done2["result"]["ok"], done2)
                        self.assertEqual(done2["result"]["pages_fetched"], 5)
                        self.assertIn("/robots.txt", _FixtureHandler.requests_log)
                        self.assertNotIn(
                            "/sites/5/private",
                            _FixtureHandler.requests_log,
                        )

                        proc.stdin.write(json.dumps({"type": "quit"}) + "\n")
                        proc.stdin.flush()
                        exit_code = proc.wait(timeout=15)
                        self.assertEqual(exit_code, 0)
                    finally:
                        if proc.poll() is None:
                            proc.kill()
                            proc.wait(timeout=5)
                        ro_path.chmod(0o700)
        finally:
            server.shutdown()
            server.server_close()

    def test_chrome_bin_version_parity_and_playwright_settings(self) -> None:
        """Enforce CHROME_BIN parity and wire PLAYWRIGHT_LAUNCH_OPTIONS."""
        with tempfile.TemporaryDirectory(prefix="gf-fake-chrome-") as tmp:
            fake_bin = Path(tmp) / "chrome"
            fake_bin.write_text(
                "#!/bin/sh\necho 'Google Chrome for Testing 156.0.8078.4'\n",
                encoding="utf-8",
            )
            fake_bin.chmod(fake_bin.stat().st_mode | stat.S_IXUSR)

            full_ver = "Google Chrome for Testing 156.0.8078.4"
            info = adapter.resolve_canonical_chrome(
                {},
                env={
                    "CHROME_BIN": str(fake_bin),
                    "GOODFETCH_EXPECTED_CHROME_VERSION": full_ver,
                },
            )
            self.assertEqual(info.executable_path, str(fake_bin))
            self.assertEqual(info.numeric_version, "156.0.8078.4")

            settings_rendered = adapter.build_scrapy_settings(
                {
                    "expected_pages": 5,
                    "concurrency": 4,
                    "respect_robots": False,
                    "render_js": True,
                    "proving_ground_addr": "127.0.0.1:41234",
                },
                chrome_info=info,
            )
            self.assertEqual(
                settings_rendered["PLAYWRIGHT_LAUNCH_OPTIONS"]["executable_path"],
                str(fake_bin),
            )
            self.assertEqual(
                settings_rendered["PLAYWRIGHT_BROWSER_TYPE"],
                "chromium",
            )
            self.assertIn(
                "--host-resolver-rules=MAP *.test 127.0.0.1,MAP *.localhost 127.0.0.1",
                settings_rendered["PLAYWRIGHT_LAUNCH_OPTIONS"]["args"],
            )

            settings_http = adapter.build_scrapy_settings(
                {
                    "expected_pages": 5,
                    "concurrency": 4,
                    "respect_robots": False,
                    "render_js": False,
                },
                chrome_info=None,
            )
            self.assertNotIn("PLAYWRIGHT_LAUNCH_OPTIONS", settings_http)
            self.assertNotIn("DOWNLOAD_HANDLERS", settings_http)

            with self.assertRaisesRegex(RuntimeError, "CHROME_BIN version mismatch"):
                adapter.resolve_canonical_chrome(
                    {},
                    env={
                        "CHROME_BIN": str(fake_bin),
                        "GOODFETCH_EXPECTED_CHROME_VERSION": (
                            "Google Chrome for Testing 155.0.0.1"
                        ),
                    },
                )

            missing = str(Path(tmp) / "does-not-exist")
            with self.assertRaisesRegex(
                RuntimeError,
                "injected CHROME_BIN does not exist",
            ):
                adapter.resolve_canonical_chrome({}, env={"CHROME_BIN": missing})

    def test_extract_handled_fields_scrapy_reads_all_twenty_fields(self) -> None:
        """Verify Scrapy extracts all 20 handled fields from article HTML."""
        from scrapy.http import HtmlResponse

        html = b"""<!doctype html>
<html>
<head><title>  Oak Bench &amp; Co.  </title></head>
<body>
<header><p>Tidewater Supply masthead</p></header>
<nav>
<p>Catalogue index navigation</p>
<a href="/sites/5/1">Home</a>
<ul class="pages">
<li><a href="/sites/5/2">Pine Table</a></li>
<li><a href="/sites/5/3">Cedar Stool</a></li>
</ul>
</nav>
<main>
<article class="item" data-id="S-0000001">
<h1 class="name">Oak Bench</h1>
<p>First paragraph.</p>
<div class="ad-slot"><p>Sponsored offer</p></div>
<p>Second paragraph.</p>
<p>Third paragraph.</p>
</article>
</main>
<footer><p>Tidewater Supply imprint and terms</p></footer>
</body>
</html>"""
        resp = HtmlResponse(url="http://article.localhost/sites/5/1", body=html)
        fields = adapter.extract_handled_fields_scrapy(resp)
        self.assertEqual(len(fields), 20)
        self.assertEqual(fields["title"], "Oak Bench & Co.")
        self.assertEqual(fields["name"], "Oak Bench")
        self.assertEqual(fields["id"], "S-0000001")
        self.assertEqual(fields["home"], "/sites/5/1")
        self.assertEqual(fields["home_label"], "Home")
        self.assertEqual(fields["header"], "Tidewater Supply masthead")
        self.assertEqual(fields["nav"], "Catalogue index navigation")
        self.assertEqual(fields["footer"], "Tidewater Supply imprint and terms")
        self.assertEqual(fields["first_child"], "/sites/5/2")
        self.assertEqual(fields["first_child_name"], "Pine Table")
        self.assertEqual(fields["second_child"], "/sites/5/3")
        self.assertEqual(fields["second_child_name"], "Cedar Stool")
        self.assertEqual(fields["paragraph_1"], "First paragraph.")
        self.assertEqual(fields["paragraph_2"], "Second paragraph.")
        self.assertEqual(fields["paragraph_3"], "Third paragraph.")
        self.assertIsNone(fields["paragraph_4"])
        self.assertIsNone(fields["paragraph_8"])


if __name__ == "__main__":
    unittest.main()

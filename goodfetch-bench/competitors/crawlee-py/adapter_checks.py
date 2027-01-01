"""Unit and integration tests for the Crawlee Python Layer 3 competitor adapter."""

from __future__ import annotations

import asyncio
import http.server
import importlib.util
import socketserver
import stat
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


class CrawleePyAdapterTests(unittest.TestCase):
    """Verify crawlee-py fairness: in-memory storage, HTTP parity, Chrome parity."""

    def test_budget_refusals_do_not_count_as_dispatches(self) -> None:
        """Only one of the seed's two links fits in a two-attempt crawl."""

        class BudgetSite(_FixtureHandler):
            requests_log: ClassVar[list[str]] = []

        with _ReuseThreadingServer(("127.0.0.1", 0), BudgetSite) as server:
            peer = f"127.0.0.1:{server.server_port}"
            thread = threading.Thread(target=server.serve_forever)
            thread.start()
            try:
                result = asyncio.run(
                    adapter.run_trial(
                        {
                            "scenario": "raw",
                            "seed_url": f"http://{peer}/sites/5/1",
                            "proving_ground_addr": peer,
                            "concurrency": 1,
                            "expected_pages": 2,
                        }
                    )
                )
            finally:
                server.shutdown()
                thread.join()
        self.assertTrue(result["ok"], result)
        self.assertEqual(len(BudgetSite.requests_log), 2)
        client = result["http_client"]
        self.assertEqual(client["settings"]["page_budget"], 2)
        self.assertEqual(client["page_attempts"], 2)
        self.assertEqual(client["budget_rejections"], 1)

    def test_http_transport_receives_logical_host_and_navigation_budget(self) -> None:
        """A stalled page must time out after the rules hook without a retry."""
        requests: list[tuple[str, str]] = []
        release = threading.Event()

        class StalledPage(_FixtureHandler):
            def do_GET(self) -> None:
                """Withhold only the page until the client abandons it."""
                requests.append((self.path, self.headers["Host"]))
                # If the timeout is missing, the watchdog serves a valid page
                # so the test fails instead of blocking the runner.
                if self.path == "/robots.txt" or not release.wait(timeout=10):
                    super().do_GET()

        with _ReuseThreadingServer(("127.0.0.1", 0), StalledPage) as server:
            thread = threading.Thread(target=server.serve_forever)
            thread.start()
            peer = f"127.0.0.1:{server.server_port}"
            host = f"polite-1.localhost:{server.server_port}"
            spec = {
                "scenario": "polite",
                "seed_url": f"http://{host}/sites/5/1",
                "proving_ground_addr": peer,
                "respect_robots": True,
                "expected_pages": 1,
                "timeout_ms": 1000,
            }
            try:
                result = asyncio.run(adapter.run_trial(spec))
            finally:
                release.set()
                server.shutdown()
                thread.join()
        self.assertFalse(result["ok"], result)
        self.assertEqual(result["pages_fetched"], 0)
        self.assertEqual(requests, [("/robots.txt", host), ("/sites/5/1", host)])
        self.assertEqual(result["http_client"]["page_attempts"], 1)
        self.assertEqual(result["http_client"]["settings"]["request_timeout_ms"], 1000)

    def test_http_trials_create_no_temp_dirs_and_isolate_warm_runs(self) -> None:
        """Run two consecutive HTTP trials with read-only tempdir to forbid churn."""
        _FixtureHandler.requests_log.clear()
        server = _ReuseThreadingServer(("127.0.0.1", 0), _FixtureHandler)
        port = server.server_address[1]
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        orig_tempdir = tempfile.tempdir
        try:
            with tempfile.TemporaryDirectory(prefix="gf-ro-tmpdir-") as ro_tmp:
                ro_path = Path(ro_tmp)
                ro_path.chmod(0o500)
                tempfile.tempdir = ro_tmp
                try:
                    spec1 = {
                        "scenario": "raw",
                        "seed_url": f"http://127.0.0.1:{port}/sites/5/1",
                        "proving_ground_addr": f"127.0.0.1:{port}",
                        "expected_pages": 5,
                        "concurrency": 4,
                        "respect_robots": False,
                        "render_js": False,
                    }
                    result1 = asyncio.run(adapter.run_trial(spec1))
                    self.assertTrue(result1["ok"], result1)
                    self.assertEqual(result1["pages_fetched"], 5)
                    self.assertFalse(result1["browser_launched"])

                    _FixtureHandler.requests_log.clear()
                    spec2 = {
                        "scenario": "raw",
                        "seed_url": f"http://127.0.0.1:{port}/sites/5/1",
                        "proving_ground_addr": f"127.0.0.1:{port}",
                        "expected_pages": 5,
                        "concurrency": 4,
                        "respect_robots": True,
                        "render_js": False,
                    }
                    result2 = asyncio.run(adapter.run_trial(spec2))
                    self.assertTrue(result2["ok"], result2)
                    self.assertEqual(result2["pages_fetched"], 5)
                    self.assertFalse(result2["browser_launched"])
                    self.assertEqual(
                        _FixtureHandler.requests_log.count("/robots.txt"),
                        1,
                        "robots.txt should be fetched exactly once per origin",
                    )
                    self.assertNotIn(
                        "/sites/5/private",
                        _FixtureHandler.requests_log,
                        "disallowed /private URL must not be fetched",
                    )
                finally:
                    tempfile.tempdir = orig_tempdir
                    ro_path.chmod(0o700)
        finally:
            server.shutdown()
            server.server_close()

    def test_chrome_bin_version_parity_enforced(self) -> None:
        """Fail closed when CHROME_BIN is missing or version mismatches expected."""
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

            info_num = adapter.resolve_canonical_chrome(
                {},
                env={
                    "CHROME_BIN": str(fake_bin),
                    "GOODFETCH_EXPECTED_CHROME_VERSION": "156.0.8078.4",
                },
            )
            self.assertEqual(info_num.numeric_version, "156.0.8078.4")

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

    def test_extract_handled_fields_lxml_reads_all_twenty_fields(self) -> None:
        """Verify crawlee-py extracts all 20 handled fields from article HTML."""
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
        links, fields = adapter.parse_page(html, handled=True)
        self.assertEqual(links, ["/sites/5/1", "/sites/5/2", "/sites/5/3"])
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

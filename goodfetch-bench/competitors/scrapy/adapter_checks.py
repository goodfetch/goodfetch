"""Unit and integration tests for the Scrapy Layer 3 competitor adapter.

Set GOODFETCH_TEST_TOOLS to the manifest containing test_env and CHROME_BIN
to the canonical Chrome executable. Run `uv run --no-sync python adapter_checks.py`.
"""

from __future__ import annotations

import http.server
import importlib.util
import json
import os
import socketserver
import subprocess
import sys
import tempfile
import threading
import unittest
from pathlib import Path
from runpy import run_path
from typing import TYPE_CHECKING, ClassVar

from scrapy.settings import Settings
from scrapy_playwright.handler import Config

if TYPE_CHECKING:
    from types import ModuleType

ADAPTER_PATH = Path(__file__).resolve().with_name("adapter.py")


def _load_adapter() -> ModuleType:
    """Load the sibling `adapter.py` regardless of working directory."""
    spec = importlib.util.spec_from_file_location("adapter", ADAPTER_PATH)
    if spec is None or spec.loader is None:
        raise RuntimeError(f"failed to load adapter module from {ADAPTER_PATH}")
    module = importlib.util.module_from_spec(spec)
    sys.modules["adapter"] = module
    spec.loader.exec_module(module)
    return module


helpers = run_path(str(ADAPTER_PATH.parents[2] / "tests/_adapter_env.py"))
adapter_env = helpers["adapter_env"]
check_chrome = helpers["check_chrome"]
adapter = _load_adapter()


class _FixtureHandler(http.server.BaseHTTPRequestHandler):
    """Serve a deterministic linked site with `/robots.txt` and `/private`."""

    requests_log: ClassVar[list[str]] = []
    rules: ClassVar[bytes] = b"User-agent: *\nDisallow: /sites/*/private\n"

    def do_GET(self) -> None:
        """Serve linked pages, `/robots.txt`, and disallowed `/private`."""
        self.requests_log.append(self.path)
        if self.path.startswith("/render/"):
            self._send(
                200,
                "text/html",
                b"""<!doctype html><ul class="pages"></ul>
<script>
const pages = document.querySelector('ul.pages');
pages.dataset.renderedMarker = localStorage.getItem('trial') || 'fresh';
pages.dataset.renderedContext = localStorage.getItem('trial') || 'root';
pages.dataset.renderedViewport = innerWidth + 'x' + innerHeight;
localStorage.setItem('trial', 'shared');
if (location.pathname == '/render/1') pages.innerHTML = '<a href="/render/2">two</a>';
</script>""",
            )
            return
        if self.path == "/robots.txt":
            self._send(200, "text/plain", self.rules)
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
        """Check changing rules over three warm trials with a read-only TMPDIR."""

        class WarmSite(_FixtureHandler):
            requests_log: ClassVar[list[str]] = []

        folder, env = self.enterContext(adapter_env(self.id(), os.environ))
        diagnostics = self.enterContext((folder / "warm.stderr").open("w+b"))
        server = _ReuseThreadingServer(("127.0.0.1", 0), WarmSite)
        port = server.server_address[1]
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            with tempfile.TemporaryDirectory(dir=folder, prefix="readonly-") as ro_tmp:
                ro_path = Path(ro_tmp)
                ro_path.chmod(0o500)
                env["TMPDIR"] = ro_tmp
                # A host proxy must not change the route to this local site.
                env.update(http_proxy="http://127.0.0.1:1", NO_PROXY="", no_proxy="")
                with subprocess.Popen(
                    [sys.executable, ADAPTER_PATH, "--warm"],
                    stdin=subprocess.PIPE,
                    stdout=subprocess.PIPE,
                    stderr=diagnostics,
                    text=True,
                    cwd=folder,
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
                            "proving_ground_addr": f"127.0.0.1:{port}",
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
                        WarmSite.requests_log.clear()
                        spec2 = {
                            "scenario": "raw",
                            "seed_url": f"http://127.0.0.1:{port}/sites/5/1",
                            "proving_ground_addr": f"127.0.0.1:{port}",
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
                        self.assertEqual(WarmSite.requests_log.count("/robots.txt"), 1)
                        self.assertNotIn("/sites/5/private", WarmSite.requests_log)

                        # The same origin changes its policy between warm jobs.
                        WarmSite.requests_log.clear()
                        WarmSite.rules = b"User-agent: *\nDisallow: /sites/*/5\n"
                        proc.stdin.write(
                            json.dumps({"type": "run", "id": "t3", "spec": spec2})
                            + "\n"
                        )
                        proc.stdin.flush()
                        done3 = json.loads(proc.stdout.readline())
                        self.assertTrue(done3["result"]["ok"], done3)
                        self.assertEqual(WarmSite.requests_log.count("/robots.txt"), 1)
                        self.assertIn("/sites/5/private", WarmSite.requests_log)
                        self.assertNotIn("/sites/5/5", WarmSite.requests_log)

                        proc.stdin.write(json.dumps({"type": "quit"}) + "\n")
                        proc.stdin.flush()
                        exit_code = proc.wait(timeout=15)
                        self.assertEqual(exit_code, 0)
                    finally:
                        if proc.poll() is None:
                            proc.kill()
                            proc.wait(timeout=5)
                        ro_path.chmod(0o700)
        except Exception as error:
            size = diagnostics.seek(0, os.SEEK_END)
            diagnostics.seek(max(0, size - 4096))
            if tail := diagnostics.read():
                error.add_note(tail.decode("utf-8", errors="replace"))
            raise
        finally:
            server.shutdown()
            thread.join()
            server.server_close()

    def test_chrome_bin_version_parity_and_playwright_settings(self) -> None:
        """Wire the verified Chrome executable into Playwright launch options."""
        resolved = check_chrome(self.id(), os.environ, ADAPTER_PATH)
        info = adapter.ChromeBinaryInfo(**resolved)
        settings_rendered = adapter.build_scrapy_settings(
            {
                "expected_pages": 5,
                "concurrency": 4,
                "respect_robots": False,
                "render_js": True,
                "timeout_ms": 3250,
                "proving_ground_addr": "127.0.0.1:41234",
            },
            chrome_info=info,
        )
        self.assertEqual(
            settings_rendered["PLAYWRIGHT_LAUNCH_OPTIONS"]["executable_path"],
            resolved["executable_path"],
        )
        self.assertEqual(settings_rendered["PLAYWRIGHT_BROWSER_TYPE"], "chromium")
        self.assertEqual(len(settings_rendered["DOWNLOAD_HANDLERS"]), 1)
        self.assertEqual(settings_rendered["PLAYWRIGHT_MAX_CONTEXTS"], 1)
        self.assertEqual(settings_rendered["PLAYWRIGHT_MAX_PAGES_PER_CONTEXT"], 4)
        self.assertEqual(
            settings_rendered["PLAYWRIGHT_DEFAULT_NAVIGATION_TIMEOUT"], 3250
        )
        self.assertEqual(settings_rendered["DOWNLOAD_TIMEOUT"], 3.25)
        self.assertIn(
            "--host-resolver-rules=MAP *.test 127.0.0.1,MAP *.localhost 127.0.0.1",
            settings_rendered["PLAYWRIGHT_LAUNCH_OPTIONS"]["args"],
        )

    def _browser_config(self, axis: str, timeout_ms: int) -> Config:
        settings = adapter.build_scrapy_settings(
            {"render_js": True, "guarantee_axis": axis, "timeout_ms": timeout_ms},
            chrome_info=adapter.ChromeBinaryInfo(
                "chrome", "159.0.8154.6", "159.0.8154.6"
            ),
        )
        return Config.from_settings(Settings(settings))

    def test_matched_browser_preserves_subsecond_timeouts(self) -> None:
        """Use the precise job budget for Playwright launch and navigation."""
        config = self._browser_config("matched", 375)
        self.assertEqual(config.launch_options["timeout"], 375)
        self.assertEqual(config.navigation_timeout_ms, 375)
        self.assertEqual(config.download_timeout_secs, 0.375)

    def test_matched_browser_allows_the_full_long_job_timeout(self) -> None:
        """A longer job can exceed Playwright's native launch limit."""
        config = self._browser_config("matched", 300_000)
        self.assertEqual(config.launch_options["timeout"], 300_000)
        self.assertEqual(config.navigation_timeout_ms, 300_000)
        self.assertEqual(config.download_timeout_secs, 300)

    def test_default_browser_keeps_the_native_launch_timeout(self) -> None:
        """The Default axis still only assigns the navigation and download limits."""
        config = self._browser_config("default", 375)
        self.assertNotIn("timeout", config.launch_options)
        self.assertEqual(config.navigation_timeout_ms, 375)
        self.assertEqual(config.download_timeout_secs, 0.375)

    def test_http_settings_omit_playwright_launch_options(self) -> None:
        """Raw crawls need only the HTTP download handler."""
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
        self.assertEqual(list(settings_http["DOWNLOAD_HANDLERS"]), ["http"])

    def test_chrome_rejects_another_build(self) -> None:
        """A successful lookup cannot mask a later pin mismatch."""
        check_chrome(
            self.id(),
            os.environ,
            ADAPTER_PATH,
            reject="Google Chrome for Testing 155.0.0.1",
        )

    def test_chrome_rejects_a_missing_executable(self) -> None:
        """Missing binaries fail before version lookup."""
        folder, _ = self.enterContext(adapter_env(self.id(), os.environ))
        with self.assertRaises(RuntimeError) as failure:
            adapter.resolve_canonical_chrome(
                {}, env={"CHROME_BIN": str(folder / "missing-chrome")}
            )
        self.assertIsNone(failure.exception.__cause__)

    def test_rendered_jobs_share_one_context_only_within_the_trial(self) -> None:
        """Check storage, viewport and actual Chrome identities on two warm jobs."""
        chrome = os.environ.get("CHROME_BIN", "").strip()
        if not chrome:
            self.fail("Set CHROME_BIN to the canonical Chrome executable")
        folder, env = self.enterContext(adapter_env(self.id(), os.environ))
        env["CHROME_BIN"] = str(Path(chrome).resolve(strict=True))
        with _ReuseThreadingServer(("127.0.0.1", 0), _FixtureHandler) as server:
            thread = threading.Thread(target=server.serve_forever)
            thread.start()
            try:
                address = f"127.0.0.1:{server.server_port}"
                viewport = {"width": 923, "height": 711}
                spec = {
                    "scenario": "rendered",
                    "seed_url": f"http://{address}/render/1",
                    "proving_ground_addr": address,
                    "render_js": True,
                    "expected_pages": 2,
                    "concurrency": 2,
                    "extra": {
                        "require_sandbox": False,
                        "viewport": viewport,
                    },
                }
                jobs = [{"type": "run", "id": str(i), "spec": spec} for i in range(2)]
                jobs.append({"type": "quit"})
                proc = subprocess.run(
                    [sys.executable, ADAPTER_PATH, "--warm"],
                    input="".join(json.dumps(job) + "\n" for job in jobs),
                    cwd=folder,
                    env=env,
                    capture_output=True,
                    text=True,
                    timeout=60,
                    check=True,
                )
            finally:
                server.shutdown()
                thread.join()
        messages = [json.loads(line) for line in proc.stdout.splitlines()]
        self.assertEqual(
            [msg["type"] for msg in messages],
            ["ready", "done", "done"],
            proc.stderr[-1000:],
        )
        processes = []
        engine_ids = []
        drivers = []
        engines = []
        for job in messages[1:]:
            result = job["result"]
            self.assertTrue(result["ok"], result)
            self.assertNotIn("http_client", result)
            self.assertEqual(
                [i["script_marker"] for i in result["items"]], ["fresh", "shared"]
            )
            self.assertEqual(
                [i["rendered_page"]["public_context_marker"] for i in result["items"]],
                ["root", "shared"],
            )
            for item in result["items"]:
                self.assertEqual(item["rendered_page"]["viewport"], viewport)
                self.assertEqual(item["rendered_page"]["account"], "public")
            life = result["rendered_lifetime"]
            engine_ids.append(life["engine_instance_id"])
            drivers.append(life["driver_process"])
            self.assertEqual(life["browser_lifetime"], "fresh_per_job")
            self.assertEqual(life["session_reuse"], "shared_within_job")
            if sys.platform.startswith("linux"):
                self.assertEqual(life["sandbox"]["state"], "disabled")
                self.assertEqual(len(life["browser_processes"]), 1)
                self.assertIn("start_time_ticks", life["browser_processes"][0])
                processes.append(life["browser_processes"][0])
                engines.append(life["engine_process"])
        self.assertEqual(drivers[0], drivers[1])
        self.assertNotEqual(engine_ids[0], engine_ids[1])
        if processes:
            self.assertNotEqual(processes[0], processes[1])
            self.assertNotEqual(engines[0], engines[1])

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

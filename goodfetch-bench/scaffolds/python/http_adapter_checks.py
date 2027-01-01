"""Loopback HTTP conformance for each Python crawler's actual warm CLI.

Set GOODFETCH_TEST_TOOLS to the manifest containing test_env.
From competitors/{scrapy,crawlee-py,crawl4ai,scrapling}, run
`uv run --no-sync python ../../scaffolds/python/http_adapter_checks.py`.
"""

from __future__ import annotations

import json
import os
import subprocess
import sys
import threading
import unittest
from collections import Counter
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from runpy import run_path
from typing import Any, ClassVar

adapter_env = run_path(
    str(Path(__file__).resolve().parents[2] / "tests/_adapter_env.py")
)["adapter_env"]
ADAPTER = Path.cwd().name
if ADAPTER not in {"scrapy", "crawlee-py", "crawl4ai", "scrapling"}:
    raise RuntimeError(f"Unsupported directory for HTTP adapter checks: {ADAPTER}")
EXTRACTION = ADAPTER in {"scrapling", "crawl4ai"}
SESSION_POOL = ADAPTER == "scrapling"
# Linux loopback spans 127/8. A second address exposes clients that would
# silently connect to 127.0.0.1 instead of the selected network peer.
PEER = "127.0.0.2" if sys.platform.startswith("linux") else "127.0.0.1"
PARAGRAPHS = [f"Paragraph {i}." for i in range(1, 9)]
ARTICLE = (
    """<!doctype html><html><head><title>Oak &amp; Co.</title></head><body>
<header><p>Masthead</p></header><nav><p>Index</p><a href="/">Home</a>
<ul class="pages"><li><a href="/2">Second</a></li>
<li><a href="/3">Third</a></li></ul></nav>
<article class="item" data-id="7"><h1 class="name">Oak</h1>
<div class="ad-slot"><p>Sponsored offer</p></div>"""
    + "".join(f"<p>Paragraph <strong>{i}</strong>.</p>" for i in range(1, 9))
    + "</article><footer><p>End</p></footer></body></html>"
)


class Fixture(BaseHTTPRequestHandler):
    """Distinguish origins, attempts, redirects and page work on one socket."""

    protocol_version = "HTTP/1.1"
    hits: ClassVar[Counter[str]] = Counter()
    violations: ClassVar[list[str]] = []
    lock: ClassVar[threading.Lock] = threading.Lock()
    fan: ClassVar[threading.Barrier] = threading.Barrier(12, timeout=5)

    def do_GET(self) -> None:
        """Return one deterministic response and record the request."""
        host, _, port = self.headers["host"].partition(":")
        with self.lock:
            self.hits[host + self.path] += 1
            attempt = self.hits[host + self.path]
            previous = getattr(self, "origin", host)
            if previous != host:
                self.violations.append(f"socket shared by {previous} and {host}")
            self.origin = host
            cookie = self.headers.get("Cookie", "")
            if "owner=" in cookie and f"owner={host}" not in cookie:
                self.violations.append(f"{host} received {cookie}")
        if (
            host == "replay.localhost"
            and self.path in {"/moved", "/final"}
            and attempt == 1
        ):
            self.close_connection = True
        elif self.path == "/robots.txt":
            status = {
                "busy.localhost": 429,
                "down.localhost": 503,
                "absent.localhost": 404,
            }.get(host, 200)
            domain = 1 if host == "polite-1.localhost" else 2
            self.respond(
                f"User-agent: *\nDisallow: /sites/*/restricted-{domain}-only\n",
                status,
                "text/plain",
            )
        elif self.path == "/sites/3/1":
            other = f"http://polite-2.localhost:{port}/sites/3"
            self.respond(f"""<a href="/sites/3/restricted-1-only">blocked</a>
                <a href="{other}/restricted-2-only">blocked</a>
                <a href="{other}/restricted-1-only">allowed here</a>
                <a href="{other}/3">last</a>""")
        elif self.path == "/raw":
            self.respond('<a href="/moved">moved</a><a href="/moved#again">same</a>')
        elif self.path == "/keep":
            self.respond('<a href="/disconnect">next</a>')
        elif self.path == "/aliases":
            self.respond("""<a href="/alias-1">first</a>
                <a href="/alias-2">second</a><a href="/last">last</a>""")
        elif self.path in {"/moved", "/alias-1", "/alias-2"}:
            self.send_response(301)
            self.send_header("Location", "/final")
            self.send_header("Content-Length", "0")
            self.end_headers()
        elif self.path == "/article":
            self.respond(ARTICLE)
        elif self.path == "/fan":
            self.respond("".join(f'<a href="/fan/{i}">worker</a>' for i in range(12)))
        elif self.path.startswith("/fan/"):
            try:
                self.fan.wait()
            except threading.BrokenBarrierError:
                self.respond("insufficient workers", 503)
            else:
                self.respond("<p>complete</p>")
        elif self.path.startswith("/status/"):
            self.respond("<p>status</p>", int(self.path.rsplit("/", 1)[-1]))
        elif self.path in {"/drop", "/disconnect"}:
            self.close_connection = True
        else:
            self.respond("<p>end</p>")

    def respond(self, text: str, status: int = 200, mime: str = "text/html") -> None:
        """Write a complete response with a known encoding and length."""
        body = text.encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", f"{mime}; charset=utf-8")
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Set-Cookie", f"owner={self.origin}; Path=/")
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, format: str, *args: object) -> None:
        """Keep protocol checks quiet."""
        del format, args


def trials(port: int) -> list[dict[str, Any]]:
    """Build consecutive trials on one process to expose cache leakage."""
    messages = []

    def add(
        name: str,
        scenario: str,
        path: str,
        count: int = 1,
        host: str = "realistic.localhost",
        *,
        workers: int = 4,
        axis: str = "matched",
        timeout_ms: int = 10000,
    ) -> None:
        messages.append(
            {
                "type": "run",
                "id": name,
                "spec": {
                    "scenario": scenario,
                    "seed_url": f"http://{host}:{port}{path}",
                    "proving_ground_addr": f"{PEER}:{port}",
                    "expected_pages": count,
                    "concurrency": workers,
                    "respect_robots": scenario == "polite",
                    "guarantee_axis": axis,
                    "extract_main_content": scenario == "extraction",
                    "timeout_ms": timeout_ms,
                },
            }
        )

    for mode in ("raw", "realistic"):
        add(mode, mode, "/raw", 2)
    add("aliases", "realistic", "/aliases", 3, "aliases.localhost", workers=1)
    for index in range(2):
        add(f"polite-{index}", "polite", "/sites/3/1", 3, "polite-1.localhost")
    for origin in ("busy", "down", "absent"):
        add(origin, "polite", "/page", host=f"{origin}.localhost")
    for status in ("404", "429", "503"):
        add(status, "raw", f"/status/{status}")
    add("dropped", "raw", "/drop")
    add("keep", "raw", "/keep", 2)
    add(
        "default",
        "raw",
        "/keep",
        2,
        "default.localhost",
        workers=1,
        axis="default",
        timeout_ms=6250,
    )
    add("handled", "handled", "/article")
    add("handled-missing", "handled", "/status/404", host="article.localhost")
    add("handled-drop", "handled", "/drop", host="article.localhost")
    if ADAPTER == "scrapy":
        add("replay", "raw", "/raw", 2, "replay.localhost", workers=1, axis="default")
    if EXTRACTION:
        add("extraction", "extraction", "/article")
    if SESSION_POOL:
        add("fan", "raw", "/fan", 13, workers=12)
    return messages


class HttpAdapterChecks(unittest.TestCase):
    """Verify observable requests and materialized output across real jobs."""

    results: ClassVar[dict[str, dict[str, Any]]]

    @classmethod
    def setUpClass(cls) -> None:
        """Run this adapter's own process and preserve warm-job boundaries."""
        with (
            adapter_env(f"{ADAPTER}-http", os.environ) as (folder, env),
            ThreadingHTTPServer((PEER, 0), Fixture) as server,
        ):
            thread = threading.Thread(target=server.serve_forever)
            thread.start()
            try:
                commands = [*trials(server.server_port), {"type": "quit"}]
                result = subprocess.run(
                    [sys.executable, Path.cwd() / "adapter.py", "--warm"],
                    cwd=folder,
                    env=env,
                    input="".join(json.dumps(command) + "\n" for command in commands),
                    capture_output=True,
                    text=True,
                    timeout=90,
                    check=False,
                )
            finally:
                server.shutdown()
                thread.join()
        if result.returncode:
            raise RuntimeError(result.stderr[-2000:])
        messages = [json.loads(line) for line in result.stdout.splitlines()]
        if not messages or messages[0]["type"] != "ready":
            raise RuntimeError(f"missing ready message: {result.stdout[:300]}")
        cls.results = {m["id"]: m.get("result", m) for m in messages[1:] if "id" in m}

    def test_origin_isolation(self) -> None:
        """A common network address must not merge logical HTTP origins."""
        self.assertEqual(Fixture.violations, [])

    def test_matched_client_counts_pages_before_redirects(self) -> None:
        """Two dispatches cause three HTTP requests, without three attempts."""
        budget, rejections, transport_retries = {
            "scrapy": (None, None, 0),
            "crawlee-py": (2, 0, None),
            "crawl4ai": (None, None, 0),
            "scrapling": (None, None, None),
        }[ADAPTER]
        self.assertEqual(
            self.results["raw"]["http_client"],
            {
                "page_attempts": 2,
                "budget_rejections": rejections,
                "settings": {
                    "worker_limit": 4,
                    "page_budget": budget,
                    "request_timeout_ms": 10000,
                    "retry_limit": 0,
                    "transport_retry_limit": transport_retries,
                    "client_scope": "job",
                    "policy_scope": "disabled",
                    "document_cache": "bypassed",
                },
            },
        )

    def test_redirects(self) -> None:
        """Count each page and redirect hop once per HTTP trial."""
        for path in ("/raw", "/moved", "/final"):
            self.assertEqual(Fixture.hits["realistic.localhost" + path], 2, path)
        for mode in ("raw", "realistic"):
            result = self.results[mode]
            self.assertTrue(result.get("ok"), result)
            self.assertEqual(result["http_client"]["page_attempts"], 2)
            for item in result["items"]:
                self.assertTrue(item["url"].startswith("http://realistic.localhost:"))
            self.assertEqual(
                [item["url"].split("/")[-1] for item in result["items"]],
                ["raw", "final"],
            )

    def test_delivery_target_can_differ_from_attempt_budget(self) -> None:
        """Two distinct links lead to the same final URL on a three-page job."""
        attempts, rejections = {
            "scrapy": (4, None),
            "crawlee-py": (3, 1),
            "crawl4ai": (4, None),
            "scrapling": (4, None),
        }[ADAPTER]
        client = self.results["aliases"]["http_client"]
        self.assertEqual(client["page_attempts"], attempts)
        self.assertEqual(client["budget_rejections"], rejections)
        self.assertEqual(
            sum(
                Fixture.hits[f"aliases.localhost/{path}"]
                for path in ("aliases", "alias-1", "alias-2", "last")
            ),
            attempts,
        )

    def test_rules(self) -> None:
        """Check each discovered origin exactly once per warm trial."""
        for index in range(2):
            result = self.results[f"polite-{index}"]
            self.assertTrue(result.get("ok"), result)
            self.assertEqual(result["http_client"]["page_attempts"], 3)
            self.assertEqual(result["http_client"]["settings"]["policy_scope"], "job")
        hits = {key: n for key, n in Fixture.hits.items() if key.startswith("polite-")}
        self.assertEqual(
            hits,
            {
                "polite-1.localhost/robots.txt": 2,
                "polite-2.localhost/robots.txt": 2,
                "polite-1.localhost/sites/3/1": 2,
                "polite-2.localhost/sites/3/restricted-1-only": 2,
                "polite-2.localhost/sites/3/3": 2,
            },
        )

    def test_rule_errors(self) -> None:
        """Only unavailable 4xx rules other than 429 grant access."""
        for origin, status in (("absent", 404), ("busy", 429), ("down", 503)):
            with self.subTest(origin=origin):
                result = self.results[origin]
                self.assertEqual(Fixture.hits[f"{origin}.localhost/robots.txt"], 1)
                self.assertEqual(
                    Fixture.hits[f"{origin}.localhost/page"], int(status == 404)
                )
                self.assertEqual(result.get("ok"), status == 404, result)

    def test_failed_rules_report_zero_page_dispatches(self) -> None:
        """A policy failure precedes page admission, even on a reused worker."""
        client = self.results["busy"]["http_client"]
        self.assertEqual(client["page_attempts"], 0)
        self.assertEqual(client["settings"]["policy_scope"], "job")

    def test_page_errors(self) -> None:
        """No page retry, false successes or network failures counted as items."""
        for name in ("404", "429", "503", "dropped"):
            with self.subTest(name=name):
                result = self.results[name]
                path = "/drop" if name == "dropped" else f"/status/{name}"
                self.assertEqual(Fixture.hits["realistic.localhost" + path], 1, result)
                self.assertEqual(result.get("ok"), name == "404", result)
                self.assertEqual(
                    result.get("pages_fetched"), int(name == "404"), result
                )

    def test_reused_connection_failure(self) -> None:
        """A socket closed before the next response is a transport failure."""
        result = self.results["keep"]
        self.assertFalse(result.get("ok"), result)
        self.assertEqual(result.get("pages_fetched"), 1, result)
        # FetcherSession exposes zero crawler retries but libcurl itself
        # replays a dropped keep-alive request once. The request witness
        # must exclude that trial even if the second attempt was successful.
        attempts = 2 if ADAPTER == "scrapling" else 1
        self.assertEqual(Fixture.hits["realistic.localhost/disconnect"], attempts)

    def test_default_client_excludes_transport_replays(self) -> None:
        """A dropped connection can produce extra site visits within one dispatch."""
        hits, transport_retries = {
            "scrapy": (2, None),
            "crawlee-py": (1, None),
            "crawl4ai": (2, 1),
            "scrapling": (2, None),
        }[ADAPTER]
        result = self.results["default"]
        self.assertFalse(result["ok"], result)
        self.assertEqual(result["pages_fetched"], 1)
        self.assertEqual(Fixture.hits["default.localhost/disconnect"], hits)
        client = result["http_client"]
        self.assertEqual(client["page_attempts"], 2)
        settings = client["settings"]
        self.assertEqual(settings["worker_limit"], 1)
        self.assertEqual(settings["request_timeout_ms"], 6250)
        self.assertEqual(settings["retry_limit"], 0)
        self.assertEqual(settings["transport_retry_limit"], transport_retries)

    if ADAPTER == "scrapy":

        def test_default_replays_each_hop_in_one_page_dispatch(self) -> None:
            """Twisted can replay both the redirect and its destination."""
            result = self.results["replay"]
            self.assertTrue(result["ok"], result)
            self.assertEqual(Fixture.hits["replay.localhost/raw"], 1)
            self.assertEqual(Fixture.hits["replay.localhost/moved"], 2)
            self.assertEqual(Fixture.hits["replay.localhost/final"], 2)
            client = result["http_client"]
            self.assertEqual(client["page_attempts"], 2)
            self.assertIsNone(client["settings"]["transport_retry_limit"])

    def test_handler_counts_responses_without_field_records(self) -> None:
        """A missing page still enters the handler, a lost connection does not."""
        for name, calls in (("handled-missing", 1), ("handled-drop", 0)):
            with self.subTest(name=name):
                result = self.results[name]
                self.assertEqual(result.get("handler_calls"), calls, result)
                self.assertEqual(result["http_client"]["page_attempts"], 1)
                self.assertFalse(any("fields" in item for item in result["items"]))

    def test_fields(self) -> None:
        """Check all twenty values, nested text, field delivery and call count."""
        result = self.results["handled"]
        self.assertTrue(result.get("ok"), result)
        self.assertEqual(
            result["items"][0]["fields"],
            {
                "title": "Oak & Co.",
                "name": "Oak",
                "id": "7",
                "home": "/",
                "home_label": "Home",
                "header": "Masthead",
                "nav": "Index",
                "footer": "End",
                "first_child": "/2",
                "first_child_name": "Second",
                "second_child": "/3",
                "second_child_name": "Third",
                **{f"paragraph_{i}": text for i, text in enumerate(PARAGRAPHS, 1)},
            },
        )
        self.assertEqual(result.get("handler_calls"), 1)
        timing = result["delivery_timing"]
        self.assertLessEqual(0, timing["first_result_ms"])
        self.assertEqual(timing["first_result_ms"], timing["last_consumed_ms"])
        self.assertLessEqual(timing["last_consumed_ms"], timing["close_completed_ms"])

    if EXTRACTION:

        def test_clean_text(self) -> None:
            """Check text and title without article headings or advertisements."""
            result = self.results["extraction"]
            self.assertTrue(result.get("ok"), result)
            self.assertEqual(result["http_client"]["page_attempts"], 1)
            item = result["items"][0]
            self.assertEqual(item["format"], "text")
            self.assertEqual(item["title"], "Oak & Co.")
            self.assertEqual(item["main_text"], "\n\n".join(PARAGRAPHS))

    if SESSION_POOL:

        def test_transport_pool(self) -> None:
            """Observe twelve concurrent requests without a timed run."""
            result = self.results["fan"]
            self.assertTrue(result.get("ok"), result)
            self.assertFalse(Fixture.fan.broken)


if ADAPTER == "crawl4ai":
    from aiohttp import ClientTimeout, web
    from aiohttp.test_utils import TestServer
    from crawl4ai import CrawlerRunConfig
    from crawl4ai.async_crawler_strategy import AsyncHTTPCrawlerStrategy
    from http_route import HttpRoute

    build_request_hook = run_path("adapter.py")["build_request_hook"]

    class Crawl4AIRequestChecks(unittest.IsolatedAsyncioTestCase):
        """Check the timeout sent to aiohttp by the pinned HTTP strategy."""

        async def _request_timeout(self, *, matched: bool) -> ClientTimeout:
            async def page(_request: web.Request) -> web.Response:
                return web.Response(text="<p>done</p>", content_type="text/html")

            app = web.Application()
            app.router.add_get("/", page)
            timeouts: list[ClientTimeout] = []
            async with (
                TestServer(app, host=PEER) as server,
                AsyncHTTPCrawlerStrategy() as strategy,
            ):
                endpoint = server.make_url("/")
                configure = build_request_hook(
                    HttpRoute(endpoint.authority), matched=matched, timeout_ms=90750
                )

                def observe(url: str, options: dict[str, Any]) -> None:
                    configure(url, options)
                    timeouts.append(options["timeout"])

                strategy.set_hook("before_request", observe)
                await strategy.crawl(
                    str(endpoint.with_host("timeout.localhost")),
                    config=CrawlerRunConfig(verbose=False, page_timeout=90750),
                )
            (timeout,) = timeouts
            return timeout

        async def test_matched_uses_one_deadline_for_the_entire_request(self) -> None:
            """Neither connection setup nor a read may cut the request short."""
            timeout = await self._request_timeout(matched=True)
            self.assertEqual(timeout.total, 90.75)
            self.assertIsNone(timeout.connect)
            self.assertIsNone(timeout.sock_connect)
            self.assertIsNone(timeout.sock_read)
            self.assertGreater(timeout.ceil_threshold, 90.75)

        async def test_default_preserves_native_timeouts(self) -> None:
            """Crawl4AI's own connect and read limits apply on Default."""
            timeout = await self._request_timeout(matched=False)
            self.assertEqual(
                timeout, ClientTimeout(total=90.75, connect=10, sock_read=30)
            )


if __name__ == "__main__":
    unittest.main()

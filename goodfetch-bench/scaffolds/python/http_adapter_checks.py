"""Loopback HTTP conformance for each Python crawler's actual warm CLI.

From competitors/{scrapy,crawlee-py,crawl4ai,scrapling}, run
`uv run --no-sync python ../../scaffolds/python/http_adapter_checks.py`.
"""

from __future__ import annotations

import json
import subprocess
import sys
import threading
import unittest
from collections import Counter
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any, ClassVar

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
            previous = getattr(self, "origin", host)
            if previous != host:
                self.violations.append(f"socket shared by {previous} and {host}")
            self.origin = host
            cookie = self.headers.get("Cookie", "")
            if "owner=" in cookie and f"owner={host}" not in cookie:
                self.violations.append(f"{host} received {cookie}")
        if self.path == "/robots.txt":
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
        elif self.path == "/moved":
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
                    "concurrency": 12 if name == "fan" else 4,
                    "respect_robots": scenario == "polite",
                    "guarantee_axis": "matched",
                    "extract_main_content": scenario == "extraction",
                    "timeout_ms": 10000,
                },
            }
        )

    for mode in ("raw", "realistic"):
        add(mode, mode, "/raw", 2)
    for index in range(2):
        add(f"polite-{index}", "polite", "/sites/3/1", 3, "polite-1.localhost")
    for origin in ("busy", "down", "absent"):
        add(origin, "polite", "/page", host=f"{origin}.localhost")
    for status in ("404", "429", "503"):
        add(status, "raw", f"/status/{status}")
    add("dropped", "raw", "/drop")
    add("keep", "raw", "/keep", 2)
    add("handled", "handled", "/article")
    add("handled-missing", "handled", "/status/404", host="article.localhost")
    add("handled-drop", "handled", "/drop", host="article.localhost")
    if EXTRACTION:
        add("extraction", "extraction", "/article")
    if SESSION_POOL:
        add("fan", "raw", "/fan", 13)
    return messages


class HttpAdapterChecks(unittest.TestCase):
    """Verify observable requests and materialized output across real jobs."""

    results: ClassVar[dict[str, dict[str, Any]]]

    @classmethod
    def setUpClass(cls) -> None:
        """Run this adapter's own process and preserve warm-job boundaries."""
        with ThreadingHTTPServer((PEER, 0), Fixture) as server:
            thread = threading.Thread(target=server.serve_forever)
            thread.start()
            try:
                commands = [*trials(server.server_port), {"type": "quit"}]
                result = subprocess.run(
                    [sys.executable, "adapter.py", "--warm"],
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

    def test_redirects(self) -> None:
        """Count each page and redirect hop once per HTTP trial."""
        for path in ("/raw", "/moved", "/final"):
            self.assertEqual(Fixture.hits["realistic.localhost" + path], 2, path)
        for mode in ("raw", "realistic"):
            result = self.results[mode]
            self.assertTrue(result.get("ok"), result)
            for item in result["items"]:
                self.assertTrue(item["url"].startswith("http://realistic.localhost:"))
            self.assertEqual(
                [item["url"].split("/")[-1] for item in result["items"]],
                ["raw", "final"],
            )

    def test_rules(self) -> None:
        """Check each discovered origin exactly once per warm trial."""
        for index in range(2):
            result = self.results[f"polite-{index}"]
            self.assertTrue(result.get("ok"), result)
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

    def test_handler_counts_responses_without_field_records(self) -> None:
        """A missing page still enters the handler, a lost connection does not."""
        for name, calls in (("handled-missing", 1), ("handled-drop", 0)):
            with self.subTest(name=name):
                result = self.results[name]
                self.assertEqual(result.get("handler_calls"), calls, result)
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


if __name__ == "__main__":
    unittest.main()

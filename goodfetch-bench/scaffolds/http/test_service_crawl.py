"""Functional tests for the serial HTTP service clients."""

from __future__ import annotations

import json
import sys
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parent))
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "python"))

import service_crawl as crawl


def test_link_discovery_skips_article_extraction() -> None:
    """Raw, polite and original link markup do not deliver article text."""
    doc = crawl.parse_html('<article><p>Body <a href="/leaf">next</a>.</p></article>')
    assert doc.links == ["/leaf"]
    assert doc.paragraphs == []


def test_extract_delivers_title_and_only_article_paragraphs() -> None:
    """The ad, title heading, sidebar, menu and Markdown syntax are not body text."""
    doc = crawl.parse_html(
        """<title>  Café &amp;  Co.</title>
        <nav><a href="/more">More</a></nav>
        <main><article><h1>Heading</h1>
        <p>One <em>word</em> &amp; nested <a href="/inline">links</a>.</p>
        <div class="paid ad-slot"><p>Sponsored <img src="/ad.png">text</p></div>
        <p>Two&nbsp;words.</p></article></main>
        <aside><p>More ads.</p></aside>""",
        extract_main_content=True,
    )
    assert doc.title == "Café & Co."
    assert doc.paragraphs == ["One word & nested links.", "Two words."]
    assert doc.links == ["/more", "/inline"]


def test_rendered_marker_must_have_been_created_in_the_dom() -> None:
    """Script source alone must not qualify as execution proof."""
    script = """<script>ul.setAttribute('data-rendered-marker', 'fake');</script>"""
    assert crawl.parse_html(script).marker is None
    assert crawl.parse_html(script).public_context_marker is None
    html = (
        '<ul class="pages" data-rendered-marker="observed" '
        'data-rendered-context="isolated" '
        'data-rendered-viewport="1280x720"></ul>'
    )
    doc = crawl.parse_html(html + script)
    assert doc.marker == "observed"
    assert doc.public_context_marker == "isolated"
    assert doc.viewport == {"width": 1280, "height": 720}
    assert crawl.parse_html(script).viewport is None


@pytest.mark.parametrize("status", [0, 301, 429, 500, 503])
def test_polite_crawl_rejects_unknown_or_unavailable_rules(status: int) -> None:
    """Only absence confirmed by ordinary 4xx responses permits a fallback."""
    with pytest.raises(RuntimeError, match="robots"):
        crawl.robots_rules(status, "", "firecrawl")


def test_polite_crawl_uses_the_matching_origin_rules() -> None:
    """Ordinary 404 and 403 are distinct from transport errors and 429."""
    assert crawl.robots_rules(404, "", "webclaw") == []
    assert crawl.robots_rules(403, "", "webclaw") == []
    assert crawl.robots_rules(200, "User-agent: *\nDisallow: /x", "webclaw") == ["/x"]


def test_firecrawl_uses_one_representation_and_consults_each_origin_once() -> None:
    """Exercise HTTP and rules on a real local socket with cross-origin links."""
    scraped: list[str] = []
    requests: list[dict[str, Any]] = []
    consulted: list[str] = []

    class Handler(BaseHTTPRequestHandler):
        def do_GET(self) -> None:
            host = self.headers["Host"]
            consulted.append(host)
            origin = host.split(".", 1)[0]
            body = f"User-agent: *\nDisallow: /sites/*/restricted-{origin}-only\n"
            self.send_response(200 if self.path == "/robots.txt" else 404)
            self.end_headers()
            self.wfile.write(body.encode())

        def do_POST(self) -> None:
            req = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            requests.append(req)
            url = req["url"]
            scraped.append(url)
            links = f"""
                <a href="{first}/sites/3/restricted-a-only">Blocked</a>
                <a href="{second}/sites/3/restricted-b-only">Blocked</a>
                <a href="{second}/sites/3/2">Visit</a>
                <a href="{first}/sites/3/moved/3">Visit</a>"""
            final_url = url.replace("/moved/", "/")
            result = {
                "success": True,
                "data": {
                    "rawHtml": links,
                    "metadata": {"statusCode": 200, "url": final_url},
                },
            }
            self.send_response(200 if self.path == "/v2/scrape" else 404)
            self.end_headers()
            self.wfile.write(json.dumps(result).encode())

    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        port = server.server_port
        first = f"http://a.localhost:{port}"
        second = f"http://b.localhost:{port}"
        spec = {
            "scenario": "polite",
            "proving_ground_addr": f"127.0.0.1:{port}",
            "seed_url": f"{first}/sites/3/1",
            "respect_robots": True,
            "expected_pages": 3,
            "concurrency": 1,
            "timeout_ms": 5_000,
        }
        thread = threading.Thread(target=server.serve_forever, args=(0.01,))
        thread.start()
        try:
            result = crawl.crawl_service(spec, port, "firecrawl-local")
        finally:
            server.shutdown()
            thread.join()
    assert result.ok, result.error
    assert scraped == [
        f"{first}/sites/3/1",
        f"{second}/sites/3/2",
        f"{first}/sites/3/moved/3",
    ]
    assert result.items[-1]["url"] == f"{first}/sites/3/3"
    assert consulted == [f"a.localhost:{port}", f"b.localhost:{port}"]
    assert all(r["formats"] == ["rawHtml"] and "waitFor" not in r for r in requests)
    assert all(0 < r["timeout"] <= 5_000 for r in requests)

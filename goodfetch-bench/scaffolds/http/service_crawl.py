"""Single-worker HTTP driver for the three container service APIs."""

from __future__ import annotations

import http.client
import json
import time
from collections import deque
from dataclasses import dataclass, field
from html.parser import HTMLParser
from typing import TYPE_CHECKING, Any, Protocol
from urllib.parse import urlsplit

import runtime as rt

if TYPE_CHECKING:
    from container_pod import LocalForwardProxy, LocalReverseProxy, PodTelemetryTracker
    from service_browser import ServiceBrowser


class _ReverseProxy(Protocol):
    """Translate a local service URL and observe its actual upstream status."""

    def wrap_url(self, target_url: str) -> str: ...

    def unwrap_url(
        self, proxied_url: str, *, fallback_scheme: str, fallback_netloc: str
    ) -> str: ...

    def take_response(self, url: str) -> tuple[int, bytes]: ...


class _Page(HTMLParser):
    """Read the actual title, links, article paragraphs and DOM proof in one pass."""

    def __init__(self, *, extract_main_content: bool) -> None:
        super().__init__()
        self._extract_main_content = extract_main_content
        self.links: list[str] = []
        self.paragraphs: list[str] = []
        self.marker: str | None = None
        self.public_context_marker: str | None = None
        self.viewport: dict[str, int] | None = None
        self._title: list[str] = []
        self._paragraph: list[str] | None = None
        self._in_title = False
        self._in_article = False
        self._ad_depth = 0

    @property
    def title(self) -> str:
        return " ".join("".join(self._title).split())

    def handle_starttag(self, tag: str, attrs: list[tuple[str, str | None]]) -> None:
        attributes = dict(attrs)
        classes = (attributes.get("class") or "").split()
        if tag == "a" and (link := attributes.get("href")):
            self.links.append(link)
        elif tag == "title":
            self._in_title = True
        elif tag == "article":
            self._in_article = self._extract_main_content
        elif (
            tag == "div"
            and self._in_article
            and (self._ad_depth or "ad-slot" in classes)
        ):
            self._ad_depth += 1
        elif tag == "p" and self._in_article and not self._ad_depth:
            self._paragraph = []
        elif tag == "ul" and "pages" in classes:
            self.marker = attributes.get("data-rendered-marker")
            self.public_context_marker = attributes.get("data-rendered-context")
            size = attributes.get("data-rendered-viewport") or ""
            width, _, height = size.partition("x")
            if width.isdecimal() and height.isdecimal():
                self.viewport = {"width": int(width), "height": int(height)}

    def handle_data(self, data: str) -> None:
        if self._in_title:
            self._title.append(data)
        if self._paragraph is not None and not self._ad_depth:
            self._paragraph.append(data)

    def handle_endtag(self, tag: str) -> None:
        if tag == "title":
            self._in_title = False
        elif tag == "article":
            self._in_article = False
        elif tag == "div" and self._ad_depth:
            self._ad_depth -= 1
        elif tag == "p" and self._paragraph is not None:
            paragraph = " ".join("".join(self._paragraph).split())
            if paragraph:
                self.paragraphs.append(paragraph)
            self._paragraph = None


def parse_html(html: str, *, extract_main_content: bool = False) -> _Page:
    """Parse only the HTML representation returned by the service."""
    doc = _Page(extract_main_content=extract_main_content)
    doc.feed(html)
    doc.close()
    return doc


def robots_rules(status: int, body: str, agent: str) -> list[str]:
    """Parse available rules and reject unavailable or ambiguous decisions."""
    if 400 <= status < 500 and status != 429:
        return []
    if not 200 <= status < 300:
        raise RuntimeError(f"robots.txt HTTP {status}")
    return rt.parse_disallow_rules(body, user_agents=("*", agent))


def _read_robots(
    addr: tuple[str, int], host: str, agent: str, timeout_ms: int
) -> list[str]:
    # Fetch policy as raw text. Scraping APIs can normalize newlines or
    # suppress upstream errors, making the rules ambiguous.
    conn = http.client.HTTPConnection(*addr, timeout=timeout_ms / 1000)
    try:
        conn.request("GET", "/robots.txt", headers={"Host": host, "User-Agent": agent})
        response = conn.getresponse()
        body = response.read().decode("utf-8-sig")
        return robots_rules(response.status, body, agent)
    finally:
        conn.close()


def _remaining_ms(deadline: float) -> int:
    remaining = int((deadline - time.perf_counter()) * 1000)
    if remaining <= 0:
        raise TimeoutError("service trial deadline exceeded")
    return remaining


@dataclass(frozen=True)
class _Scrape:
    url: str
    status: int
    html: str
    title: str
    original: bytes


def _scrape(
    conn: http.client.HTTPConnection,
    service: str,
    proxy: _ReverseProxy | None,
    url: str,
    deadline: float,
) -> _Scrape:
    timeout_ms = _remaining_ms(deadline)
    conn.timeout = timeout_ms / 1000
    if conn.sock is not None:
        conn.sock.settimeout(conn.timeout)
    target_url = proxy.wrap_url(url) if proxy is not None else url
    if service == "webclaw":
        path = "/v1/scrape"
        request: dict[str, Any] = {"url": target_url, "format": "html"}
    else:
        path = "/v2/scrape"
        request = {
            "url": target_url,
            "formats": ["rawHtml"],
            "onlyMainContent": False,
            "timeout": timeout_ms,
        }
    conn.request(
        "POST", path, json.dumps(request).encode(), {"Content-Type": "application/json"}
    )
    response = conn.getresponse()
    body = response.read()
    if response.status != 200:
        raise RuntimeError(f"{service} {path} HTTP {response.status}")
    result = json.loads(body)
    if service == "webclaw":
        if proxy is None:
            raise RuntimeError("Webclaw needs upstream HTTP status evidence")
        meta = result.get("metadata") or {}
        html = str(result.get("html") or "")
    else:
        if result.get("success") is not True:
            raise RuntimeError(f"{service} rejected scrape")
        data = result.get("data") or {}
        meta = data.get("metadata") or {}
        html = str(data.get("rawHtml") or "")
    final_url = str(meta.get("url") or "")
    requested = urlsplit(url)
    if proxy is not None:
        final_url = proxy.unwrap_url(
            final_url,
            fallback_scheme=requested.scheme,
            fallback_netloc=requested.netloc,
        )
    final = urlsplit(final_url)
    if (final.scheme, final.netloc) != (requested.scheme, requested.netloc):
        raise RuntimeError(f"{service} returned an unknown or out-of-scope URL")
    status = int(meta.get("statusCode") or 0)
    original = b""
    if proxy is not None:
        if final_url != url and not 300 <= proxy.take_response(url)[0] < 400:
            raise RuntimeError(f"{service} changed URL without an observed redirect")
        observed, original = proxy.take_response(final_url)
        if service == "firecrawl" and observed != status:
            raise RuntimeError("Firecrawl upstream and API status disagree")
        status = observed
    title = " ".join(str(meta.get("title") or "").split())
    return _Scrape(final_url, status, html, title, original)


@dataclass
class ServiceResult:
    """Preserve partial work and delivery times when the service fails."""

    items: list[dict[str, Any]] = field(default_factory=list)
    error: str | None = None
    first_ms: float | None = None
    last_ms: float | None = None

    @property
    def ok(self) -> bool:
        """Return whether the full crawl passed its output checks."""
        return self.error is None


def crawl_service(
    spec: dict[str, Any],
    api_port: int,
    service: str,
    *,
    proxy: _ReverseProxy | None = None,
    started: float | None = None,
) -> ServiceResult:
    """Visit each in-scope URL once and charge API calls to one trial deadline."""
    if int(spec.get("concurrency", 1)) != 1:
        raise ValueError(f"{service} requires concurrency=1")
    started = time.perf_counter() if started is None else started
    deadline = started + int(spec.get("timeout_ms", 30_000)) / 1000
    addr = rt.parse_host_port(str(spec["proving_ground_addr"]))
    pages = int(spec["expected_pages"])
    seed = str(spec["seed_url"])
    origin = urlsplit(seed)
    queue = deque([seed])
    scheduled = {seed}
    delivered: set[str] = set()
    rules: dict[str, list[str]] = {}
    polite = bool(spec.get("respect_robots"))
    extract = bool(spec.get("extract_main_content"))
    result = ServiceResult()
    conn = http.client.HTTPConnection("127.0.0.1", api_port)
    try:
        while queue and len(result.items) < pages:
            url = queue.popleft()
            parsed = urlsplit(url)
            key = f"{parsed.scheme}://{parsed.netloc}"
            if polite:
                if key not in rules:
                    rules[key] = _read_robots(
                        addr, parsed.netloc, service, _remaining_ms(deadline)
                    )
                if rt.is_disallowed(parsed.path or "/", rules[key]):
                    continue
            page = _scrape(conn, service, proxy, url, deadline)
            if page.status != 200 or not page.html:
                raise RuntimeError(
                    f"{service} upstream HTTP {page.status} or empty HTML"
                )
            if page.url in delivered:
                raise RuntimeError(f"{service} delivered duplicate URL {page.url}")
            delivered.add(page.url)
            scheduled.add(page.url)
            doc = parse_html(page.html, extract_main_content=extract)
            item: dict[str, Any] = {
                "url": page.url,
                "status": page.status,
                "bytes": len(page.html.encode("utf-8")),
                "title": doc.title or page.title,
            }
            if extract:
                if not item["title"] or not doc.paragraphs:
                    raise RuntimeError(f"{service} missing article text or title")
                item.update(main_text="\n\n".join(doc.paragraphs), format="text")
            if spec.get("scenario") == "rendered":
                if not doc.marker or not doc.viewport:
                    raise RuntimeError(f"{service} missing DOM marker or viewport")
                item["script_marker"] = doc.marker
                item["rendered_page"] = {
                    "account": "public",
                    "viewport": doc.viewport,
                    "public_context_marker": doc.public_context_marker,
                }
            result.items.append(item)
            result.last_ms = (time.perf_counter() - started) * 1000
            if result.first_ms is None:
                result.first_ms = result.last_ms
            # Webclaw removes <nav> while extracting an article. Discover
            # links from the same upstream response, never a second scrape.
            # Title and article text above still come from Webclaw's result.
            links = doc.links
            if service == "webclaw" and extract:
                links = parse_html(page.original.decode("utf-8")).links
            for href in links:
                if proxy is not None:
                    href = proxy.unwrap_url(
                        href,
                        fallback_scheme=parsed.scheme,
                        fallback_netloc=parsed.netloc,
                    )
                clean = rt.normalize_in_scope_url(
                    page.url,
                    href,
                    seed_origin=f"{origin.scheme}://{origin.netloc}",
                    seed_port=origin.port,
                    allow_localhost_subdomains=polite,
                )
                if clean and clean not in scheduled:
                    scheduled.add(clean)
                    queue.append(clean)
        if len(result.items) != pages:
            result.error = f"{service} fetched {len(result.items)}/{pages} pages"
    except (OSError, RuntimeError, ValueError, http.client.HTTPException) as exc:
        result.error = str(exc)
    finally:
        conn.close()
    return result


class _ServicePod(Protocol):
    api_port: int

    @property
    def proxy(self) -> LocalForwardProxy | LocalReverseProxy: ...

    @property
    def tracker(self) -> PodTelemetryTracker: ...

    def close(self) -> int: ...


def execute_trial(
    pod: _ServicePod,
    spec: dict[str, Any],
    teardown: bool,
    *,
    service: str,
    reverse: _ReverseProxy | None = None,
    browser: ServiceBrowser | None = None,
) -> dict[str, Any]:
    """Deliver work, coverage and browser evidence on both success and failure."""
    started = time.perf_counter()
    if (browser is not None) != (spec.get("scenario") == "rendered"):
        raise ValueError(f"{service} deployment does not match requested rendering")
    pod.proxy.set_target(*rt.parse_host_port(str(spec["proving_ground_addr"])))
    pod.tracker.start_sampling(warm=not teardown)
    try:
        result = crawl_service(
            spec, pod.api_port, service, proxy=reverse, started=started
        )
        lifetime = browser.lifetime(pod.tracker, spec) if browser else None
        evidence = pod.tracker.snapshot_evidence()
    finally:
        pod.tracker.stop_sampling()
    if teardown:
        evidence["surviving_containers"] = pod.close()
    elapsed_ms = (time.perf_counter() - started) * 1000
    evidence["effective_options"].update(
        {
            "response_bytes": "delivered-html-utf8",
            "concurrency": "1",
            "link_source": (
                "proxy-upstream-html"
                if service == "webclaw" and spec.get("extract_main_content")
                else "service-html"
            ),
            "robots": "client-per-origin" if spec.get("respect_robots") else "off",
            "extraction": (
                "client-article-paragraphs"
                if spec.get("extract_main_content")
                else "off"
            ),
        }
    )
    output: dict[str, Any] = {
        "ok": result.ok,
        "error": result.error,
        "pages_fetched": len(result.items),
        "items": result.items,
        "browser_launched": browser is not None,
        "elapsed_ms": elapsed_ms,
        "container_pod": evidence,
    }
    if lifetime is not None:
        for item in result.items:
            item["rendered_page"].update(
                sandbox=lifetime["sandbox"],
                browser_pid=lifetime["browser_processes"][0]["pid"],
            )
        output["rendered_lifetime"] = lifetime
        output["delivery_timing"] = rt.build_delivery_timing(
            len(result.items), result.first_ms, result.last_ms, elapsed_ms
        )
    return output

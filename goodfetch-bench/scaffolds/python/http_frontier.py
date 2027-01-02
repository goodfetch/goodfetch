"""Report HTTP dispatches for Python crawlers and share bounded link discovery."""

from __future__ import annotations

import asyncio
import time
from collections import deque
from dataclasses import dataclass, field
from typing import TYPE_CHECKING, Any
from urllib.parse import urlparse

import runtime as rt
from robots import OriginRobots

if TYPE_CHECKING:
    from collections.abc import Awaitable, Callable, Mapping


def http_client_evidence(
    *,
    page_attempts: int,
    worker_limit: int,
    request_timeout_ms: int,
    retry_limit: int,
    transport_retry_limit: int | None,
    respect_robots: bool,
    cache_enabled: bool,
    page_budget: int | None = None,
    budget_rejections: int | None = None,
) -> dict[str, Any]:
    """Describe job-local clients independently of site traffic and delivery."""
    return {
        "page_attempts": page_attempts,
        "budget_rejections": budget_rejections,
        "settings": {
            "worker_limit": worker_limit,
            "page_budget": page_budget,
            "request_timeout_ms": request_timeout_ms,
            "retry_limit": retry_limit,
            "transport_retry_limit": transport_retry_limit,
            "client_scope": "job",
            "policy_scope": "job" if respect_robots else "disabled",
            "document_cache": None if cache_enabled else "bypassed",
        },
    }


@dataclass(slots=True)
class HttpPage:
    """One response consumed by the competitor's own transport and parser."""

    url: str
    status: int
    size: int
    links: list[str] = field(default_factory=list)
    fields: dict[str, str | None] | None = None
    article: tuple[str, str] | None = None


class HttpTrial:
    """Give each worker one shared slot for checking rules and fetching a page."""

    def __init__(self, spec: Mapping[str, Any]) -> None:
        """Allocate fresh state even when the adapter process stays warm."""
        self.started = time.perf_counter()
        self.seed = str(spec["seed_url"])
        self.target = max(1, int(spec.get("expected_pages", 1)))
        self.concurrency = max(1, int(spec.get("concurrency", 4)))
        self.timeout_ms = max(1, int(spec.get("timeout_ms", 30000)))
        self.respect_robots = bool(spec.get("respect_robots"))
        self.scenario = str(spec.get("scenario", "raw"))
        self.extract = self.scenario == "extraction" or bool(
            spec.get("extract_main_content")
        )
        extra = spec.get("extra")
        requested = extra.get("format") if isinstance(extra, dict) else None
        self.format = "markdown" if requested == "markdown" else "text"
        self.items: list[dict[str, Any]] = []
        self.failure: str | None = None
        self.first_ms: float | None = None
        self.last_ms: float | None = None
        self.handler_calls = 0
        self.page_attempts = 0

    def received(self, url: str, status: int, size: int) -> HttpPage:
        """Enter the page handler before parsing, filtering or deduplication."""
        if self.scenario == "handled":
            self.handler_calls += 1
        return HttpPage(url, status, size)

    def _deliver(self, page: HttpPage) -> None:
        item: dict[str, Any] = {
            "url": page.url,
            "status": page.status,
            "bytes": page.size,
        }
        if page.fields is not None:
            item.update(title=page.fields["title"], format="fields", fields=page.fields)
        elif page.article is not None:
            title, text = page.article
            item.update(title=title, main_text=text, format=self.format)
        self.items.append(item)
        self.last_ms = (time.perf_counter() - self.started) * 1000
        if self.first_ms is None:
            self.first_ms = self.last_ms

    async def crawl(
        self,
        fetch: Callable[[str], Awaitable[HttpPage]],
        fetch_rules: Callable[[str], Awaitable[tuple[int, str]]],
    ) -> None:
        """Visit each allowed URL once and cancel remaining work on failure."""
        parsed = urlparse(self.seed)
        origin = f"{parsed.scheme}://{parsed.netloc}"
        robots = OriginRobots(fetch_rules) if self.respect_robots else None
        pending = deque([self.seed])
        queued = {self.seed}
        delivered: set[str] = set()

        async def visit(url: str) -> None:
            if robots is not None and not await robots.allows(url):
                return
            self.page_attempts += 1
            page = await fetch(url)
            if page.status != 200 and not (
                400 <= page.status < 500 and page.status != 429
            ):
                msg = f"{url} returned HTTP {page.status}"
                raise RuntimeError(msg)
            if page.url in delivered:
                return
            queued.add(page.url)
            delivered.add(page.url)
            self._deliver(page)
            for href in page.links:
                link = rt.normalize_in_scope_url(
                    page.url,
                    href,
                    seed_origin=origin,
                    seed_port=parsed.port,
                    allow_localhost_subdomains=self.scenario == "polite",
                )
                if link is not None and link not in queued:
                    queued.add(link)
                    pending.append(link)

        active: set[asyncio.Task[None]] = set()
        try:
            async with asyncio.TaskGroup() as group:
                while pending or active:
                    limit = min(self.concurrency, self.target - len(self.items))
                    while pending and len(active) < limit:
                        url = pending.popleft()
                        if url not in delivered:
                            active.add(group.create_task(visit(url)))
                    if not active:
                        break
                    _, active = await asyncio.wait(
                        active, return_when=asyncio.FIRST_COMPLETED
                    )
        except* Exception as errors:
            self.failure = str(errors.exceptions[0])

    def result(self, *, transport_retry_limit: int | None) -> dict[str, Any]:
        """Include transport shutdown in the completed trial."""
        elapsed = (time.perf_counter() - self.started) * 1000
        count = len(self.items)
        ok = count == self.target and self.failure is None
        return {
            "ok": ok,
            "error": None
            if ok
            else self.failure or f"Fetched {count}/{self.target} pages",
            "pages_fetched": count,
            "items": self.items,
            "browser_launched": False,
            # The frontier limits deliveries, not dispatches. Distinct URLs
            # can redirect to one delivered page and leave room for more.
            "http_client": http_client_evidence(
                page_attempts=self.page_attempts,
                worker_limit=self.concurrency,
                request_timeout_ms=self.timeout_ms,
                retry_limit=0,
                transport_retry_limit=transport_retry_limit,
                respect_robots=self.respect_robots,
                # Both adapters dispatch directly to their HTTP clients.
                cache_enabled=False,
            ),
            "elapsed_ms": elapsed,
            "delivery_timing": rt.build_delivery_timing(
                count, self.first_ms, self.last_ms, elapsed
            ),
            **(
                {"handler_calls": self.handler_calls}
                if self.scenario == "handled"
                else {}
            ),
        }

"""Layer 3 Crawl4AI (`crawl4ai==0.9.6`) competitor adapter (spec #4667, ticket #4670).

Speaks symmetric `cold` (`--spec <in> --out <out>`) and `warm` (`--warm` NDJSON
`ready` -> `run` -> `done` -> `quit`) protocols using Crawl4AI's
`AsyncHTTPCrawlerStrategy` and `DefaultMarkdownGenerator` across `raw`,
`polite`, `realistic`, `handled`, and `extraction` workloads on both `Default`
and `Matched` axes without launching a browser.
"""

from __future__ import annotations

import asyncio
import os
import sys
import time
from collections import deque
from pathlib import Path
from typing import Any
from urllib.parse import urlparse

from crawl4ai import (
    AsyncWebCrawler,
    CacheMode,
    CrawlerRunConfig,
    DefaultMarkdownGenerator,
    HTTPCrawlerConfig,
)
from crawl4ai.async_crawler_strategy import AsyncHTTPCrawlerStrategy
from crawl4ai.async_logger import AsyncLogger
from lxml import etree
from lxml import html as lxml_html

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "scaffolds" / "python"))

import runtime as rt


def _extract_handled_fields(html_text: str) -> dict[str, str | None]:
    if not html_text or not html_text.strip():
        return rt.empty_handled_fields()
    try:
        doc = lxml_html.fromstring(html_text)
    except (etree.ParserError, etree.XMLSyntaxError, ValueError):
        return rt.empty_handled_fields()
    return rt.extract_handled_fields_from_lxml(doc)


def _extract_links(html_text: str) -> list[str]:
    if not html_text or not html_text.strip():
        return []
    try:
        doc = lxml_html.fromstring(html_text)
    except (etree.ParserError, etree.XMLSyntaxError, ValueError):
        return []
    return [str(href) for href in doc.xpath("//a[@href]/@href")]


def _extract_title(html_text: str) -> str:
    if not html_text or not html_text.strip():
        return ""
    try:
        doc = lxml_html.fromstring(html_text)
    except (etree.ParserError, etree.XMLSyntaxError, ValueError):
        return ""
    matches = doc.xpath("//title")
    return rt.collapse_ws(matches[0].text_content()) if matches else ""


async def run_trial(spec: dict[str, Any]) -> dict[str, Any]:
    """Run one Crawl4AI HTTP crawl or extraction trial against the Proving ground."""
    started = time.perf_counter()
    seed_url = str(spec["seed_url"])
    scenario = str(spec.get("scenario", "raw"))
    target = max(1, int(spec.get("expected_pages", 1)))
    concurrency = max(1, int(spec.get("concurrency", 4)))
    respect_robots = bool(spec.get("respect_robots", False))
    extract_main = (
        bool(spec.get("extract_main_content", False)) or scenario == "extraction"
    )
    extra = spec.get("extra") if isinstance(spec.get("extra"), dict) else {}
    raw_format = str(extra.get("format", "text")).strip()
    req_format = "markdown" if raw_format == "markdown" else "text"

    parsed_seed = urlparse(seed_url)
    seed_origin = f"{parsed_seed.scheme}://{parsed_seed.netloc}"
    seed_port = parsed_seed.port

    logger = AsyncLogger(verbose=False)
    strategy = AsyncHTTPCrawlerStrategy(
        browser_config=HTTPCrawlerConfig(follow_redirects=True),
        logger=logger,
        max_connections=max(concurrency, 8),
    )

    items: list[dict[str, Any]] = []
    seen_urls: set[str] = set()
    queued: set[str] = {seed_url}
    queue: deque[str] = deque([seed_url])
    robots_cache: dict[str, list[str]] = {}
    robots_locks: dict[str, asyncio.Lock] = {}
    first_result_ms: float | None = None
    last_consumed_ms: float | None = None
    handler_calls = 0

    run_config = CrawlerRunConfig(
        verbose=False,
        cache_mode=CacheMode.BYPASS,
        check_robots_txt=False,
        css_selector="article.item" if extract_main else None,
        excluded_tags=["header", "nav", "aside", "footer"] if extract_main else None,
        excluded_selector=".ad-slot" if extract_main else None,
        markdown_generator=DefaultMarkdownGenerator(),
    )

    async with AsyncWebCrawler(crawler_strategy=strategy, logger=logger) as crawler:

        async def _robots_for(url: str) -> list[str]:
            if not respect_robots:
                return []
            parsed = urlparse(url)
            origin = parsed.netloc
            if origin not in robots_cache:
                lock = robots_locks.setdefault(origin, asyncio.Lock())
                async with lock:
                    if origin not in robots_cache:
                        robots_url = f"{parsed.scheme}://{origin}/robots.txt"
                        try:
                            res = await crawler.arun(
                                robots_url,
                                config=CrawlerRunConfig(
                                    verbose=False,
                                    cache_mode=CacheMode.BYPASS,
                                ),
                            )
                            if res.status_code == 200 and res.html:
                                robots_cache[origin] = rt.parse_disallow_rules(res.html)
                            else:
                                robots_cache[origin] = []
                        except Exception:
                            robots_cache[origin] = []
            return robots_cache.get(origin, [])

        if respect_robots:
            await _robots_for(seed_url)

        sem = asyncio.Semaphore(concurrency)
        in_flight: set[asyncio.Task[None]] = set()

        async def _fetch_one(url: str) -> None:
            nonlocal first_result_ms, last_consumed_ms, handler_calls
            async with sem:
                if len(items) >= target:
                    return
                parsed_url = urlparse(url)
                rules = await _robots_for(url)
                if rules and rt.is_disallowed(parsed_url.path or "/", rules):
                    return
                try:
                    res = await crawler.arun(url, config=run_config)
                except Exception:
                    return
                status = int(res.status_code or 0)
                final_url = str(res.redirected_url or res.url or url)
                raw_html = res.html or ""
                body_len = len(raw_html.encode("utf-8"))

                if len(items) < target and (status == 200 or status >= 400):
                    if final_url not in seen_urls:
                        seen_urls.add(final_url)
                        seen_urls.add(url)
                        now_ms = (time.perf_counter() - started) * 1000.0
                        if first_result_ms is None:
                            first_result_ms = now_ms
                        last_consumed_ms = now_ms

                        item: dict[str, Any] = {
                            "url": final_url,
                            "status": status,
                            "bytes": body_len,
                        }
                        if scenario == "handled" and status == 200:
                            fields = _extract_handled_fields(raw_html)
                            item["title"] = fields.get("title")
                            item["format"] = "fields"
                            item["fields"] = fields
                            handler_calls += 1
                        elif extract_main and status == 200:
                            title = _extract_title(raw_html)
                            md_text = str(res.markdown or "").strip()
                            if req_format == "text":
                                # Strip Markdown headings for plain-text output.
                                plain_lines = [
                                    line.lstrip("#").strip()
                                    for line in md_text.splitlines()
                                    if line.strip()
                                ]
                                main_text = "\n\n".join(plain_lines)
                            else:
                                main_text = md_text
                            item["title"] = title
                            item["main_text"] = main_text
                            item["format"] = req_format
                        items.append(item)

                if len(items) >= target or status != 200:
                    return

                for href in _extract_links(raw_html):
                    resolved = rt.normalize_in_scope_url(
                        final_url,
                        href,
                        seed_origin=seed_origin,
                        seed_port=seed_port,
                        allow_localhost_subdomains=(scenario == "polite"),
                    )
                    if resolved is not None and resolved not in queued:
                        queued.add(resolved)
                        queue.append(resolved)

        while (queue or in_flight) and len(items) < target:
            while queue and len(in_flight) < concurrency and len(items) < target:
                nxt = queue.popleft()
                task = asyncio.create_task(_fetch_one(nxt))
                in_flight.add(task)
                task.add_done_callback(in_flight.discard)
            if in_flight:
                await asyncio.wait(in_flight, return_when=asyncio.FIRST_COMPLETED)

        if in_flight:
            await asyncio.gather(*in_flight, return_exceptions=True)

    close_completed_ms = (time.perf_counter() - started) * 1000.0
    fetched = len(items)
    ok = fetched >= target
    result: dict[str, Any] = {
        "ok": ok,
        "error": None if ok else f"Crawl4AI fetched {fetched}/{target} pages",
        "pages_fetched": fetched,
        "items": items,
        "browser_launched": False,
        "elapsed_ms": close_completed_ms,
        "delivery_timing": rt.build_delivery_timing(
            fetched,
            first_result_ms,
            last_consumed_ms,
            close_completed_ms,
        ),
    }
    if scenario == "handled":
        result["handler_calls"] = handler_calls
    return result


async def _run_trial_entry(
    spec: dict[str, Any],
    _warm_engine_instance_id: str | None,
) -> dict[str, Any]:
    return await run_trial(spec)


def main() -> int:
    """CLI entry point for the Crawl4AI Layer 3 adapter."""
    os.environ.setdefault("CRAWL4AI_NO_CLOUD_NOTICE", "1")
    return rt.run_async_adapter_cli(
        _run_trial_entry,
        redirect_stdout_to_stderr=True,
        ignore_invalid_json=True,
    )


if __name__ == "__main__":
    raise SystemExit(main())

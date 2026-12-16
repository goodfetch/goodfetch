"""Layer 3 Crawlee Python (`crawlee==1.11.4`) competitor adapter.

Speaks symmetric `cold` (`--spec <in> --out <out>`) and `warm` (`--warm` NDJSON
`ready` -> `run` -> `done` -> `quit`) protocols (spec #4144, ticket #4175;
fairness fixes in #4730: `MemoryStorageClient`, `HttpCrawler` + `lxml.html`,
and canonical `CHROME_BIN` version parity for browser-backed mode).
"""

from __future__ import annotations

import asyncio
import sys
import time
from collections.abc import Mapping
from datetime import timedelta
from pathlib import Path
from typing import TYPE_CHECKING, Any
from urllib.parse import urlparse

from crawlee import ConcurrencySettings, service_locator
from crawlee.configuration import Configuration
from crawlee.crawlers import HttpCrawler
from crawlee.events import LocalEventManager
from crawlee.storage_clients import MemoryStorageClient
from lxml import etree
from lxml import html as lxml_html

if TYPE_CHECKING:
    from crawlee.crawlers import HttpCrawlingContext, PlaywrightCrawlingContext

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "scaffolds" / "python"))

import runtime as rt

ChromeBinaryInfo = rt.ChromeBinaryInfo


def resolve_canonical_chrome(
    spec: dict[str, Any] | None,
    *,
    env: Mapping[str, str] | None = None,
) -> ChromeBinaryInfo:
    """Resolve and verify the canonical Chromium executable and its `--version`."""
    return rt.resolve_canonical_chrome(
        spec,
        env=env,
        missing_bin_message=(
            "no canonical Chromium binary available for crawlee-py browser mode "
            "(set CHROME_BIN)"
        ),
    )


async def _fetch_robots(seed_url: str) -> list[str]:
    """Fetch and parse `/robots.txt` `Disallow:` rules for the seed origin."""
    parsed = urlparse(seed_url)
    robots_url = f"{parsed.scheme}://{parsed.netloc}/robots.txt"
    try:
        import urllib.request

        def _read_robots() -> str:
            with urllib.request.urlopen(robots_url, timeout=5) as resp:
                return resp.read().decode("utf-8", errors="replace")

        text = await asyncio.to_thread(_read_robots)
    except OSError:
        return []
    else:
        return rt.parse_disallow_rules(text)


def _extract_links_lxml(body: bytes) -> list[str]:
    """Extract `<a href=...>` values using native `lxml.html`."""
    if not body or not body.strip():
        return []
    try:
        doc = lxml_html.fromstring(body)
    except (etree.ParserError, etree.XMLSyntaxError, ValueError):
        return []
    return [str(href) for href in doc.xpath("//a[@href]/@href")]


def extract_handled_fields_lxml(body: bytes) -> dict[str, str | None]:
    """Extract all 20 handled fields from an `article.localhost` page via `lxml`."""
    if not body or not body.strip():
        return rt.empty_handled_fields()
    try:
        doc = lxml_html.fromstring(body)
    except (etree.ParserError, etree.XMLSyntaxError, ValueError):
        return rt.empty_handled_fields()
    return rt.extract_handled_fields_from_lxml(doc)


async def _run_browser_trial(spec: dict[str, Any], started: float) -> dict[str, Any]:
    """Run a browser-backed Crawlee trial with canonical `CHROME_BIN` parity."""
    chrome_info = resolve_canonical_chrome(spec)
    try:
        from crawlee.crawlers import PlaywrightCrawler
    except ImportError as exc:
        msg = (
            "crawlee-py browser mode requires `crawlee[playwright]` "
            f"(validated CHROME_BIN={chrome_info.executable_path})"
        )
        raise RuntimeError(msg) from exc

    seed_url = str(spec["seed_url"])
    target = max(1, int(spec.get("expected_pages", 1)))
    concurrency = max(1, int(spec.get("concurrency", 4)))
    raw_extra = spec.get("extra")
    extra = raw_extra if isinstance(raw_extra, Mapping) else {}
    raw_account = extra.get("account")
    account = raw_account if isinstance(raw_account, str) else "public"
    pg_addr = str(spec.get("proving_ground_addr", ""))
    launch_args: list[str] = []
    if extra.get("require_sandbox") is False:
        launch_args.append("--no-sandbox")
    if ":" in pg_addr:
        host_ip = pg_addr.rsplit(":", 1)[0]
        launch_args.append(
            f"--host-resolver-rules=MAP *.test {host_ip},MAP *.localhost {host_ip}",
        )
    sandbox = rt.sandbox_from_launch_args(launch_args)

    items: list[dict[str, Any]] = []
    seen: set[str] = set()
    first_result_ms: float | None = None
    last_consumed_ms: float | None = None
    service_locator.storage_instance_manager.clear_cache()
    config = Configuration(purge_on_start=True)
    storage_client = MemoryStorageClient()
    event_manager = LocalEventManager()

    crawler = PlaywrightCrawler(
        configuration=config,
        storage_client=storage_client,
        event_manager=event_manager,
        configure_logging=False,
        max_requests_per_crawl=max(target * 2, target + 8),
        max_request_retries=0,
        request_handler_timeout=timedelta(seconds=30),
        concurrency_settings=ConcurrencySettings(
            min_concurrency=concurrency,
            max_concurrency=concurrency,
            desired_concurrency=concurrency,
        ),
        browser_type="chromium",
        headless=True,
        browser_launch_options={
            "executable_path": chrome_info.executable_path,
            "args": launch_args,
        },
        browser_new_context_options={"ignore_https_errors": True},
    )

    @crawler.router.default_handler
    async def handle_rendered(context: PlaywrightCrawlingContext) -> None:
        nonlocal first_result_ms, last_consumed_ms
        url = context.request.loaded_url or context.request.url
        if len(items) >= target:
            return
        status = int(context.response.status) if context.response else 0
        html_text = await context.page.content()
        if status == 200 or status >= 400:
            seen.add(context.request.url)
            seen.add(url)
            page_evidence = await context.page.evaluate(
                "() => ({"
                " scriptMarker: document.querySelector('ul.pages')"
                "?.dataset?.renderedMarker ?? null,"
                " width: window.innerWidth,"
                " height: window.innerHeight"
                "})",
            )
            now_ms = (time.perf_counter() - started) * 1000.0
            if first_result_ms is None:
                first_result_ms = now_ms
            last_consumed_ms = now_ms
            rendered_page: dict[str, Any] = {
                "account": account,
                "sandbox": sandbox,
            }
            obs_w = page_evidence.get("width")
            obs_h = page_evidence.get("height")
            if (
                isinstance(obs_w, int)
                and obs_w > 0
                and isinstance(obs_h, int)
                and obs_h > 0
            ):
                rendered_page["viewport"] = {"width": obs_w, "height": obs_h}
            items.append(
                {
                    "url": url,
                    "status": status,
                    "script_marker": page_evidence.get("scriptMarker"),
                    "rendered_page": rendered_page,
                    "bytes": len(html_text.encode("utf-8")),
                },
            )
        if len(items) >= target:
            return
        hrefs = await context.page.eval_on_selector_all(
            "a[href]",
            "els => els.map(e => e.href)",
        )
        next_urls: list[str] = []
        for href in hrefs:
            resolved = str(href).split("#", 1)[0]
            parsed = urlparse(resolved)
            if parsed.scheme in {"http", "https"} and resolved not in seen:
                next_urls.append(resolved)
        if next_urls:
            await context.add_requests(next_urls)

    await crawler.run([seed_url])
    close_completed_ms = (time.perf_counter() - started) * 1000.0
    fetched = len(items)
    ok = fetched >= target
    return {
        "ok": ok,
        "error": None if ok else f"Crawlee-py fetched {fetched}/{target} pages",
        "pages_fetched": fetched,
        "items": items,
        "browser_launched": True,
        "elapsed_ms": close_completed_ms,
        "delivery_timing": rt.build_delivery_timing(
            fetched,
            first_result_ms,
            last_consumed_ms,
            close_completed_ms,
        ),
    }


async def run_trial(spec: dict[str, Any]) -> dict[str, Any]:
    """Run one Crawlee Python trial using in-memory storage and fair parser parity."""
    started = time.perf_counter()
    if bool(spec.get("render_js", False)):
        return await _run_browser_trial(spec, started)

    seed_url = str(spec["seed_url"])
    scenario = str(spec.get("scenario", "raw"))
    target = max(1, int(spec.get("expected_pages", 1)))
    concurrency = max(1, int(spec.get("concurrency", 4)))
    respect_robots = bool(spec.get("respect_robots", False))

    robots_cache: dict[str, list[str]] = {}
    parsed_seed = urlparse(seed_url)
    seed_origin = f"{parsed_seed.scheme}://{parsed_seed.netloc}"
    seed_port = parsed_seed.port

    async def _robots_for(url: str) -> list[str]:
        if not respect_robots:
            return []
        origin = urlparse(url).netloc
        if origin not in robots_cache:
            robots_cache[origin] = await _fetch_robots(url)
        return robots_cache[origin]

    if respect_robots:
        await _robots_for(seed_url)

    items: list[dict[str, Any]] = []
    seen: set[str] = set()
    first_result_ms: float | None = None
    last_consumed_ms: float | None = None

    service_locator.storage_instance_manager.clear_cache()
    config = Configuration(purge_on_start=True)
    storage_client = MemoryStorageClient()
    event_manager = LocalEventManager()
    crawler = HttpCrawler(
        configuration=config,
        storage_client=storage_client,
        event_manager=event_manager,
        configure_logging=False,
        max_requests_per_crawl=max(target * 2, target + 8),
        max_request_retries=0,
        request_handler_timeout=timedelta(seconds=30),
        concurrency_settings=ConcurrencySettings(
            min_concurrency=concurrency,
            max_concurrency=concurrency,
            desired_concurrency=concurrency,
        ),
    )

    @crawler.router.default_handler
    async def handle_page(context: HttpCrawlingContext) -> None:
        nonlocal first_result_ms, last_consumed_ms
        url = context.request.loaded_url or context.request.url
        if len(items) >= target:
            return
        status = int(context.http_response.status_code)
        body = await context.http_response.read()
        if status == 200 or status >= 400:
            seen.add(context.request.url)
            seen.add(url)
            now_ms = (time.perf_counter() - started) * 1000.0
            if first_result_ms is None:
                first_result_ms = now_ms
            last_consumed_ms = now_ms
            if scenario == "handled" and status == 200:
                fields = extract_handled_fields_lxml(body)
                items.append(
                    {
                        "url": url,
                        "status": status,
                        "title": fields.get("title"),
                        "format": "fields",
                        "fields": fields,
                        "bytes": len(body),
                    },
                )
            else:
                items.append({"url": url, "status": status, "bytes": len(body)})

        if len(items) >= target:
            return

        next_urls: list[str] = []
        for href in _extract_links_lxml(body):
            resolved = rt.normalize_in_scope_url(
                url,
                href,
                seed_origin=seed_origin,
                seed_port=seed_port,
                allow_localhost_subdomains=(scenario == "polite"),
            )
            if resolved is None:
                continue
            rules = await _robots_for(resolved)
            if rules and rt.is_disallowed(urlparse(resolved).path, rules):
                continue
            if resolved not in seen:
                next_urls.append(resolved)
        if next_urls:
            await context.add_requests(next_urls)

    await crawler.run([seed_url])

    close_completed_ms = (time.perf_counter() - started) * 1000.0
    fetched = len(items)
    ok = fetched >= target
    return {
        "ok": ok,
        "error": None if ok else f"Crawlee-py fetched {fetched}/{target} pages",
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


async def _run_trial_entry(
    spec: dict[str, Any],
    _warm_engine_instance_id: str | None,
) -> dict[str, Any]:
    return await run_trial(spec)


def main() -> int:
    """CLI entry point for the Crawlee Python Layer 3 adapter."""
    return rt.run_async_adapter_cli(
        _run_trial_entry,
        ignore_invalid_json=True,
    )


if __name__ == "__main__":
    raise SystemExit(main())

"""Layer 3 Crawlee Python (`crawlee==1.11.4`) competitor adapter.

Speaks symmetric `cold` (`--spec <in> --out <out>`) and `warm` (`--warm` NDJSON
`ready` -> `run` -> `done` -> `quit`) protocols (spec #4144, ticket #4175;
fairness fixes in #4730: `MemoryStorageClient`, `HttpCrawler` + `lxml.html`,
and canonical `CHROME_BIN` version parity for browser-backed mode).
"""

from __future__ import annotations

import sys
import time
from collections.abc import Mapping
from datetime import timedelta
from pathlib import Path
from typing import TYPE_CHECKING, Any, override
from urllib.parse import urlparse

from crawlee import ConcurrencySettings, HttpHeaders, service_locator
from crawlee.configuration import Configuration
from crawlee.crawlers import HttpCrawler
from crawlee.errors import ContextPipelineInterruptedError
from crawlee.events import LocalEventManager
from crawlee.http_clients import ImpitHttpClient
from crawlee.storage_clients import MemoryStorageClient
from lxml import etree
from lxml import html as lxml_html

if TYPE_CHECKING:
    from crawlee import Request
    from crawlee.crawlers import (
        BasicCrawlingContext,
        ParsedHttpCrawlingContext,
        PlaywrightCrawlingContext,
    )
    from crawlee.http_clients import HttpCrawlingResult
    from crawlee.proxy_configuration import ProxyInfo
    from crawlee.sessions import Session
    from crawlee.statistics import Statistics

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "scaffolds" / "python"))

import runtime as rt
from http_frontier import http_client_evidence
from http_route import HttpRoute
from robots import OriginRobots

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


def parse_page(
    body: bytes,
    *,
    handled: bool,
) -> tuple[list[str], dict[str, str | None] | None]:
    """Build one lxml document for both link discovery and field extraction."""
    try:
        doc = lxml_html.fromstring(body)
    except (etree.ParserError, etree.XMLSyntaxError, ValueError):
        return [], rt.empty_handled_fields() if handled else None
    links = [str(href) for href in doc.xpath("//a[@href]/@href")]
    fields = rt.extract_handled_fields_from_lxml(doc) if handled else None
    return links, fields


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

    parsed_seed = urlparse(seed_url)
    seed_origin = f"{parsed_seed.scheme}://{parsed_seed.netloc}"
    seed_port = parsed_seed.port
    timeout_ms = max(1, int(spec.get("timeout_ms", 30000)))
    timeout = timedelta(milliseconds=timeout_ms)
    retry_limit = 0
    route = HttpRoute(str(spec["proving_ground_addr"]))
    origins: dict[str, ImpitHttpClient] = {}

    def origin_client(host: str) -> ImpitHttpClient:
        # Impit keys connections by the numeric transport URL, so keep
        # distinct pools even when all logical origins share one peer.
        if host not in origins:
            origins[host] = ImpitHttpClient(persist_cookies_per_session=False)
        return origins[host]

    class TrialClient(ImpitHttpClient):
        @override
        async def crawl(
            self,
            request: Request,
            *,
            session: Session | None = None,
            proxy_info: ProxyInfo | None = None,
            statistics: Statistics | None = None,
            timeout: timedelta | None = None,
        ) -> HttpCrawlingResult:
            # Keep Crawlee's queue and unique keys on logical URLs. Only
            # the request sent to Impit needs the numeric peer address.
            wire, host = route.connect(request.url)
            outbound = request.model_copy(
                update={
                    "url": wire,
                    "headers": HttpHeaders({**request.headers, "host": host}),
                },
            )
            result = await origin_client(host).crawl(
                request=outbound,
                session=session,
                proxy_info=proxy_info,
                statistics=statistics,
                timeout=timeout,
            )
            request.loaded_url = route.delivered(
                request.url, outbound.loaded_url or wire
            )
            return result

        @override
        async def cleanup(self) -> None:
            for origin in origins.values():
                await origin.cleanup()
            origins.clear()
            await super().cleanup()

    client = TrialClient(persist_cookies_per_session=False)

    async def fetch_rules(url: str) -> tuple[int, str]:
        wire, host = route.connect(url)
        response = await origin_client(host).send_request(
            wire, headers={"Host": host}, timeout=timeout
        )
        body = await response.read()
        return int(response.status_code), body.decode("utf-8", errors="replace")

    robots = OriginRobots(fetch_rules) if respect_robots else None
    failure: str | None = None
    attempts = 0
    budget_rejections = 0
    handler_calls = 0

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
        http_client=client,
        use_session_pool=False,
        retry_on_blocked=False,
        ignore_http_error_status_codes=[s for s in range(400, 500) if s != 429],
        max_request_retries=retry_limit,
        # Crawlee 1.11.4 forwards this to AbstractHttpCrawler even though
        # HttpCrawler advertises only BasicCrawlerOptions. Omitting it
        # would give the rules hook and page request a one-minute budget.
        navigation_timeout=timeout,
        request_handler_timeout=timeout,
        concurrency_settings=ConcurrencySettings(
            min_concurrency=concurrency,
            max_concurrency=concurrency,
            desired_concurrency=concurrency,
        ),
    )

    @crawler.pre_navigation_hook
    async def before_page(context: BasicCrawlingContext) -> None:
        nonlocal attempts, budget_rejections
        url = context.request.url
        if robots is not None and not await robots.allows(url):
            raise ContextPipelineInterruptedError
        if attempts >= target:
            budget_rejections += 1
            raise ContextPipelineInterruptedError
        attempts += 1

    @crawler.failed_request_handler
    async def record_failure(context: BasicCrawlingContext, error: Exception) -> None:
        nonlocal failure
        failure = failure or f"{context.request.url}: {error}"

    @crawler.router.default_handler
    async def handle_page(context: ParsedHttpCrawlingContext[bytes]) -> None:
        nonlocal first_result_ms, last_consumed_ms, handler_calls
        if scenario == "handled":
            handler_calls += 1
        url = context.request.loaded_url or context.request.url
        if len(items) >= target or url in seen:
            return
        status = int(context.http_response.status_code)
        body = context.parsed_content
        seen.update((context.request.url, url))
        item: dict[str, Any] = {"url": url, "status": status, "bytes": len(body)}
        links: list[str] = []
        if status == 200:
            links, fields = parse_page(body, handled=scenario == "handled")
            if fields is not None:
                item.update(title=fields.get("title"), format="fields", fields=fields)
        items.append(item)
        now_ms = (time.perf_counter() - started) * 1000.0
        if first_result_ms is None:
            first_result_ms = now_ms
        last_consumed_ms = now_ms

        if len(items) >= target:
            return

        next_urls: list[str] = []
        for href in links:
            resolved = rt.normalize_in_scope_url(
                url,
                href,
                seed_origin=seed_origin,
                seed_port=seed_port,
                allow_localhost_subdomains=(scenario == "polite"),
            )
            if resolved is None:
                continue
            if resolved not in seen:
                next_urls.append(resolved)
        if next_urls:
            await context.add_requests(next_urls)

    await crawler.run([seed_url])

    close_completed_ms = (time.perf_counter() - started) * 1000.0
    fetched = len(items)
    ok = fetched == target and failure is None
    return {
        "ok": ok,
        "error": None
        if ok
        else failure or f"Crawlee-py fetched {fetched}/{target} pages",
        **({"handler_calls": handler_calls} if scenario == "handled" else {}),
        "pages_fetched": fetched,
        "items": items,
        "browser_launched": False,
        "http_client": http_client_evidence(
            page_attempts=attempts,
            budget_rejections=budget_rejections,
            worker_limit=concurrency,
            page_budget=target,
            request_timeout_ms=timeout_ms,
            retry_limit=retry_limit,
            # Impit does not expose a limit on internal transport replays.
            transport_retry_limit=None,
            respect_robots=robots is not None,
            # The in-memory request queue stores no HTTP responses.
            cache_enabled=False,
        ),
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

"""Layer 3 Crawl4AI (`crawl4ai==0.9.6`) competitor adapter (spec #4667, ticket #4670).

Speaks symmetric `cold` (`--spec <in> --out <out>`) and `warm` (`--warm` NDJSON
`ready` -> `run` -> `done` -> `quit`) protocols using Crawl4AI's
`AsyncHTTPCrawlerStrategy` directly with a single lxml document across `raw`,
`polite`, `realistic`, `handled`, and `extraction` workloads on both `Default`
and `Matched` axes without launching a browser.
"""

from __future__ import annotations

import math
import os
import sys
from contextlib import AsyncExitStack
from pathlib import Path
from typing import TYPE_CHECKING, Any

from aiohttp import ClientOSError, ClientTimeout, ServerDisconnectedError
from crawl4ai import CrawlerRunConfig, HTTPCrawlerConfig
from crawl4ai.async_crawler_strategy import (
    AsyncHTTPCrawlerStrategy,
    HTTPCrawlerError,
    HTTPStatusError,
)
from lxml import etree
from lxml import html as lxml_html

if TYPE_CHECKING:
    from collections.abc import Callable

    from aiohttp import ClientHandlerType, ClientRequest, ClientResponse

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "scaffolds" / "python"))

import runtime as rt
from http_frontier import HttpPage, HttpTrial
from http_route import HttpRoute


async def _single_attempt(
    request: ClientRequest,
    handler: ClientHandlerType,
) -> ClientResponse:
    # aiohttp automatically retries a dropped GET once. Surface the first
    # failure through the strategy's public middleware hook in Matched.
    try:
        return await handler(request)
    except (ClientOSError, ServerDisconnectedError) as exc:
        raise RuntimeError(str(exc)) from exc


def _article(doc: lxml_html.HtmlElement, requested_format: str) -> tuple[str, str]:
    title = rt.collapse_ws(doc.xpath("string(//title[1])"))
    paragraphs = [
        text
        for node in doc.cssselect("article.item > p")
        if (text := rt.collapse_ws(node.text_content()))
    ]
    if requested_format == "markdown":
        headings = doc.cssselect("article.item > h1.name")
        if headings and (heading := rt.collapse_ws(headings[0].text_content())):
            paragraphs.insert(0, f"# {heading}")
    return title, "\n\n".join(paragraphs)


def build_request_hook(
    route: HttpRoute, *, matched: bool, timeout_ms: int
) -> Callable[[str, dict[str, Any]], None]:
    """Configure Crawl4AI's outgoing aiohttp requests for one job."""

    async def route_request(
        request: ClientRequest,
        handler: ClientHandlerType,
    ) -> ClientResponse:
        # aiohttp has already set Host from the logical URL. Route only
        # the socket connection so relative redirects stay on the site.
        request.url = request.url.with_host(route.host)
        return await handler(request)

    middlewares = (route_request, _single_attempt) if matched else (route_request,)
    # Crawl4AI caps connection setup at 10 s and reads at 30 s. Matched
    # uses one deadline across redirects, without aiohttp's second rounding.
    timeout = (
        ClientTimeout(total=timeout_ms / 1000, ceil_threshold=math.inf)
        if matched
        else None
    )

    def configure_request(_url: str, options: dict[str, Any]) -> None:
        options["middlewares"] = middlewares
        if timeout is not None:
            options["timeout"] = timeout

    return configure_request


async def run_trial(spec: dict[str, Any]) -> dict[str, Any]:
    """Fetch through Crawl4AI's HTTP strategy without converting HTML to Markdown."""
    trial = HttpTrial(spec)
    route = HttpRoute(str(spec["proving_ground_addr"]))
    config = CrawlerRunConfig(verbose=False, page_timeout=trial.timeout_ms)
    matched = spec.get("guarantee_axis", "matched") == "matched"
    configure_request = build_request_hook(
        route, matched=matched, timeout_ms=trial.timeout_ms
    )
    async with AsyncExitStack() as stack:
        strategies: dict[str, AsyncHTTPCrawlerStrategy] = {}

        async def request(url: str) -> tuple[int, str, str]:
            # The strategy owns its aiohttp connector and does not expose a
            # DNS resolver. Give each logical origin its own connection pool.
            _, host = route.connect(url)
            if host not in strategies:
                strategy = await stack.enter_async_context(
                    AsyncHTTPCrawlerStrategy(
                        browser_config=HTTPCrawlerConfig(follow_redirects=True),
                        max_connections=trial.concurrency,
                    )
                )
                strategy.set_hook("before_request", configure_request)
                strategies[host] = strategy
            try:
                response = await strategies[host].crawl(url, config=config)
            except HTTPCrawlerError as error:
                # The strategy wraps a non-success status after consuming the
                # response. It exposes the original status, but no HTML body.
                if isinstance(error.__context__, HTTPStatusError):
                    return error.__context__.status_code, url, ""
                raise
            return (
                int(response.status_code),
                route.delivered(url, str(response.redirected_url or url)),
                response.html or "",
            )

        async def fetch_rules(url: str) -> tuple[int, str]:
            status, _, text = await request(url)
            return status, text

        async def fetch(url: str) -> HttpPage:
            status, final_url, html = await request(url)
            page = trial.received(final_url, status, len(html.encode("utf-8")))
            if status != 200:
                return page
            try:
                doc = lxml_html.fromstring(html)
            except (etree.ParserError, etree.XMLSyntaxError, ValueError):
                if trial.scenario == "handled":
                    page.fields = rt.empty_handled_fields()
                return page
            if trial.scenario == "handled":
                page.fields = rt.extract_handled_fields_from_lxml(doc)
            elif trial.extract:
                page.article = _article(doc, trial.format)
            page.links = [str(href) for href in doc.xpath("//a[@href]/@href")]
            return page

        await trial.crawl(fetch, fetch_rules)
    return trial.result(transport_retry_limit=0 if matched else 1)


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

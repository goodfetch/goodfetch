"""Layer 3 Scrapling (`scrapling==0.5.3`) competitor adapter (spec #4667, ticket #4670).

Speaks symmetric `cold` (`--spec <in> --out <out>`) and `warm` (`--warm` NDJSON
`ready` -> `run` -> `done` -> `quit`) protocols across `raw`, `polite`,
`realistic`, `handled`, and `extraction` workloads on both `Default` and
`Matched` axes without launching a browser.
"""

from __future__ import annotations

import logging
import sys
from contextlib import AsyncExitStack
from pathlib import Path
from typing import TYPE_CHECKING, Any

from scrapling.fetchers import FetcherSession

if TYPE_CHECKING:
    from scrapling.engines.static import _ASyncSessionLogic
    from scrapling.engines.toolbelt.custom import Response

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "scaffolds" / "python"))

import runtime as rt
from http_frontier import HttpPage, HttpTrial
from http_route import HttpRoute

# FetcherSession 0.5.3 creates curl_cffi.AsyncSession with the default pool
# of ten clients and exposes no pool-size option.
CLIENTS_PER_SESSION = 10


def _opt_text(raw: str | None) -> str | None:
    if raw is None:
        return None
    cleaned = rt.collapse_ws(raw)
    return cleaned or None


def _extract_handled_fields(page: Response) -> dict[str, str | None]:
    """Extract all 20 handled fields from an `article.localhost` page via Scrapling."""

    def first_text(selector: str) -> str | None:
        found = page.css(selector)
        if not found:
            return None
        return _opt_text(found[0].get_all_text(separator="", valid_values=False))

    def first_attr(selector: str, attr: str) -> str | None:
        found = page.css(selector)
        if not found:
            return None
        return _opt_text(found[0].attrib.get(attr))

    fields: dict[str, str | None] = {
        "title": first_text("title"),
        "name": first_text("article.item h1.name"),
        "id": first_attr("article.item", "data-id"),
        "home": first_attr("nav a", "href"),
        "home_label": first_text("nav a"),
        "header": first_text("header p"),
        "nav": first_text("nav p"),
        "footer": first_text("footer p"),
    }

    child_links = page.css("ul.pages li > a")
    if len(child_links) >= 1:
        fields["first_child"] = _opt_text(child_links[0].attrib.get("href"))
        fields["first_child_name"] = _opt_text(
            child_links[0].get_all_text(separator="", valid_values=False)
        )
    else:
        fields["first_child"] = None
        fields["first_child_name"] = None
    if len(child_links) >= 2:
        fields["second_child"] = _opt_text(child_links[1].attrib.get("href"))
        fields["second_child_name"] = _opt_text(
            child_links[1].get_all_text(separator="", valid_values=False)
        )
    else:
        fields["second_child"] = None
        fields["second_child_name"] = None

    paragraphs = page.css("article.item > p")
    for idx in range(1, 9):
        key = f"paragraph_{idx}"
        if idx - 1 < len(paragraphs):
            fields[key] = _opt_text(
                paragraphs[idx - 1].get_all_text(separator="", valid_values=False)
            )
        else:
            fields[key] = None
    return fields


def _extract_main_article(page: Response, requested_format: str) -> tuple[str, str]:
    """Extract title and multi-paragraph main content via Scrapling selectors."""
    title_nodes = page.css("title")
    title = (
        rt.collapse_ws(title_nodes[0].get_all_text(separator="", valid_values=False))
        if title_nodes
        else ""
    )

    paragraphs = [
        text
        for node in page.css("article.item > p")
        if (text := rt.collapse_ws(node.get_all_text(separator="", valid_values=False)))
    ]

    if requested_format == "markdown":
        heading_nodes = page.css("article.item h1.name")
        heading = (
            rt.collapse_ws(
                heading_nodes[0].get_all_text(separator="", valid_values=False)
            )
            if heading_nodes
            else ""
        )
        parts = ([f"# {heading}"] if heading else []) + paragraphs
        return title, "\n\n".join(parts)
    return title, "\n\n".join(paragraphs)


async def run_trial(spec: dict[str, Any]) -> dict[str, Any]:
    """Run one Scrapling HTTP crawl or extraction trial against the Proving ground."""
    trial = HttpTrial(spec)
    route = HttpRoute(str(spec["proving_ground_addr"]))
    async with AsyncExitStack() as stack:
        # FetcherSession exposes neither a DNS hook nor the pool size. Lease
        # a slot on a session belonging to this origin, growing on demand.
        pools: dict[str, list[_ASyncSessionLogic]] = {}

        async def get(url: str) -> Response:
            wire, host = route.connect(url)
            clients = pools.setdefault(host, [])
            if not clients:
                session = await stack.enter_async_context(
                    FetcherSession(
                        impersonate=None,
                        stealthy_headers=spec.get("guarantee_axis") == "default",
                        follow_redirects=True,
                        retries=0,
                        timeout=trial.timeout_ms / 1000,
                    ),
                )
                clients.extend([session] * CLIENTS_PER_SESSION)
            client = clients.pop()
            try:
                return await client.get(wire, headers={"Host": host})
            finally:
                clients.append(client)

        async def fetch_rules(url: str) -> tuple[int, str]:
            response = await get(url)
            return response.status, response.body.decode("utf-8", errors="replace")

        async def fetch(url: str) -> HttpPage:
            response = await get(url)
            page = trial.received(
                route.delivered(url, str(response.url or url)),
                int(response.status),
                len(response.body),
            )
            if page.status == 200:
                if trial.scenario == "handled":
                    page.fields = _extract_handled_fields(response)
                elif trial.extract:
                    page.article = _extract_main_article(response, trial.format)
                page.links = [
                    str(href) for href in response.css("a[href]::attr(href)").getall()
                ]
            return page

        await trial.crawl(fetch, fetch_rules)
    # FetcherSession's retries=0 controls its own loop. libcurl can still
    # replay a failed keep-alive request and exposes no retry limit here.
    return trial.result(transport_retry_limit=None)


async def _run_trial_entry(
    spec: dict[str, Any],
    _warm_engine_instance_id: str | None,
) -> dict[str, Any]:
    return await run_trial(spec)


def main() -> int:
    """CLI entry point for the Scrapling Layer 3 adapter."""
    logging.getLogger("scrapling").setLevel(logging.CRITICAL)
    return rt.run_async_adapter_cli(
        _run_trial_entry,
        redirect_stdout_to_stderr=True,
        ignore_invalid_json=True,
    )


if __name__ == "__main__":
    raise SystemExit(main())

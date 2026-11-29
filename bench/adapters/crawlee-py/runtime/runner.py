"""Isolated Crawlee Python runner executing BeautifulSoupCrawler (spec #152, #180)."""

from __future__ import annotations

import asyncio
import json
import logging
import re
import sys
from urllib.parse import urljoin, urlsplit

from crawlee import ConcurrencySettings, Request
from crawlee.configuration import Configuration
from crawlee.crawlers import BeautifulSoupCrawler, BeautifulSoupCrawlingContext
from crawlee.storage_clients import MemoryStorageClient

_PRICE_RE = re.compile(r"([0-9]+\.[0-9]{2})")


async def _run(kind: str, start_url: str, pg_addr: str, concurrency: int) -> None:
    logging.disable(logging.CRITICAL)
    parsed = urlsplit(start_url)
    host_header = parsed.netloc
    loopback_start = f"http://{pg_addr}{parsed.path or '/'}"
    if parsed.query:
        loopback_start += f"?{parsed.query}"

    records: list[dict[str, str]] = []
    seen: set[str] = {loopback_start}
    config = Configuration(purge_on_start=False)
    crawler = BeautifulSoupCrawler(
        configuration=config,
        storage_client=MemoryStorageClient(),
        concurrency_settings=ConcurrencySettings(
            max_concurrency=max(1, concurrency),
            desired_concurrency=max(1, concurrency),
        ),
        max_request_retries=0,
    )

    @crawler.router.default_handler
    async def handle(context: BeautifulSoupCrawlingContext) -> None:
        soup = context.soup
        if kind == "crawl":
            for li in soup.select("li.product"):
                price_el = li.select_one("span.price")
                price_match = _PRICE_RE.search(price_el.get_text() if price_el else "")
                link_el = li.select_one("a")
                records.append(
                    {
                        "id": str(li.get("data-id", "")),
                        "name": link_el.get_text() if link_el else "",
                        "price": price_match.group(1) if price_match else "",
                    }
                )
            next_el = soup.select_one("a[rel=next]")
            if next_el is not None and next_el.get("href"):
                next_url = urljoin(context.request.url, str(next_el["href"]))
                np = urlsplit(next_url)
                lb = f"http://{pg_addr}{np.path or '/'}"
                if np.query:
                    lb += f"?{np.query}"
                if lb not in seen:
                    seen.add(lb)
                    await context.add_requests(
                        [Request.from_url(lb, headers={"Host": host_header})]
                    )
        else:
            rows = soup.select("tr.product")
            if rows:
                for row in rows:
                    name_el = row.select_one("td.name")
                    price_el = row.select_one("td.price")
                    price_match = _PRICE_RE.search(
                        price_el.get_text() if price_el else ""
                    )
                    records.append(
                        {
                            "id": str(row.get("data-id", "")),
                            "name": name_el.get_text() if name_el else "",
                            "price": price_match.group(1) if price_match else "",
                        }
                    )
            else:
                art = soup.select_one("article.product")
                name_el = soup.select_one("h1.name")
                price_el = soup.select_one("span.price")
                records.append(
                    {
                        "id": str(art.get("data-id", "")) if art else "",
                        "name": name_el.get_text() if name_el else "",
                        "price": str(price_el.get("data-price", ""))
                        if price_el
                        else "",
                    }
                )

    await crawler.run([Request.from_url(loopback_start, headers={"Host": host_header})])
    sys.stdout.write(json.dumps(records))


def main() -> None:
    """CLI entry point invoked by goodfetch_bench_crawlee_py.adapter."""
    kind, start_url, pg_addr, conc = (
        sys.argv[1],
        sys.argv[2],
        sys.argv[3],
        int(sys.argv[4]),
    )
    asyncio.run(_run(kind, start_url, pg_addr, conc))


if __name__ == "__main__":
    main()

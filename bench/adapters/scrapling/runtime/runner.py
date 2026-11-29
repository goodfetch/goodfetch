"""Isolated Scrapling runner executing Fetcher + Selector (spec #152, #180)."""

from __future__ import annotations

import json
import re
import sys
from urllib.parse import urljoin, urlsplit

from scrapling.fetchers import Fetcher

_PRICE_RE = re.compile(r"([0-9]+\.[0-9]{2})")


def _run(kind: str, start_url: str, pg_addr: str) -> list[dict[str, str]]:
    parsed = urlsplit(start_url)
    host_header = parsed.netloc
    loopback_start = f"http://{pg_addr}{parsed.path or '/'}"
    if parsed.query:
        loopback_start += f"?{parsed.query}"

    records: list[dict[str, str]] = []
    if kind == "crawl":
        seen: set[str] = set()
        current: str | None = loopback_start
        while current is not None and current not in seen:
            seen.add(current)
            page = Fetcher.get(
                current, headers={"Host": host_header}, stealthy_headers=False
            )
            for li in page.css("li.product"):
                price_text = li.css("span.price::text").get("")
                price_match = _PRICE_RE.search(str(price_text))
                records.append(
                    {
                        "id": str(li.attrib.get("data-id", "")),
                        "name": str(li.css("a::text").get("")),
                        "price": price_match.group(1) if price_match else "",
                    }
                )
            next_href = page.css("a[rel=next]::attr(href)").get()
            if next_href:
                next_url = urljoin(current, str(next_href))
                np = urlsplit(next_url)
                lb = f"http://{pg_addr}{np.path or '/'}"
                if np.query:
                    lb += f"?{np.query}"
                current = lb
            else:
                current = None
        return records

    page = Fetcher.get(
        loopback_start, headers={"Host": host_header}, stealthy_headers=False
    )
    rows = page.css("tr.product")
    if rows:
        for row in rows:
            price_text = row.css("td.price::text").get("")
            price_match = _PRICE_RE.search(str(price_text))
            records.append(
                {
                    "id": str(row.attrib.get("data-id", "")),
                    "name": str(row.css("td.name::text").get("")),
                    "price": price_match.group(1) if price_match else "",
                }
            )
    else:
        records.append(
            {
                "id": str(page.css("article.product::attr(data-id)").get("")),
                "name": str(page.css("h1.name::text").get("")),
                "price": str(page.css("span.price::attr(data-price)").get("")),
            }
        )
    return records


def main() -> None:
    """CLI entry point invoked by goodfetch_bench_scrapling.adapter."""
    kind, start_url, pg_addr = sys.argv[1], sys.argv[2], sys.argv[3]
    records = _run(kind, start_url, pg_addr)
    sys.stdout.write(json.dumps(records))


if __name__ == "__main__":
    main()

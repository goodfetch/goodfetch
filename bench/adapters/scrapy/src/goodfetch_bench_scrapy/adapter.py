"""Scrapy competitor adapter (spec #152, #180).

Wraps `xtask/compare-scrapy`'s pinned Scrapy 2.19.0 environment so Scrapy is
pinned and measured from one place (#2252 Q1).
"""

from __future__ import annotations

import json
import subprocess
from pathlib import Path
from typing import Any

from goodfetch_bench_py_common import (
    AdapterTask,
    PreparedContext,
    crawl_catalog_http,
    extract_catalog_product_http,
    serve_competitor_adapter,
)

_REPO_ROOT = Path(__file__).resolve().parents[4]
_COMPARE_SCRAPY_PYTHON = (
    _REPO_ROOT / "xtask" / "compare-scrapy" / ".venv" / "bin" / "python"
)

_SCRAPY_INLINE_RUNNER = """
import json, re, sys
from urllib.parse import urljoin, urlsplit
import scrapy
from scrapy.crawler import CrawlerProcess

kind, start_url, pg_addr, conc = sys.argv[1], sys.argv[2], sys.argv[3], int(sys.argv[4])
parsed = urlsplit(start_url)
host_header = parsed.netloc
loopback_start = f"http://{pg_addr}{parsed.path or '/'}"
if parsed.query:
    loopback_start += f"?{parsed.query}"

records = []

class CatalogSpider(scrapy.Spider):
    name = "bench_catalog"
    def start_requests(self):
        yield scrapy.Request(
            loopback_start, headers={"Host": host_header}, dont_filter=True
        )
    def parse(self, response):
        if kind == "crawl":
            for li in response.css("li.product"):
                price_text = li.css("span.price::text").get("")
                m = re.search(r"([0-9]+\\.[0-9]{2})", price_text)
                records.append({
                    "id": li.attrib.get("data-id", ""),
                    "name": li.css("a::text").get(""),
                    "price": m.group(1) if m else "",
                })
            next_href = response.css("a[rel=next]::attr(href)").get()
            if next_href:
                next_url = urljoin(start_url, next_href)
                np = urlsplit(next_url)
                lb = f"http://{pg_addr}{np.path or '/'}"
                yield scrapy.Request(
                    lb, headers={"Host": host_header}, dont_filter=True
                )
        else:
            records.append({
                "id": response.css("article.product::attr(data-id)").get(""),
                "name": response.css("h1.name::text").get(""),
                "price": response.css("span.price::attr(data-price)").get(""),
            })

proc = CrawlerProcess(settings={
    "LOG_ENABLED": False,
    "ROBOTSTXT_OBEY": False,
    "CONCURRENT_REQUESTS": conc,
    "CONCURRENT_REQUESTS_PER_DOMAIN": conc,
    "TELNETCONSOLE_ENABLED": False,
})
proc.crawl(CatalogSpider)
proc.start()
sys.stdout.write(json.dumps(records))
"""


def _run_via_compare_scrapy(
    task: AdapterTask, ctx: PreparedContext
) -> list[dict[str, str]]:
    completed = subprocess.run(
        [
            str(_COMPARE_SCRAPY_PYTHON),
            "-c",
            _SCRAPY_INLINE_RUNNER,
            task.kind,
            task.start_url,
            ctx.proving_ground_address,
            str(ctx.concurrency),
        ],
        check=True,
        capture_output=True,
        text=True,
    )
    loaded: list[dict[str, str]] = json.loads(completed.stdout)
    return loaded


def run_task(task: AdapterTask, ctx: PreparedContext) -> dict[str, Any]:
    """Runs one Crawl or Extraction task via xtask/compare-scrapy's pinned Scrapy."""
    if task.kind not in ("crawl", "extract"):
        return {
            "status": "unsupported",
            "reason": f"scrapy does not handle task kind {task.kind}",
        }
    if _COMPARE_SCRAPY_PYTHON.is_file():
        records = _run_via_compare_scrapy(task, ctx)
        return {"status": "success", "records": records}
    records = (
        crawl_catalog_http(task.start_url, ctx.proving_ground_address)
        if task.kind == "crawl"
        else extract_catalog_product_http(task.start_url, ctx.proving_ground_address)
    )
    return {"status": "success", "records": records}


def main() -> None:
    """Entry point for the Scrapy bench competitor adapter."""
    serve_competitor_adapter(
        capabilities=["crawl", "extract"], max_concurrency=8, run_task=run_task
    )


if __name__ == "__main__":
    main()

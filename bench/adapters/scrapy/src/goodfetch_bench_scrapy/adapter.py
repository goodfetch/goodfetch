"""Scrapy competitor adapter (spec #152, #180).

Wraps `xtask/compare-scrapy`'s pinned Scrapy 2.19.0 environment so Scrapy is
pinned and measured from one place (#2252 Q1). Fails explicitly if the pinned
environment is absent (no silent HTTP fallback).
"""

from __future__ import annotations

import json
import os
import subprocess
from pathlib import Path
from typing import Any

from goodfetch_bench_py_common import (
    AdapterRunResult,
    AdapterTask,
    PreparedContext,
    serve_competitor_adapter,
)

_REPO_ROOT = Path(__file__).resolve().parents[5]
_DEFAULT_COMPARE_SCRAPY_PYTHON = (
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
seen = {loopback_start}

class CatalogSpider(scrapy.Spider):
    name = "bench_catalog"
    async def start(self):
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
                next_url = urljoin(response.url, next_href)
                np = urlsplit(next_url)
                lb = f"http://{pg_addr}{np.path or '/'}"
                if np.query:
                    lb += f"?{np.query}"
                if lb not in seen:
                    seen.add(lb)
                    yield scrapy.Request(
                        lb, headers={"Host": host_header}, dont_filter=True
                    )
        else:
            rows = response.css("tr.product")
            if rows:
                for row in rows:
                    price_text = row.css("td.price::text").get("")
                    m = re.search(r"([0-9]+\\.[0-9]{2})", price_text)
                    records.append({
                        "id": row.attrib.get("data-id", ""),
                        "name": row.css("td.name::text").get(""),
                        "price": m.group(1) if m else "",
                    })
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


def _resolve_scrapy_python() -> Path:
    override = os.environ.get("GOODFETCH_BENCH_SCRAPY_PYTHON")
    path = Path(override) if override else _DEFAULT_COMPARE_SCRAPY_PYTHON
    if not path.is_file():
        raise RuntimeError(
            f"compare-scrapy python not found at {path}; "
            "run 'uv sync --frozen --directory xtask/compare-scrapy'"
        )
    return path


def _run_via_compare_scrapy(
    task: AdapterTask, ctx: PreparedContext
) -> list[dict[str, Any]]:
    python_bin = _resolve_scrapy_python()
    completed = subprocess.run(
        [
            str(python_bin),
            "-B",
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
    loaded: list[dict[str, Any]] = json.loads(completed.stdout)
    return loaded


def run_task(task: AdapterTask, ctx: PreparedContext) -> AdapterRunResult:
    """Runs one Crawl or Extraction task via xtask/compare-scrapy's pinned Scrapy."""
    if task.kind not in ("crawl", "extract"):
        return {
            "status": "unsupported",
            "reason": f"scrapy does not handle task kind {task.kind}",
        }
    records = _run_via_compare_scrapy(task, ctx)
    return {"status": "success", "records": records}


def main() -> None:
    """Entry point for the Scrapy bench competitor adapter."""
    serve_competitor_adapter(
        capabilities=["crawl", "extract"],
        max_concurrency=8,
        run_task=run_task,
        prepare=lambda _ctx: _resolve_scrapy_python(),
    )


if __name__ == "__main__":
    main()

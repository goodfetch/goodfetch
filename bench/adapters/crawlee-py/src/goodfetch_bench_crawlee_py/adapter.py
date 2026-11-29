"""Crawlee Python competitor adapter (spec #152, #180)."""

from __future__ import annotations

from typing import Any

from goodfetch_bench_py_common import (
    AdapterTask,
    PreparedContext,
    crawl_catalog_http,
    extract_catalog_product_http,
    serve_competitor_adapter,
)


def run_task(task: AdapterTask, ctx: PreparedContext) -> dict[str, Any]:
    """Runs one Crawl or Extraction task on the Proving ground."""
    if task.kind not in ("crawl", "extract"):
        return {
            "status": "unsupported",
            "reason": f"crawlee-py does not handle task kind {task.kind}",
        }
    records = (
        crawl_catalog_http(task.start_url, ctx.proving_ground_address)
        if task.kind == "crawl"
        else extract_catalog_product_http(task.start_url, ctx.proving_ground_address)
    )
    return {"status": "success", "records": records}


def main() -> None:
    """Entry point for the Crawlee Python bench competitor adapter."""
    serve_competitor_adapter(
        capabilities=["crawl", "extract"], max_concurrency=8, run_task=run_task
    )


if __name__ == "__main__":
    main()

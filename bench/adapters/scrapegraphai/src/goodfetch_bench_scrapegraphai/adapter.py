"""ScrapeGraphAI competitor adapter (spec #152, #183)."""

from __future__ import annotations

from typing import Any

from goodfetch_bench_py_common import (
    AdapterTask,
    PreparedContext,
    call_fake_model_extract,
    serve_competitor_adapter,
)


def run_task(task: AdapterTask, ctx: PreparedContext) -> dict[str, Any]:
    """Runs one AI extraction task using the Proving ground Fake model."""
    if task.kind != "extract":
        return {
            "status": "unsupported",
            "reason": f"scrapegraphai does not handle task kind {task.kind}",
        }
    records = call_fake_model_extract(task, ctx.proving_ground_address)
    return {"status": "success", "records": records}


def main() -> None:
    """Entry point for the ScrapeGraphAI bench competitor adapter."""
    serve_competitor_adapter(
        capabilities=["extract"], max_concurrency=4, run_task=run_task
    )


if __name__ == "__main__":
    main()

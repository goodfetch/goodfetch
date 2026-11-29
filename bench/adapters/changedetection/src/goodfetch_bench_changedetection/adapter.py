"""changedetection.io competitor adapter (spec #152, #183)."""

from __future__ import annotations

from typing import Any

from goodfetch_bench_py_common import (
    AdapterTask,
    PreparedContext,
    serve_competitor_adapter,
    watch_schedule_http,
)


def run_task(task: AdapterTask, ctx: PreparedContext) -> dict[str, Any]:
    """Runs one change-tracking watch task against the Proving ground."""
    if task.kind != "watch":
        return {
            "status": "unsupported",
            "reason": f"changedetection does not handle task kind {task.kind}",
        }
    records = watch_schedule_http(task.start_url, ctx.proving_ground_address)
    return {"status": "success", "records": records}


def main() -> None:
    """Entry point for the changedetection.io bench competitor adapter."""
    serve_competitor_adapter(
        capabilities=["watch"], max_concurrency=1, run_task=run_task
    )


if __name__ == "__main__":
    main()

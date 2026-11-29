"""Crawlee Python competitor adapter (spec #152, #180).

Invokes the pinned Crawlee Python 1.11.4 runtime (`BeautifulSoupCrawler`) in
`bench/adapters/crawlee-py/runtime/`. Fails explicitly if the runtime is absent
(no silent HTTP fallback).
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

_PACKAGE_ROOT = Path(__file__).resolve().parents[2]
_RUNTIME_DIR = _PACKAGE_ROOT / "runtime"
_DEFAULT_PYTHON = _RUNTIME_DIR / ".venv" / "bin" / "python"
_RUNNER = _RUNTIME_DIR / "runner.py"


def _resolve_python() -> Path:
    override = os.environ.get("GOODFETCH_BENCH_CRAWLEE_PY_PYTHON")
    path = Path(override) if override else _DEFAULT_PYTHON
    if not path.is_file():
        raise RuntimeError(
            f"crawlee-py runtime python not found at {path}; "
            "run 'uv sync --frozen --directory bench/adapters/crawlee-py/runtime'"
        )
    return path


def run_task(task: AdapterTask, ctx: PreparedContext) -> AdapterRunResult:
    """Runs one Crawl or Extraction task via pinned Crawlee Python."""
    if task.kind not in ("crawl", "extract"):
        return {
            "status": "unsupported",
            "reason": f"crawlee-py does not handle task kind {task.kind}",
        }
    python_bin = _resolve_python()
    completed = subprocess.run(
        [
            str(python_bin),
            "-B",
            str(_RUNNER),
            task.kind,
            task.start_url,
            ctx.proving_ground_address,
            str(ctx.concurrency),
        ],
        check=True,
        capture_output=True,
        text=True,
    )
    records: list[dict[str, Any]] = json.loads(completed.stdout)
    return {"status": "success", "records": records}


def main() -> None:
    """Entry point for the Crawlee Python bench competitor adapter."""
    serve_competitor_adapter(
        capabilities=["crawl", "extract"],
        max_concurrency=8,
        run_task=run_task,
        prepare=lambda _ctx: _resolve_python(),
    )


if __name__ == "__main__":
    main()

"""Skyvern competitor adapter (spec #152, #183).

Invokes the pinned Skyvern 1.0.58 SDK client (`skyvern.client.Skyvern.run_task`)
against `SKYVERN_BASE_URL`. Fails explicitly when either the runtime or
`SKYVERN_BASE_URL` is absent.
"""

from __future__ import annotations

import os
from pathlib import Path

from goodfetch_bench_py_common import (
    AdapterRunResult,
    AdapterTask,
    PreparedContext,
    resolve_runtime_python,
    run_isolated_python,
    serve_competitor_adapter,
)

_PACKAGE_ROOT = Path(__file__).resolve().parents[2]
_RUNTIME_DIR = _PACKAGE_ROOT / "runtime"
_DEFAULT_PYTHON = _RUNTIME_DIR / ".venv" / "bin" / "python"
_RUNNER = _RUNTIME_DIR / "runner.py"


def _prepare(_ctx: PreparedContext) -> Path:
    if not os.environ.get("SKYVERN_BASE_URL", "").strip():
        raise RuntimeError(
            "SKYVERN_BASE_URL is not set; start Skyvern self-hosted (or the local "
            "v1 stand-in) and set SKYVERN_BASE_URL"
        )
    return resolve_runtime_python(
        env_var="GOODFETCH_BENCH_SKYVERN_PYTHON",
        default_path=_DEFAULT_PYTHON,
        sync_hint="uv sync --frozen --directory bench/adapters/skyvern/runtime",
    )


def run_task(task: AdapterTask, ctx: PreparedContext) -> AdapterRunResult:
    """Runs an extraction or agent task via pinned Skyvern SDK."""
    if task.kind != "extract":
        return {
            "status": "unsupported",
            "reason": f"skyvern does not handle task kind {task.kind}",
        }
    python_bin = _prepare(ctx)
    records = run_isolated_python(
        python_bin,
        _RUNNER,
        [task.id, task.start_url, ctx.proving_ground_address],
    )
    return {"status": "success", "records": records}


def main() -> None:
    """Entry point for the Skyvern bench competitor adapter."""
    serve_competitor_adapter(
        capabilities=["extract"],
        max_concurrency=4,
        run_task=run_task,
        prepare=_prepare,
    )


if __name__ == "__main__":
    main()

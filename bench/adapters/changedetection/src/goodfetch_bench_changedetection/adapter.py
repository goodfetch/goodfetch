"""changedetection.io competitor adapter (spec #152, #183).

Invokes the pinned changedetection.io 0.45.14 runtime (`html_tools` + `diff`)
over `schedule/1` time steps. Fails explicitly when the runtime is absent.
"""

from __future__ import annotations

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


def _resolve_python() -> Path:
    return resolve_runtime_python(
        env_var="GOODFETCH_BENCH_CHANGEDETECTION_PYTHON",
        default_path=_DEFAULT_PYTHON,
        sync_hint="uv sync --frozen --directory bench/adapters/changedetection/runtime",
    )


def run_task(task: AdapterTask, ctx: PreparedContext) -> AdapterRunResult:
    """Watches Proving ground schedule revisions via pinned changedetection.io."""
    if task.kind != "watch":
        return {
            "status": "unsupported",
            "reason": f"changedetection does not handle task kind {task.kind}",
        }
    records = run_isolated_python(
        _resolve_python(),
        _RUNNER,
        [task.start_url, ctx.proving_ground_address],
    )
    return {"status": "success", "records": records}


def main() -> None:
    """Entry point for the changedetection.io bench competitor adapter."""
    serve_competitor_adapter(
        capabilities=["watch"],
        max_concurrency=1,
        run_task=run_task,
        prepare=lambda _ctx: _resolve_python(),
    )


if __name__ == "__main__":
    main()

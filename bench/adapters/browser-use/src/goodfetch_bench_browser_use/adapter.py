"""Browser Use competitor adapter (spec #152, #183).

Invokes the pinned Browser Use 1.0.9 runtime (`ChatOpenAI` + `pydantic_ai.Agent`)
routed to the Proving ground Fake model. Fails explicitly when the runtime is absent.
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
        env_var="GOODFETCH_BENCH_BROWSER_USE_PYTHON",
        default_path=_DEFAULT_PYTHON,
        sync_hint="uv sync --frozen --directory bench/adapters/browser-use/runtime",
    )


def run_task(task: AdapterTask, ctx: PreparedContext) -> AdapterRunResult:
    """Runs an extraction or agent task via pinned Browser Use."""
    if task.kind != "extract":
        return {
            "status": "unsupported",
            "reason": f"browser-use does not handle task kind {task.kind}",
        }
    records = run_isolated_python(
        _resolve_python(),
        _RUNNER,
        [task.id, task.start_url, ctx.proving_ground_address],
    )
    return {"status": "success", "records": records}


def main() -> None:
    """Entry point for the Browser Use bench competitor adapter."""
    serve_competitor_adapter(
        capabilities=["extract"],
        max_concurrency=4,
        run_task=run_task,
        prepare=lambda _ctx: _resolve_python(),
    )


if __name__ == "__main__":
    main()

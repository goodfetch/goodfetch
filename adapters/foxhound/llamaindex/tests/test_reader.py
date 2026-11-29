"""Unit tests for `FoxhoundReader` in `goodfetch-foxhound-llamaindex`.

Executes real `FoxhoundReader(llama_index.core.readers.base.BaseReader)` and
real `llama_index.core.schema.Document` inside `adapters/foxhound/llamaindex`'s
isolated uv environment (`tests/_runner.py`) against the Scripted engine
(`sdk-python/crawl/loader-lazy.json`):
- `FoxhoundReader` subclasses real `BaseReader` and yields real `Document`;
- 2-record laziness (`$/cancel` sent immediately after 2 Documents);
- authoritative provenance keys (`run_id`, `dataset`, `number`, `url`,
  `request_id`, `committed_at`) cannot be clobbered by `metadata_fields`;
- `aiter_data` / `alazy_load_data` offload sync clients via
  `anyio.to_thread.run_sync` (asyncio and trio) and detect async via
  `open_crawl_run`.
"""

from __future__ import annotations

import json
import os
import subprocess
import sys
from pathlib import Path
from typing import Any

import pytest

PACKAGE_DIR = Path(__file__).resolve().parents[1]
RUNNER_PATH = Path(__file__).resolve().parent / "_runner.py"


def _run_llamaindex(
    command: str,
    payload: dict[str, Any] | None = None,
) -> dict[str, Any]:
    env_python = (
        PACKAGE_DIR
        / ".venv"
        / ("Scripts" if sys.platform == "win32" else "bin")
        / ("python.exe" if sys.platform == "win32" else "python")
    )
    cmd = (
        [str(env_python), str(RUNNER_PATH), command]
        if env_python.is_file()
        else [
            "uv",
            "run",
            "--frozen",
            "--offline",
            "--directory",
            str(PACKAGE_DIR),
            "python",
            str(RUNNER_PATH),
            command,
        ]
    )
    env = dict(os.environ)
    env.pop("VIRTUAL_ENV", None)
    completed = subprocess.run(
        cmd,
        input=json.dumps(payload or {}),
        capture_output=True,
        text=True,
        timeout=90,
        env=env,
        check=False,
    )
    assert completed.returncode == 0, (
        f"llamaindex runner `{command}` failed (exit {completed.returncode}):\n"
        f"stdout:\n{completed.stdout}\nstderr:\n{completed.stderr}"
    )
    lines = [line for line in completed.stdout.splitlines() if line.strip()]
    assert lines, f"llamaindex runner `{command}` returned empty stdout"
    result: dict[str, Any] = json.loads(lines[-1])
    assert result["ok"] is True
    return result


@pytest.mark.covers("adapter:llamaindex", "story:11-1138")
def test_sync_reader_subclasses_base_reader_and_protects_provenance() -> None:
    """Sync `lazy_load_data` yields Documents, cancels after 2, keeps provenance."""
    _run_llamaindex("unit-lazy-sync")


@pytest.mark.covers("adapter:llamaindex", "story:11-1138")
@pytest.mark.parametrize("backend", ["asyncio", "trio"])
def test_async_reader_cancels_after_two_records_on_scripted_engine(
    backend: str,
) -> None:
    """Async `aiter_data` cancels after 2 Documents on both asyncio and trio."""
    _run_llamaindex("unit-lazy-async", {"backend": backend})


@pytest.mark.covers("adapter:llamaindex", "story:11-1138")
@pytest.mark.parametrize("backend", ["asyncio", "trio"])
def test_aiter_data_offloads_sync_client_and_detects_async(backend: str) -> None:
    """`aiter_data` offloads sync clients and detects async via `open_crawl_run`."""
    _run_llamaindex("unit-offload", {"backend": backend})

"""Unit tests for `FoxhoundReader` in `goodfetch-foxhound-llamaindex`.

Executes real `FoxhoundReader(llama_index.core.readers.base.BaseReader)` and
real `llama_index.core.schema.Document` inside `adapters/foxhound/llamaindex`'s
isolated uv environment (`tests/_runner.py`) against the Scripted engine
(`sdk-python/crawl/loader-*.json`):
- finite reads stop at the committed Record, while live reads skip the probe;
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
from pathlib import Path
from typing import Any

import pytest

PACKAGE_DIR = Path(__file__).resolve().parents[1]
RUNNER_PATH = Path(__file__).resolve().parent / "_runner.py"

pytestmark = pytest.mark.xdist_group("llamaindex-unit")


def _run_llamaindex(
    command: str,
    payload: dict[str, Any] | None = None,
) -> dict[str, Any]:
    # Always invoke via `uv run --frozen --offline` so parallel pytest-xdist
    # workers synchronize on uv's `.venv` lock instead of racing on a partially
    # populated `.venv/bin/python`.
    cmd = [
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


@pytest.fixture(scope="module")
def _unit_batch_results() -> dict[str, dict[str, Any]]:
    """Run the isolated LlamaIndex unit cases in a single `uv run` process."""
    batch = _run_llamaindex("unit-batch")
    results: dict[str, dict[str, Any]] = batch["results"]
    return results


def _assert_batch_case(results: dict[str, dict[str, Any]], key: str) -> None:
    outcome = results[key]
    assert outcome["ok"] is True, (
        f"llamaindex case `{key}` failed: {outcome.get('error')}"
    )


@pytest.mark.covers("adapter:llamaindex", "story:11-1138")
def test_sync_reader_subclasses_base_reader_and_protects_provenance(
    _unit_batch_results: dict[str, dict[str, Any]],
) -> None:
    """Sync `lazy_load_data` yields Documents, cancels after 2, keeps provenance."""
    _assert_batch_case(_unit_batch_results, "unit-lazy-sync")


@pytest.mark.covers("adapter:llamaindex", "story:11-1138")
@pytest.mark.parametrize("backend", ["asyncio", "trio"])
def test_async_reader_cancels_after_two_records_on_scripted_engine(
    backend: str,
    _unit_batch_results: dict[str, dict[str, Any]],
) -> None:
    """Async `aiter_data` cancels after 2 Documents on both asyncio and trio."""
    _assert_batch_case(_unit_batch_results, f"unit-lazy-async:{backend}")


@pytest.mark.covers("adapter:llamaindex", "story:11-1138")
@pytest.mark.parametrize("backend", ["asyncio", "trio"])
def test_aiter_data_offloads_sync_client_and_detects_async(
    backend: str,
    _unit_batch_results: dict[str, dict[str, Any]],
) -> None:
    """`aiter_data` offloads sync clients and detects async via `open_crawl_run`."""
    _assert_batch_case(_unit_batch_results, f"unit-offload:{backend}")


@pytest.mark.covers("adapter:llamaindex", "story:11-1138")
@pytest.mark.parametrize("way", ["sync", "asyncio", "trio"])
@pytest.mark.parametrize("script", ["empty", "zero", "caught-up", "beyond", "follow"])
def test_reader_observes_the_committed_cursor_only_for_finite_reads(
    script: str, way: str, _unit_batch_results: dict[str, dict[str, Any]]
) -> None:
    """Only finite reads probe a page and stop at or beyond the last Record."""
    _assert_batch_case(_unit_batch_results, f"unit-read-{script}:{way}")


@pytest.mark.covers("adapter:llamaindex", "story:11-1138")
@pytest.mark.parametrize("backend", ["asyncio", "trio"])
def test_aload_offloads_a_finite_read_with_a_sync_client(
    backend: str, _unit_batch_results: dict[str, dict[str, Any]]
) -> None:
    """The offloaded read keeps the page's ceiling and resumes after its cursor."""
    _assert_batch_case(_unit_batch_results, f"unit-resume:{backend}")

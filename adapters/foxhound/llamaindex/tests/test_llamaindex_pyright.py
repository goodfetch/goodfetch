"""Strict venv-scoped `pyright` check for `goodfetch-foxhound-llamaindex` (BUG-08).

`adapters/foxhound/llamaindex/src` and `tests/_runner.py` are excluded from the
root workspace `pyproject.toml` because `llama-index-core` lives in its own
isolated `.venv`. This test verifies both against that `.venv` using the
package's strict `[tool.pyright]` config and fails closed if zero files are
checked.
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

pytestmark = pytest.mark.xdist_group("llamaindex-unit")


def _venv_python() -> Path:
    candidate = (
        PACKAGE_DIR / ".venv" / "Scripts" / "python.exe"
        if sys.platform == "win32"
        else PACKAGE_DIR / ".venv" / "bin" / "python"
    )
    if not candidate.exists():
        env = dict(os.environ)
        env.pop("VIRTUAL_ENV", None)
        subprocess.run(
            [
                "uv",
                "sync",
                "--frozen",
                "--offline",
                "--quiet",
                "--directory",
                str(PACKAGE_DIR),
            ],
            env=env,
            check=True,
            timeout=90,
        )
    return candidate


@pytest.mark.covers("adapter:llamaindex", "story:11-1138")
def test_llamaindex_strict_pyright_in_isolated_venv() -> None:
    """Strict `pyright` checks `src/` and `tests/_runner.py` inside `.venv`."""
    python_path = _venv_python()
    completed = subprocess.run(
        [
            sys.executable,
            "-m",
            "pyright",
            "--outputjson",
            "-p",
            str(PACKAGE_DIR / "pyproject.toml"),
            "--pythonpath",
            str(python_path),
        ],
        capture_output=True,
        text=True,
        timeout=90,
        check=False,
    )
    assert completed.stdout.strip(), (
        f"pyright emitted no JSON (exit {completed.returncode}):\n{completed.stderr}"
    )
    report: dict[str, Any] = json.loads(completed.stdout)
    summary: dict[str, Any] = report["summary"]
    assert int(summary["filesAnalyzed"]) >= 3, (
        f"expected >= 3 llamaindex files analyzed, got {summary}"
    )
    diagnostics = json.dumps(report["generalDiagnostics"], indent=2)
    assert completed.returncode == 0 and int(summary["errorCount"]) == 0, (
        f"llamaindex pyright errors:\n{diagnostics}"
    )
    assert int(summary["warningCount"]) == 0, (
        f"llamaindex pyright warnings:\n{diagnostics}"
    )

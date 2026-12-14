"""Strict venv-scoped `pyright` check for Airbyte's isolated CDK runtime (BUG-08).

`integrations/foxhound/airbyte/runtime/runner.py` is excluded from the root
workspace `pyproject.toml` because `airbyte-cdk` lives in its own isolated
`.venv`. This test verifies `runner.py` against that `.venv` using the
runtime's strict `[tool.pyright]` config and fails closed if zero files are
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

RUNTIME_DIR = Path(__file__).resolve().parents[2] / "runtime"

pytestmark = pytest.mark.xdist_group("airbyte-runtime")


def _venv_python() -> Path:
    candidate = (
        RUNTIME_DIR / ".venv" / "Scripts" / "python.exe"
        if sys.platform == "win32"
        else RUNTIME_DIR / ".venv" / "bin" / "python"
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
                str(RUNTIME_DIR),
            ],
            env=env,
            check=True,
            timeout=90,
        )
    return candidate


@pytest.mark.covers("story:11-1141")
def test_airbyte_runtime_strict_pyright_in_isolated_venv() -> None:
    """Strict `pyright` checks `runtime/runner.py` inside its isolated `.venv`."""
    python_path = _venv_python()
    completed = subprocess.run(
        [
            sys.executable,
            "-m",
            "pyright",
            "--outputjson",
            "-p",
            str(RUNTIME_DIR / "pyproject.toml"),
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
    assert int(summary["filesAnalyzed"]) >= 1, (
        f"expected >= 1 airbyte runtime file analyzed, got {summary}"
    )
    diagnostics = json.dumps(report["generalDiagnostics"], indent=2)
    assert completed.returncode == 0 and int(summary["errorCount"]) == 0, (
        f"airbyte runtime pyright errors:\n{diagnostics}"
    )
    assert int(summary["warningCount"]) == 0, (
        f"airbyte runtime pyright warnings:\n{diagnostics}"
    )

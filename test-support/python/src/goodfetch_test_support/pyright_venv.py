"""Shared strict `pyright` runner for isolated adapter/integration `.venv`s (BUG-08).

Packages whose third-party dependencies live outside the root `uv` workspace
(such as `adapters/foxhound/llamaindex` and `integrations/foxhound/airbyte/runtime`)
are checked against their own `.venv` interpreter using each environment's
strict `[tool.pyright]` configuration.
"""

from __future__ import annotations

import json
import os
import subprocess
import sys
from pathlib import Path
from typing import Any


def resolve_isolated_venv_python(package_dir: Path) -> Path:
    """Resolves `package_dir`'s isolated `.venv` Python interpreter safely.

    Always invokes `uv run --frozen --offline` so parallel `pytest-xdist`
    workers synchronize on `uv`'s `.venv` lock instead of racing on a
    partially populated `.venv/bin/python`.
    """
    env = dict(os.environ)
    env.pop("VIRTUAL_ENV", None)
    completed = subprocess.run(
        [
            "uv",
            "run",
            "--frozen",
            "--offline",
            "--quiet",
            "--directory",
            str(package_dir),
            "python",
            "-c",
            "import sys; print(sys.executable)",
        ],
        env=env,
        capture_output=True,
        text=True,
        check=True,
        timeout=90,
    )
    lines = [line.strip() for line in completed.stdout.splitlines() if line.strip()]
    assert lines, (
        f"uv run returned no interpreter path for {package_dir}:\n{completed.stderr}"
    )
    resolved = Path(lines[-1])
    assert resolved.exists(), (
        f"resolved venv interpreter for {package_dir} does not exist: {resolved}"
    )
    return resolved


def assert_venv_pyright_clean(
    package_dir: Path,
    *,
    min_files: int,
    label: str,
) -> None:
    """Runs strict `pyright` for `package_dir` using its isolated `.venv`."""
    python_path = resolve_isolated_venv_python(package_dir)
    completed = subprocess.run(
        [
            sys.executable,
            "-m",
            "pyright",
            "--outputjson",
            "-p",
            str(package_dir / "pyproject.toml"),
            "--pythonpath",
            str(python_path),
        ],
        capture_output=True,
        text=True,
        timeout=90,
        check=False,
    )
    assert completed.stdout.strip(), (
        f"{label} pyright emitted no JSON (exit {completed.returncode}):\n"
        f"{completed.stderr}"
    )
    report: dict[str, Any] = json.loads(completed.stdout)
    summary: dict[str, Any] = report["summary"]
    assert int(summary["filesAnalyzed"]) >= min_files, (
        f"expected >= {min_files} {label} files analyzed, got {summary}"
    )
    diagnostics = json.dumps(report["generalDiagnostics"], indent=2)
    assert completed.returncode == 0 and int(summary["errorCount"]) == 0, (
        f"{label} pyright errors:\n{diagnostics}"
    )
    assert int(summary["warningCount"]) == 0, (
        f"{label} pyright warnings:\n{diagnostics}"
    )

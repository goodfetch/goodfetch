"""Verify every Python SDK package's [tool.mutmut] configuration (ADR 0072, ADR 0099).

Each package must mutate its hand-written runtime and skip every generated
module so weekly mutation runs (`just mutants-sdks python`) never waste cycles
on `xtask codegen` output.
"""

from __future__ import annotations

import json
import subprocess
import sys
import tomllib
from pathlib import Path
from typing import cast

import pytest
from goodfetch_test_support import WORKSPACE

PYTHON_SDKS_ROOT = WORKSPACE / "sdks" / "python"
EXPECTED_PACKAGES = ("collie", "collie-client", "foxhound")

_INSPECT_MUTMUT_SCRIPT = """
import json
from mutmut.configuration import config

cfg = config()
all_files = sorted(path for root in cfg.source_paths for path in root.rglob("*.py"))
print(json.dumps({
    "source_paths": [str(p) for p in cfg.source_paths],
    "do_not_mutate": list(cfg.do_not_mutate),
    "test_selection": list(cfg.pytest_add_cli_args_test_selection),
    "mutated": [str(p) for p in all_files if cfg.should_mutate(p)],
    "skipped": [str(p) for p in all_files if not cfg.should_mutate(p)],
}))
"""


def _python_sdk_packages() -> list[Path]:
    return sorted(
        path.parent
        for path in PYTHON_SDKS_ROOT.glob("*/pyproject.toml")
        if path.parent.is_dir()
    )


def test_python_sdk_package_inventory_matches_expected() -> None:
    """Every Python SDK package in `sdks/python/` is covered by this suite."""
    names = tuple(pkg.name for pkg in _python_sdk_packages())
    assert names == EXPECTED_PACKAGES


@pytest.mark.parametrize("package_name", EXPECTED_PACKAGES, ids=EXPECTED_PACKAGES)
def test_python_sdk_package_declares_mutmut_config(package_name: str) -> None:
    """Each Python SDK package declares a [tool.mutmut] table rooted at src."""
    package_dir = PYTHON_SDKS_ROOT / package_name
    manifest = tomllib.loads(
        (package_dir / "pyproject.toml").read_text(encoding="utf-8")
    )
    raw_tool: object = manifest.get("tool")
    assert isinstance(raw_tool, dict), f"{package_name}/pyproject.toml missing [tool]"
    tool = cast("dict[str, object]", raw_tool)
    raw_mutmut = tool.get("mutmut")
    assert isinstance(raw_mutmut, dict), (
        f"{package_name}/pyproject.toml missing [tool.mutmut]"
    )
    mutmut_table = cast("dict[str, object]", raw_mutmut)
    assert mutmut_table.get("source_paths") == ["src"]


@pytest.mark.parametrize("package_name", EXPECTED_PACKAGES, ids=EXPECTED_PACKAGES)
def test_mutmut_includes_hand_written_runtime_and_skips_generated(
    package_name: str,
) -> None:
    """Mutmut selects hand-written runtime modules and skips generated/ modules."""
    package_dir = PYTHON_SDKS_ROOT / package_name
    completed = subprocess.run(
        [sys.executable, "-c", _INSPECT_MUTMUT_SCRIPT],
        cwd=package_dir,
        check=True,
        capture_output=True,
        text=True,
    )
    report: dict[str, list[str]] = json.loads(completed.stdout)

    mutated = [Path(p) for p in report["mutated"]]
    skipped = [Path(p) for p in report["skipped"]]

    assert mutated, (
        f"{package_name} has no hand-written runtime files selected by mutmut"
    )
    assert not [path for path in mutated if "generated" in path.parts], (
        f"{package_name} mutmut config leaked generated files: "
        f"{[str(path) for path in mutated if 'generated' in path.parts]}"
    )

    generated_files = sorted(package_dir.glob("src/*/generated/**/*.py"))
    if generated_files:
        assert len(skipped) == len(generated_files), (
            f"{package_name} expected {len(generated_files)} generated files skipped, "
            f"got {len(skipped)}"
        )
        assert all("generated" in path.parts for path in skipped)

    expected_suites = {
        suite
        for suite in ("tests/unit", "tests/integration")
        if (package_dir / suite).is_dir()
    }
    missing_suites = sorted(expected_suites - set(report["test_selection"]))
    assert expected_suites <= set(report["test_selection"]), (
        f"{package_name} [tool.mutmut].pytest_add_cli_args_test_selection "
        f"is missing existing suites: {missing_suites}"
    )

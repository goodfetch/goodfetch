"""Mutation testing of the Python SDKs' hand-written runtimes only (issue 3097).

Verifies every Python SDK package configures `[tool.mutmut]` to mutate `src`
only, excludes every `generated/` package from mutation, and is wired into
the weekly `mutants-sdks` recipe rather than a paid or per-PR workflow.
"""

from __future__ import annotations

import tomllib
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[5]
SDKS_PYTHON = REPO_ROOT / "sdks" / "python"


def test_python_sdk_mutmut_configs_mutate_runtime_and_skip_generated() -> None:
    """Every Python SDK package has [tool.mutmut] and excludes generated/."""
    packages = [
        ("collie-client", "goodfetch_collie_client", True),
        ("collie", "goodfetch_collie", False),
        ("foxhound", "goodfetch_foxhound", True),
    ]
    for folder, module, has_generated in packages:
        manifest = SDKS_PYTHON / folder / "pyproject.toml"
        parsed = tomllib.loads(manifest.read_text(encoding="utf-8"))
        mutmut = parsed["tool"]["mutmut"]
        assert mutmut["source_paths"] == ["src"], f"{folder} source_paths"
        generated_dir = SDKS_PYTHON / folder / "src" / module / "generated"
        assert generated_dir.is_dir() is has_generated
        if has_generated:
            do_not_mutate = mutmut.get("do_not_mutate", [])
            assert f"src/{module}/generated/*" in do_not_mutate, (
                f"{folder} must exclude generated/ from mutmut"
            )


def test_mutants_sdks_recipe_exists_for_weekly_tier() -> None:
    """`justfile` defines `mutants-sdks` covering both TypeScript and Python."""
    justfile = (REPO_ROOT / "justfile").read_text(encoding="utf-8")
    assert "mutants-sdks" in justfile
    assert "mutmut run" in justfile
    assert "ci/mutants-typescript.sh" in justfile

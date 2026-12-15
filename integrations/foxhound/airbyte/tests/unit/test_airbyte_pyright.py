"""Strict venv-scoped `pyright` check for Airbyte's isolated CDK runtime (BUG-08)."""

from __future__ import annotations

import pytest
from goodfetch_test_support import WORKSPACE
from goodfetch_test_support.pyright_venv import assert_venv_pyright_clean

RUNTIME_DIR = WORKSPACE / "integrations/foxhound/airbyte/runtime"

pytestmark = pytest.mark.xdist_group("airbyte-runtime")


@pytest.mark.covers("story:11-1141")
def test_airbyte_runtime_strict_pyright_in_isolated_venv() -> None:
    """Strict `pyright` checks `runtime/runner.py` inside its isolated `.venv`."""
    assert_venv_pyright_clean(RUNTIME_DIR, min_files=1, label="airbyte runtime")

"""Strict venv-scoped `pyright` check for `goodfetch-foxhound-llamaindex` (BUG-08)."""

from __future__ import annotations

import pytest
from goodfetch_test_support import WORKSPACE
from goodfetch_test_support.pyright_venv import assert_venv_pyright_clean

PACKAGE_DIR = WORKSPACE / "adapters/foxhound/llamaindex"

pytestmark = pytest.mark.xdist_group("llamaindex-unit")


@pytest.mark.covers("adapter:llamaindex", "story:11-1138")
def test_llamaindex_strict_pyright_in_isolated_venv() -> None:
    """Strict `pyright` checks `src/` and `tests/_runner.py` inside `.venv`."""
    assert_venv_pyright_clean(PACKAGE_DIR, min_files=3, label="llamaindex")

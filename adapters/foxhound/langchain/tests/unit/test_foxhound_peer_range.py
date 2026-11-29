"""Unit peer-range checks for `goodfetch-foxhound-langchain` (ADR 0070; #1522).

Covers: story:11-1137
"""

from __future__ import annotations

import importlib.metadata
import tomllib
from pathlib import Path

import pytest

ADAPTER_DIR = Path(__file__).resolve().parents[2]


@pytest.mark.covers("adapter:langchain", "story:11-1137")
def test_python_foxhound_langchain_peer_range_is_consistent() -> None:
    """`pyproject.toml`, README, and installed `langchain-core` match peer range."""
    pyproject_text = (ADAPTER_DIR / "pyproject.toml").read_text(encoding="utf-8")
    pyproject = tomllib.loads(pyproject_text)
    deps: list[str] = pyproject["project"]["dependencies"]
    langchain_deps = [dep for dep in deps if dep.startswith("langchain-core")]
    assert langchain_deps == ["langchain-core>=1.0.0,<2"]

    readme = (ADAPTER_DIR / "README.md").read_text(encoding="utf-8")
    assert "langchain-core>=1.0.0,<2" in readme

    installed = importlib.metadata.version("langchain-core")
    assert installed.startswith("1.")

"""Unit tests for `goodfetch_mcp_conformance.runner`."""

from __future__ import annotations

from pathlib import Path

from goodfetch_mcp_conformance.runner import clean_collie_env


def test_clean_collie_env_preserves_browsers_path() -> None:
    """Keep non-empty GOODFETCH_BROWSERS_PATH while stripping other GOODFETCH_* vars."""
    home = Path("/tmp/isolated-home")
    env = clean_collie_env(
        home,
        source_env={
            "PATH": "/usr/bin",
            "GOODFETCH_BROWSERS_PATH": "/tmp/goodfetch-browsers-cache",
            "GOODFETCH_LAZYFS": "/tmp/lazyfs",
            "GOODFETCH_HOME": "/tmp/inherited-home",
            "GOODFETCH_TEST_SUITE": "release",
        },
    )

    assert env == {
        "PATH": "/usr/bin",
        "GOODFETCH_BROWSERS_PATH": "/tmp/goodfetch-browsers-cache",
        "GOODFETCH_HOME": str(home),
    }


def test_clean_collie_env_strips_empty_browsers_path() -> None:
    """Omit GOODFETCH_BROWSERS_PATH when empty or absent in the source environment."""
    home = Path("/tmp/isolated-home")
    empty_env = clean_collie_env(
        home,
        source_env={
            "PATH": "/usr/bin",
            "GOODFETCH_BROWSERS_PATH": "",
            "GOODFETCH_LAZYFS": "/tmp/lazyfs",
        },
    )
    assert empty_env == {
        "PATH": "/usr/bin",
        "GOODFETCH_HOME": str(home),
    }

    missing_env = clean_collie_env(home, source_env={"PATH": "/usr/bin"})
    assert missing_env == {
        "PATH": "/usr/bin",
        "GOODFETCH_HOME": str(home),
    }

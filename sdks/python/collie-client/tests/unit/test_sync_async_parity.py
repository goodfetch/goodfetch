"""AST parity checks across hand-written async and sync twin classes (CH-23)."""

from __future__ import annotations

from goodfetch_test_support import WORKSPACE
from goodfetch_test_support.sync_async_parity import (
    assert_docstring_stubs_exact,
    assert_no_duplicated_non_async_bodies,
    assert_twin_signature_parity,
    assert_twin_surface_parity,
)

PACKAGE_SRC = WORKSPACE / "sdks/python/collie-client/src/goodfetch_collie_client"

# Idiomatic Python asymmetry (AsyncSequence.aclose for contextlib.aclosing) and
# HandleHost.loop (retained as an internal compatibility property while P6a/C1b
# own `run.py`/`crawl_run.py` and P8b owns `sdks/python/manifest.toml`).
ALLOWED_ASYNC_ONLY: frozenset[tuple[str, str]] = frozenset(
    {
        ("AsyncSequence", "aclose"),
    }
)
ALLOWED_SYNC_ONLY: frozenset[tuple[str, str]] = frozenset(
    {
        ("HandleHost", "loop"),
    }
)

# `keys()`, `expect_request()`, and `expect_event()` call `warn_entry` /
# `warn_experimental` directly before delegating so ADR 0030 warning
# attribution (`markers._CALLER = 4`) points at the user's call site.
ALLOWED_SHARED_NON_ASYNC_BODIES: frozenset[tuple[str, str]] = frozenset(
    {
        ("AsyncKeyValueStore", "keys"),
        ("AsyncPageWaiters", "expect_event"),
        ("AsyncPageWaiters", "expect_request"),
    }
)

# Exact deferred sync docstring stubs in P6a-owned files (`raw_call.py`, `run.py`).
DEFERRED_P6A_DOCSTRING_STUBS: frozenset[tuple[str, str, str]] = frozenset(
    {
        ("raw_call.py", "Handle", "call"),
        ("run.py", "Run", "close"),
        ("run.py", "Run", "explain_settings"),
        ("run.py", "Run", "progress"),
    }
)


def test_async_and_sync_twins_have_identical_public_surface() -> None:
    """Every twin pair exposes identical public names and descriptor decorators."""
    assert_twin_surface_parity(
        PACKAGE_SRC,
        allowed_async_only=ALLOWED_ASYNC_ONLY,
        allowed_sync_only=ALLOWED_SYNC_ONLY,
    )


def test_async_and_sync_twins_have_identical_parameter_signatures() -> None:
    """Every shared twin preserves layout, defaults, and normalized annotations."""
    assert_twin_signature_parity(PACKAGE_SRC)


def test_non_async_twin_methods_do_not_duplicate_multiline_bodies() -> None:
    """Identical multiline non-async bodies belong in shared `_*_core.py` modules."""
    assert_no_duplicated_non_async_bodies(
        PACKAGE_SRC,
        allowed_shared_non_async_bodies=ALLOWED_SHARED_NON_ASYNC_BODIES,
    )


def test_sync_twin_docstrings_have_no_untracked_abbreviated_stubs() -> None:
    """Sync twin docstrings match the exact deferred P6a stub set."""
    assert_docstring_stubs_exact(
        PACKAGE_SRC,
        deferred_docstring_stubs=DEFERRED_P6A_DOCSTRING_STUBS,
    )

"""AST parity checks for async/sync twins in `goodfetch_collie` (CH-23)."""

from __future__ import annotations

from goodfetch_test_support import WORKSPACE
from goodfetch_test_support.sync_async_parity import (
    assert_docstring_stubs_exact,
    assert_no_duplicated_non_async_bodies,
    assert_twin_signature_parity,
    assert_twin_surface_parity,
)

PACKAGE_SRC = WORKSPACE / "sdks/python/collie/src/goodfetch_collie"

# Async `connect`/`start` return dual-use awaitable/async-context-manager
# builders (`Connecting` / `StartingTestEngine`) while sync twins return the
# live handle directly.
ALLOWED_RETURN_ANNOTATION_PAIRS: frozenset[tuple[str, str]] = frozenset(
    {
        ("Collie", "connect"),
        ("TestEngine", "start"),
    }
)

# Exact deferred sync docstring stubs in P6a-owned files (`collie.py`, `testing.py`).
DEFERRED_P6A_DOCSTRING_STUBS: frozenset[tuple[str, str, str]] = frozenset(
    {
        ("collie.py", "Collie", "call"),
        ("collie.py", "Collie", "connect"),
        ("collie.py", "Collie", "explain_settings"),
        ("collie.py", "Collie", "identities"),
        ("collie.py", "Collie", "open_run"),
        ("collie.py", "Collie", "schedules"),
        ("collie.py", "Collie", "start"),
        ("collie.py", "Collie", "start_catalog_run"),
        ("collie.py", "Collie", "start_recipe"),
        ("testing.py", "TestEngine", "start"),
    }
)


def test_collie_async_and_sync_twins_have_identical_public_surface() -> None:
    """Every twin pair exposes identical public names and descriptor decorators."""
    assert_twin_surface_parity(PACKAGE_SRC)


def test_collie_async_and_sync_twins_have_identical_parameter_signatures() -> None:
    """Every shared twin preserves layout, defaults, and normalized annotations."""
    assert_twin_signature_parity(
        PACKAGE_SRC,
        allowed_return_annotation_pairs=ALLOWED_RETURN_ANNOTATION_PAIRS,
    )


def test_collie_non_async_twin_methods_do_not_duplicate_multiline_bodies() -> None:
    """Identical multiline non-async bodies belong in shared `_*_core.py` modules."""
    assert_no_duplicated_non_async_bodies(PACKAGE_SRC)


def test_collie_sync_twin_docstrings_have_no_untracked_abbreviated_stubs() -> None:
    """Sync twin docstrings match the exact deferred P6a stub set."""
    assert_docstring_stubs_exact(
        PACKAGE_SRC,
        deferred_docstring_stubs=DEFERRED_P6A_DOCSTRING_STUBS,
    )

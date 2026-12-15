"""Unit tests proving `sync_async_parity` catches every synthetic drift class."""

from __future__ import annotations

from typing import TYPE_CHECKING

import pytest
from goodfetch_test_support.sync_async_parity import (
    assert_docstring_stubs_exact,
    assert_no_duplicated_non_async_bodies,
    assert_twin_signature_parity,
    assert_twin_surface_parity,
)

if TYPE_CHECKING:
    from pathlib import Path


def _write_module(tmp_path: Path, source: str) -> Path:
    (tmp_path / "sample.py").write_text(source, encoding="utf-8")
    return tmp_path


def test_catches_property_vs_method_drift(tmp_path: Path) -> None:
    """Turning a `@property` into a plain method on one twin fails surface parity."""
    pkg = _write_module(
        tmp_path,
        """
class AsyncWidget:
    @property
    def label(self) -> str:
        return "a"

class Widget:
    def label(self) -> str:
        return "a"
""",
    )
    with pytest.raises(AssertionError, match="decorator drift"):
        assert_twin_surface_parity(pkg)


def test_catches_default_value_drift(tmp_path: Path) -> None:
    """Changing a default argument value on one twin fails signature parity."""
    pkg = _write_module(
        tmp_path,
        """
class AsyncWidget:
    async def fetch(self, retries: int = 3) -> str:
        return ""

class Widget:
    def fetch(self, retries: int = 5) -> str:
        return ""
""",
    )
    with pytest.raises(AssertionError, match="signature/annotation drift"):
        assert_twin_signature_parity(pkg)


def test_catches_parameter_and_return_annotation_drift(tmp_path: Path) -> None:
    """Changing a parameter or return type annotation fails signature parity."""
    pkg = _write_module(
        tmp_path,
        """
class AsyncWidget:
    async def fetch(self, name: str) -> int:
        return 1

class Widget:
    def fetch(self, name: str | None) -> int:
        return 1
""",
    )
    with pytest.raises(AssertionError, match="signature/annotation drift"):
        assert_twin_signature_parity(pkg)

    pkg_ret = _write_module(
        tmp_path,
        """
class AsyncWidget:
    async def fetch(self, name: str) -> int:
        return 1

class Widget:
    def fetch(self, name: str) -> str:
        return "1"
""",
    )
    with pytest.raises(AssertionError, match="return annotation drift"):
        assert_twin_signature_parity(pkg_ret)


def test_catches_case_insensitive_and_parenthesized_docstring_stubs(
    tmp_path: Path,
) -> None:
    """Stub matcher catches case-insensitive `Async...()` stubs and stale entries."""
    pkg = _write_module(
        tmp_path,
        '''
class AsyncWidget:
    async def open(self) -> None:
        """Opens the widget."""

class Widget:
    def open(self) -> None:
        """Opens the widget, As `AsyncWidget.open()` does."""
''',
    )
    with pytest.raises(AssertionError, match="unexpected"):
        assert_docstring_stubs_exact(pkg)

    assert_docstring_stubs_exact(
        pkg,
        deferred_docstring_stubs=frozenset({("sample.py", "Widget", "open")}),
    )

    with pytest.raises(AssertionError, match="stale"):
        assert_docstring_stubs_exact(
            pkg,
            deferred_docstring_stubs=frozenset(
                {
                    ("sample.py", "Widget", "open"),
                    ("sample.py", "Widget", "stale_entry"),
                }
            ),
        )


def test_catches_duplicated_multiline_non_async_bodies(tmp_path: Path) -> None:
    """Duplicated multiline non-async twin bodies fail unless explicitly allowlisted."""
    pkg = _write_module(
        tmp_path,
        """
class AsyncWidget:
    def normalize(self, text: str) -> str:
        cleaned = text.strip()
        return cleaned.lower()

class Widget:
    def normalize(self, text: str) -> str:
        cleaned = text.strip()
        return cleaned.lower()
""",
    )
    with pytest.raises(AssertionError, match="Identical multiline"):
        assert_no_duplicated_non_async_bodies(pkg)

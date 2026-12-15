"""Bound a finite Dataset read without changing the live stream's behavior."""

from __future__ import annotations

from typing import TYPE_CHECKING, TypeVar

if TYPE_CHECKING:
    from collections.abc import Callable, Mapping

    from pydantic import JsonValue

_Reply = TypeVar("_Reply")


def committed_page(
    call: Callable[[str, Mapping[str, JsonValue]], _Reply], run_id: str, dataset: str
) -> _Reply:
    """Request the committed ceiling once, preserving a sync or async caller."""
    return call(
        "dataset.page",
        {"run_id": run_id, "dataset": dataset, "columns": [], "limit": 1},
    )


def record_number(value: object) -> int | None:
    """Read an integer cursor without treating a JSON boolean as 0 or 1."""
    return value if isinstance(value, int) and not isinstance(value, bool) else None


def page_through(page: JsonValue) -> int | None:
    """Read the last committed Record number from a raw Dataset page."""
    return record_number(page.get("through")) if isinstance(page, dict) else None


def records_exhausted(after: int | None, through: int | None) -> bool:
    """An empty Dataset or a caught-up cursor needs no stream."""
    return through is not None and (
        through == 0 or (after is not None and after >= through)
    )

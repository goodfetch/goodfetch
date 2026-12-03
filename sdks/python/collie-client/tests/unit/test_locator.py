"""Unit tests for locator constructors, combinators, and `all()` (ADR 0085)."""

from __future__ import annotations

import re
from typing import TYPE_CHECKING, Generic, TypeVar, cast

import pytest
from goodfetch_collie_client.generated import models
from goodfetch_collie_client.generated.handles import (
    AsyncLocator,
    AsyncPage,
    AsyncSession,
    Locator,
    Page,
    Session,
)
from goodfetch_collie_client.raw_call import carried_id

if TYPE_CHECKING:
    from goodfetch_collie_client.handle import AsyncHandleHost, HandleHost
    from pydantic import BaseModel

_Id = TypeVar("_Id")
_ChildId = TypeVar("_ChildId")


class _FakeAsyncHost(Generic[_Id]):
    def __init__(
        self, value_id: _Id, calls: list[tuple[str, object]], count: int = 0
    ) -> None:
        self.id = value_id
        self._calls = calls
        self._count = count

    def child(self, child_id: _ChildId) -> _FakeAsyncHost[_ChildId]:
        return _FakeAsyncHost(child_id, self._calls, self._count)

    async def call(
        self, operation: str, params: BaseModel, *, timeout_setting: str | None = None
    ) -> object:
        del timeout_setting
        self._calls.append((operation, params))
        if operation == "locator.count":
            return {"count": self._count}
        return {}


class _FakeSyncHost(Generic[_Id]):
    def __init__(
        self, value_id: _Id, calls: list[tuple[str, object]], count: int = 0
    ) -> None:
        self.id = value_id
        self._calls = calls
        self._count = count

    def child(self, child_id: _ChildId) -> _FakeSyncHost[_ChildId]:
        return _FakeSyncHost(child_id, self._calls, self._count)

    def call(
        self, operation: str, params: BaseModel, *, timeout_setting: str | None = None
    ) -> object:
        del timeout_setting
        self._calls.append((operation, params))
        if operation == "locator.count":
            return {"count": self._count}
        return {}


def _async_page(calls: list[tuple[str, object]], count: int = 0) -> AsyncPage:
    session = AsyncSession(
        cast(
            "AsyncHandleHost[models.SessionId]",
            _FakeAsyncHost(models.SessionId("sess-1"), calls, count),
        )
    )
    return AsyncPage(
        cast(
            "AsyncHandleHost[models.PageId]",
            _FakeAsyncHost(models.PageId("page-1"), calls, count),
        ),
        session,
    )


def _sync_page(calls: list[tuple[str, object]], count: int = 0) -> Page:
    session = Session(
        cast(
            "HandleHost[models.SessionId]",
            _FakeSyncHost(models.SessionId("sess-1"), calls, count),
        )
    )
    return Page(
        cast(
            "HandleHost[models.PageId]",
            _FakeSyncHost(models.PageId("page-1"), calls, count),
        ),
        session,
    )


def _dump(locator: AsyncLocator | Locator) -> dict[str, object]:
    wire = carried_id(locator)
    assert isinstance(wire, models.Locator)
    return wire.model_dump(mode="json", exclude_none=True)


def test_async_and_sync_semantic_constructors_and_regex_flags() -> None:
    """Semantic constructors produce canonical wire payloads and map re.I/M/S."""
    page = _sync_page([])

    role_loc = page.get_by_role(
        "button",
        name=re.compile("save", re.IGNORECASE | re.MULTILINE | re.DOTALL),
        exact=True,
        checked=False,
        disabled=False,
        expanded=True,
        include_hidden=True,
        level=2,
        pressed=False,
        selected=True,
    )
    assert _dump(role_loc) == {
        "page_id": "page-1",
        "selector": "",
        "by": {
            "kind": "role",
            "role": "button",
            "name": {"pattern": "save", "flags": "ims"},
            "exact": True,
            "checked": False,
            "disabled": False,
            "expanded": True,
            "include_hidden": True,
            "level": 2,
            "pressed": False,
            "selected": True,
        },
    }

    assert _dump(page.get_by_role(models.AriaRole.link)) == {
        "page_id": "page-1",
        "selector": "",
        "by": {"kind": "role", "role": "link"},
    }
    assert _dump(page.get_by_text("Hello", exact=True)) == {
        "page_id": "page-1",
        "selector": "",
        "by": {"kind": "text", "text": "Hello", "exact": True},
    }
    assert _dump(page.get_by_label(re.compile("email"))) == {
        "page_id": "page-1",
        "selector": "",
        "by": {"kind": "label", "text": {"pattern": "email"}},
    }
    assert _dump(page.get_by_placeholder("Search")) == {
        "page_id": "page-1",
        "selector": "",
        "by": {"kind": "placeholder", "text": "Search"},
    }
    assert _dump(page.get_by_alt_text("Logo", exact=False)) == {
        "page_id": "page-1",
        "selector": "",
        "by": {"kind": "alt_text", "text": "Logo", "exact": False},
    }
    assert _dump(page.get_by_title("Close")) == {
        "page_id": "page-1",
        "selector": "",
        "by": {"kind": "title", "text": "Close"},
    }
    assert _dump(page.get_by_test_id("submit-btn")) == {
        "page_id": "page-1",
        "selector": "",
        "by": {"kind": "test_id", "test_id": "submit-btn"},
    }
    assert _dump(page.get_by_text(re.compile("save # button", re.VERBOSE))) == {
        "page_id": "page-1",
        "selector": "",
        "by": {
            "kind": "text",
            "text": {"pattern": "save # button", "flags": "x"},
        },
    }
    assert _dump(page.get_by_text(re.compile(r"\w+", re.ASCII))) == {
        "page_id": "page-1",
        "selector": "",
        "by": {
            "kind": "text",
            "text": {"pattern": r"\w+", "flags": "a"},
        },
    }


def test_sync_combinators_chain_without_mutating_base() -> None:
    """Chained constructors and combinators build steps without mutating base."""
    page = _sync_page([])
    base = page.locator("ul")
    composed = (
        base.locator("li")
        .get_by_role("link", name="Details")
        .get_by_text("Open")
        .get_by_label("Row")
        .get_by_placeholder("Filter")
        .get_by_alt_text("Icon")
        .get_by_title("Info")
        .get_by_test_id(re.compile("^row-"))
        .filter(
            has_text="Active",
            has_not_text=re.compile("archived", re.IGNORECASE),
            has=page.locator(".badge"),
            has_not=page.get_by_test_id("disabled"),
            visible=True,
        )
        .and_(page.locator(".selected"))
        .or_(page.get_by_role("button", name="Fallback"))
        .first.last.nth(-1)
    )

    assert _dump(base) == {"page_id": "page-1", "selector": "ul"}
    assert _dump(composed) == {
        "page_id": "page-1",
        "selector": "ul",
        "steps": [
            {"kind": "locator", "locator": {"selector": "li"}},
            {
                "kind": "locator",
                "locator": {"by": {"kind": "role", "role": "link", "name": "Details"}},
            },
            {"kind": "locator", "locator": {"by": {"kind": "text", "text": "Open"}}},
            {"kind": "locator", "locator": {"by": {"kind": "label", "text": "Row"}}},
            {
                "kind": "locator",
                "locator": {"by": {"kind": "placeholder", "text": "Filter"}},
            },
            {
                "kind": "locator",
                "locator": {"by": {"kind": "alt_text", "text": "Icon"}},
            },
            {"kind": "locator", "locator": {"by": {"kind": "title", "text": "Info"}}},
            {
                "kind": "locator",
                "locator": {"by": {"kind": "test_id", "test_id": {"pattern": "^row-"}}},
            },
            {
                "kind": "filter",
                "has_text": "Active",
                "has_not_text": {"pattern": "archived", "flags": "i"},
                "has": {"selector": ".badge"},
                "has_not": {"by": {"kind": "test_id", "test_id": "disabled"}},
                "visible": True,
            },
            {"kind": "and", "locator": {"selector": ".selected"}},
            {
                "kind": "or",
                "locator": {
                    "by": {"kind": "role", "role": "button", "name": "Fallback"}
                },
            },
            {"kind": "first"},
            {"kind": "last"},
            {"kind": "nth", "index": -1},
        ],
    }


def test_sync_all_calls_count_once_and_returns_nth_locators() -> None:
    """Sync `all()` calls `locator.count` once and returns `nth(0..n-1)`."""
    calls: list[tuple[str, object]] = []
    page = _sync_page(calls, count=2)
    items = page.locator("li").all()

    assert [op for op, _ in calls] == ["locator.count"]
    assert [_dump(loc) for loc in items] == [
        {"page_id": "page-1", "selector": "li", "steps": [{"kind": "nth", "index": 0}]},
        {"page_id": "page-1", "selector": "li", "steps": [{"kind": "nth", "index": 1}]},
    ]


@pytest.mark.anyio
async def test_async_all_and_combinators() -> None:
    """Async `all()` calls `locator.count` once and composes identically to sync."""
    calls: list[tuple[str, object]] = []
    page = _async_page(calls, count=2)
    filtered = (
        page.get_by_role("listitem").filter(visible=True).and_(page.locator(".live"))
    )
    items = await filtered.all()

    assert [op for op, _ in calls] == ["locator.count"]
    assert [_dump(loc) for loc in items] == [
        {
            "page_id": "page-1",
            "selector": "",
            "by": {"kind": "role", "role": "listitem"},
            "steps": [
                {"kind": "filter", "visible": True},
                {"kind": "and", "locator": {"selector": ".live"}},
                {"kind": "nth", "index": 0},
            ],
        },
        {
            "page_id": "page-1",
            "selector": "",
            "by": {"kind": "role", "role": "listitem"},
            "steps": [
                {"kind": "filter", "visible": True},
                {"kind": "and", "locator": {"selector": ".live"}},
                {"kind": "nth", "index": 1},
            ],
        },
    ]

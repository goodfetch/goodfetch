"""Unit tests for Human pause `until` input conversion (ADRs 0092 and 0099)."""

from __future__ import annotations

import re
from typing import TYPE_CHECKING, Generic, TypeVar, cast

from goodfetch_collie_client.generated import models
from goodfetch_collie_client.generated.handles import (
    AsyncPage,
    AsyncSession,
    Page,
    Session,
)
from goodfetch_collie_client.pause import pause_until_on_wire

if TYPE_CHECKING:
    from goodfetch_collie_client.handle import AsyncHandleHost, HandleHost
    from pydantic import BaseModel

_Id = TypeVar("_Id")
_ChildId = TypeVar("_ChildId")


class _FakeAsyncHost(Generic[_Id]):
    def __init__(self, value_id: _Id) -> None:
        self.id = value_id

    def child(self, child_id: _ChildId) -> _FakeAsyncHost[_ChildId]:
        return _FakeAsyncHost(child_id)

    async def call(
        self, operation: str, params: BaseModel, *, timeout_setting: str | None = None
    ) -> object:
        del operation, params, timeout_setting
        return {}


class _FakeSyncHost(Generic[_Id]):
    def __init__(self, value_id: _Id) -> None:
        self.id = value_id

    def child(self, child_id: _ChildId) -> _FakeSyncHost[_ChildId]:
        return _FakeSyncHost(child_id)

    def call(
        self, operation: str, params: BaseModel, *, timeout_setting: str | None = None
    ) -> object:
        del operation, params, timeout_setting
        return {}


def _async_page() -> AsyncPage:
    session = AsyncSession(
        cast(
            "AsyncHandleHost[models.SessionId]",
            _FakeAsyncHost(models.SessionId("sess-1")),
        )
    )
    return AsyncPage(
        cast("AsyncHandleHost[models.PageId]", _FakeAsyncHost(models.PageId("page-1"))),
        session,
    )


def _sync_page() -> Page:
    session = Session(
        cast("HandleHost[models.SessionId]", _FakeSyncHost(models.SessionId("sess-1")))
    )
    return Page(
        cast("HandleHost[models.PageId]", _FakeSyncHost(models.PageId("page-1"))),
        session,
    )


def test_none_and_url_inputs() -> None:
    """`None`, URL glob strings, regex patterns, and `UrlMatcher` lower cleanly."""
    assert pause_until_on_wire(None) is None

    glob_until = pause_until_on_wire("**/account")
    assert glob_until is not None
    assert glob_until.model_dump(mode="json", exclude_none=True) == {
        "kind": "url",
        "url": {"kind": "glob", "pattern": "**/account"},
    }

    regex_until = pause_until_on_wire(re.compile(r"/account/\d+", re.IGNORECASE))
    assert regex_until is not None
    assert regex_until.model_dump(mode="json", exclude_none=True) == {
        "kind": "url",
        "url": {"kind": "regex", "pattern": r"(?i:/account/\d+)"},
    }

    matcher = models.UrlMatcher.model_validate(
        {"kind": "regex", "pattern": r"^https://example\.test/done$"}
    )
    matcher_until = pause_until_on_wire(matcher)
    assert matcher_until is not None
    assert matcher_until.model_dump(mode="json", exclude_none=True) == {
        "kind": "url",
        "url": {"kind": "regex", "pattern": r"^https://example\.test/done$"},
    }


def test_plain_and_composed_locators_and_raw_pause_until() -> None:
    """Both async and sync locators (plain and composed) lower to visible `PauseUntil`."""
    async_page = _async_page()
    sync_page = _sync_page()

    plain = pause_until_on_wire(async_page.locator("#dashboard"))
    assert plain is not None
    assert plain.model_dump(mode="json", exclude_none=True) == {
        "kind": "visible",
        "selector": "#dashboard",
    }

    composed = pause_until_on_wire(
        sync_page.get_by_role("heading", name="Welcome").first
    )
    assert composed is not None
    assert composed.model_dump(mode="json", exclude_none=True) == {
        "kind": "visible",
        "by": {"kind": "role", "role": "heading", "name": "Welcome"},
        "steps": [{"kind": "first"}],
    }

    raw = models.PauseUntil.model_validate({"kind": "visible", "selector": "#ready"})
    assert pause_until_on_wire(raw) is raw

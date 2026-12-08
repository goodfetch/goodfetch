"""Unit tests for `page.observe` and `locator.observe` (ADR 0091; issue #829).

Covers candidate results with `StepReport` and `ModelUsage`, scoped
`locator.observe`, empty list as a normal outcome, and `model_not_configured`
error decoding across both sync and async handles.
"""

from __future__ import annotations

from datetime import timedelta
from typing import TYPE_CHECKING, Generic, TypeVar, cast

import pytest
from goodfetch_collie_client._rpc import error_of_reply
from goodfetch_collie_client.generated import models
from goodfetch_collie_client.generated.errors import (
    ERROR_CLASSES,
    ModelNotConfiguredError,
    ProgramError,
)
from goodfetch_collie_client.generated.handles import (
    AsyncPage,
    AsyncSession,
    Page,
    Session,
)

if TYPE_CHECKING:
    from collections.abc import Callable

    from goodfetch_collie_client.handle import AsyncHandleHost, HandleHost
    from pydantic import BaseModel

_Id = TypeVar("_Id")
_ChildId = TypeVar("_ChildId")

_SAMPLE_USAGE: dict[str, object] = {
    "calls": 1,
    "tokens": 120,
    "input_tokens": 100,
    "cache_read_tokens": 20,
    "cache_write_tokens": 0,
    "output_tokens": 20,
    "reasoning_tokens": 5,
    "price": None,
    "by_model": {
        "lab/qwen3": {
            "calls": 1,
            "tokens": 120,
            "input_tokens": 100,
            "cache_read_tokens": 20,
            "cache_write_tokens": 0,
            "output_tokens": 20,
            "reasoning_tokens": 5,
            "price": None,
        }
    },
}

_ZERO_USAGE: dict[str, object] = {
    "calls": 0,
    "tokens": 0,
    "input_tokens": 0,
    "cache_read_tokens": 0,
    "cache_write_tokens": 0,
    "output_tokens": 0,
    "reasoning_tokens": 0,
    "price": None,
}


class _FakeAsyncHost(Generic[_Id]):
    def __init__(
        self,
        value_id: _Id,
        calls: list[tuple[str, BaseModel, str | None]],
        respond: Callable[[str, BaseModel], object],
    ) -> None:
        self.id = value_id
        self._calls = calls
        self._respond = respond

    def child(self, child_id: _ChildId) -> _FakeAsyncHost[_ChildId]:
        return _FakeAsyncHost(child_id, self._calls, self._respond)

    async def call(
        self, operation: str, params: BaseModel, *, timeout_setting: str | None = None
    ) -> object:
        self._calls.append((operation, params, timeout_setting))
        return self._respond(operation, params)


class _FakeSyncHost(Generic[_Id]):
    def __init__(
        self,
        value_id: _Id,
        calls: list[tuple[str, BaseModel, str | None]],
        respond: Callable[[str, BaseModel], object],
    ) -> None:
        self.id = value_id
        self._calls = calls
        self._respond = respond

    def child(self, child_id: _ChildId) -> _FakeSyncHost[_ChildId]:
        return _FakeSyncHost(child_id, self._calls, self._respond)

    def call(
        self, operation: str, params: BaseModel, *, timeout_setting: str | None = None
    ) -> object:
        self._calls.append((operation, params, timeout_setting))
        return self._respond(operation, params)


def _async_page(
    calls: list[tuple[str, BaseModel, str | None]],
    respond: Callable[[str, BaseModel], object],
) -> AsyncPage:
    session = AsyncSession(
        cast(
            "AsyncHandleHost[models.SessionId]",
            _FakeAsyncHost(models.SessionId("sess-1"), calls, respond),
        )
    )
    return AsyncPage(
        cast(
            "AsyncHandleHost[models.PageId]",
            _FakeAsyncHost(models.PageId("page-1"), calls, respond),
        ),
        session,
    )


def _sync_page(
    calls: list[tuple[str, BaseModel, str | None]],
    respond: Callable[[str, BaseModel], object],
) -> Page:
    session = Session(
        cast(
            "HandleHost[models.SessionId]",
            _FakeSyncHost(models.SessionId("sess-1"), calls, respond),
        )
    )
    return Page(
        cast(
            "HandleHost[models.PageId]",
            _FakeSyncHost(models.PageId("page-1"), calls, respond),
        ),
        session,
    )


def test_sync_page_observe_decodes_candidates_step_report_and_usage() -> None:
    """`page.observe` sends `timeout.ai` and decodes candidates, step, and usage."""
    calls: list[tuple[str, BaseModel, str | None]] = []
    payload = {
        "output": [
            {
                "locator": {"page_id": "page-1", "selector": "button.sign-in"},
                "description": "Primary sign-in button",
                "code": "page.locator('button.sign-in')",
            }
        ],
        "step": {"source": "model", "model": "lab/qwen3"},
        "usage": _SAMPLE_USAGE,
    }
    page = _sync_page(calls, lambda _op, _params: payload)

    result = page.observe(
        "find the sign-in button",
        model="lab/qwen3",
        timeout=timedelta(seconds=30),
    )

    assert len(calls) == 1
    op, params, timeout_setting = calls[0]
    assert (op, timeout_setting) == ("page.observe", "timeout.ai")
    assert params.model_dump(mode="json", exclude_none=True) == {
        "page_id": "page-1",
        "instruction": "find the sign-in button",
        "model": "lab/qwen3",
        "timeout": 30_000,
    }
    assert isinstance(result, models.ObserveResult)
    assert len(result.output) == 1
    assert result.output[0].locator.selector == "button.sign-in"
    assert result.output[0].description == "Primary sign-in button"
    assert result.output[0].code == "page.locator('button.sign-in')"
    assert result.step == models.StepReport(source="model", model="lab/qwen3")
    assert result.usage.calls == 1
    assert result.usage.tokens == 120
    assert result.usage.input_tokens == 100
    assert result.usage.cache_read_tokens == 20
    assert result.usage.output_tokens == 20
    assert result.usage.reasoning_tokens == 5
    assert result.usage.by_model is not None
    assert result.usage.by_model["lab/qwen3"].tokens == 120


@pytest.mark.anyio
async def test_async_locator_observe_scopes_request_and_supports_empty_list() -> None:
    """`locator.observe` scopes to the locator; an empty list is a normal outcome."""
    calls: list[tuple[str, BaseModel, str | None]] = []

    def respond(operation: str, _params: BaseModel) -> object:
        if operation == "locator.observe":
            return {
                "output": [
                    {
                        "locator": {
                            "page_id": "page-1",
                            "selector": "form.login button[type='submit']",
                        },
                        "description": "Form submit button",
                        "code": "page.locator(\"form.login button[type='submit']\")",
                    }
                ],
                "step": {"source": "journal"},
                "usage": _ZERO_USAGE,
            }
        return {
            "output": [],
            "step": {"source": "model", "model": "lab/qwen3"},
            "usage": {
                "calls": 1,
                "tokens": 45,
                "input_tokens": 40,
                "cache_read_tokens": 0,
                "cache_write_tokens": 0,
                "output_tokens": 5,
                "reasoning_tokens": 0,
                "price": None,
            },
        }

    page = _async_page(calls, respond)

    scoped = await page.locator("form.login").observe("find submit actions")
    empty = await page.observe("find nonexistent banner")

    assert [op for op, _, _ in calls] == ["locator.observe", "page.observe"]
    assert calls[0][1].model_dump(mode="json", exclude_none=True) == {
        "locator": {"page_id": "page-1", "selector": "form.login"},
        "instruction": "find submit actions",
    }
    assert scoped.step == models.StepReport(source="journal", model=None)
    assert scoped.usage.calls == 0
    assert len(scoped.output) == 1
    assert empty.output == []
    assert empty.step == models.StepReport(source="model", model="lab/qwen3")
    assert empty.usage.tokens == 45


def test_model_not_configured_decodes_and_raises_from_observe() -> None:
    """`model_not_configured` decodes to `ModelNotConfiguredError` (`program`)."""
    error = error_of_reply(
        {
            "code": -32001,
            "message": "page.observe needed a model and none is configured",
            "data": {
                "code": "model_not_configured",
                "retryable": False,
                "operation": "page.observe",
                "fix": "Pass `model` on the call or set `ai.model`.",
            },
        },
        ERROR_CLASSES,
    )

    assert isinstance(error, ModelNotConfiguredError)
    assert isinstance(error, ProgramError)
    assert (error.code, error.group, error.retryable, error.operation, error.fix) == (
        "model_not_configured",
        "program",
        False,
        "page.observe",
        "Pass `model` on the call or set `ai.model`.",
    )

    def raise_unconfigured(_op: str, _params: BaseModel) -> object:
        raise error

    page = _sync_page([], raise_unconfigured)
    with pytest.raises(ModelNotConfiguredError):
        page.observe("find checkout")

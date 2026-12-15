"""How declared Effects follow journal answers and report failures (ADR 0106)."""

from __future__ import annotations

from datetime import UTC, datetime
from types import NoneType
from typing import TYPE_CHECKING

import anyio
import pytest
from goodfetch_collie_client.effect import (
    Effect,
    EffectDone,
    EffectReconciled,
    EffectSourceUnknown,
    run_effect_async,
    run_effect_sync,
)
from goodfetch_collie_client.generated.errors import (
    EffectOutputInvalidError,
    EffectUncertainError,
)
from goodfetch_test_support import Way, three_ways

if TYPE_CHECKING:
    from collections.abc import Callable

    from goodfetch_collie_client.effect import EffectResult


@pytest.mark.anyio
async def test_unknown_source_is_preserved_async() -> None:
    """An unknown `answer` from a newer engine returns `EffectSourceUnknown`."""

    async def _call(_method: str, _params: object) -> object:
        return {"answer": "external_vault", "vault": "v1"}

    async def _body(_effect: Effect) -> str:
        return "never"

    result = await run_effect_async(_call, "run-1", "k-1", _body)
    assert isinstance(result, EffectSourceUnknown)
    assert result.source == "external_vault"
    assert result.raw == {"answer": "external_vault", "vault": "v1"}


def test_unknown_source_is_preserved_sync() -> None:
    """Sync `run_effect_sync` also returns `EffectSourceUnknown` for unknown sources."""

    def _call(_method: str, _params: object) -> object:
        return {"answer": "external_vault", "vault": "v1"}

    result = run_effect_sync(_call, "run-1", "k-1", lambda _e: "never")
    assert isinstance(result, EffectSourceUnknown)
    assert result.source == "external_vault"


@pytest.mark.anyio
async def test_non_json_output_raises_output_invalid_when_unsent() -> None:
    """Non-JSON output with nothing sent raises `EffectOutputInvalidError`."""
    calls: list[str] = []

    async def _call(method: str, _params: object) -> object:
        calls.append(method)
        if method == "effect.open":
            return {"answer": "perform", "entry": "eff-1", "idempotency_key": "idem-1"}
        return {"judged": "dropped", "sent": False}

    async def _body(_effect: Effect) -> object:
        return {"bad": float("nan")}

    with pytest.raises(EffectOutputInvalidError):
        await run_effect_async(_call, "run-1", "k-nan", _body)
    assert calls == ["effect.open", "effect.close"]


@pytest.mark.anyio
async def test_non_json_output_after_send_raises_uncertain_with_cause() -> None:
    """Non-JSON output after a send raises `EffectUncertainError` with cause."""

    async def _call(method: str, _params: object) -> object:
        if method == "effect.open":
            return {"answer": "perform", "entry": "eff-2", "idempotency_key": "idem-2"}
        return {
            "judged": "uncertain",
            "effect": {
                "entry": "eff-2",
                "key": "k-nan-sent",
                "request": None,
                "reason": "failed_after_send",
                "since": "2026-11-28T12:00:00Z",
            },
        }

    async def _body(_effect: Effect) -> object:
        return {"bad": float("inf")}

    with pytest.raises(EffectUncertainError) as exc_info:
        await run_effect_async(_call, "run-1", "k-nan-sent", _body)
    assert isinstance(exc_info.value.__cause__, EffectOutputInvalidError)


async def _run_effect(
    way: Way, call: Callable[[str, object], object], body: Callable[[Effect], str]
) -> EffectResult[str]:
    if way is Way.SYNC:
        return await anyio.to_thread.run_sync(
            lambda: run_effect_sync(call, "run-1", "k", body)
        )

    async def async_call(method: str, params: object) -> object:
        return call(method, params)

    async def async_body(effect: Effect) -> str:
        return body(effect)

    return await run_effect_async(async_call, "run-1", "k", async_body)


_AT = datetime(2026, 11, 28, 12, tzinfo=UTC)


@pytest.mark.parametrize(
    ("opened", "expected_calls", "expected"),
    [
        pytest.param(
            {"answer": "perform", "entry": "eff-1", "idempotency_key": "idem"},
            ["effect.open", "body", "effect.close"],
            EffectDone(source="performed", output="idem", performed_at=_AT),
            id="perform",
        ),
        pytest.param(
            {"answer": "perform", "entry": "eff-1"},
            ["effect.open"],
            EffectSourceUnknown(
                source="perform", raw={"answer": "perform", "entry": "eff-1"}
            ),
            id="perform-without-idempotency-key",
        ),
        pytest.param(
            {
                "answer": "journal",
                "output": "prior",
                "performed_at": "2026-11-28T12:00:00Z",
            },
            ["effect.open"],
            EffectDone(source="journal", output="prior", performed_at=_AT),
            id="journal",
        ),
        pytest.param(
            {
                "answer": "reconciled",
                "reconciled_by": "owner",
                "reconciled_at": "2026-11-28T12:00:00Z",
            },
            ["effect.open"],
            EffectReconciled(reconciled_by="owner", reconciled_at=_AT),
            id="reconciled",
        ),
    ],
)
@three_ways
async def test_sync_and_async_effects_follow_the_same_journal_answer(
    way: Way,
    opened: dict[str, object],
    expected_calls: list[str],
    expected: EffectResult[str],
) -> None:
    """Only a fresh Effect executes the body and closes the journal entry."""
    calls: list[str] = []

    def call(method: str, _params: object) -> object:
        calls.append(method)
        if method == "effect.open":
            return opened
        return {"judged": "done", "performed_at": "2026-11-28T12:00:00Z"}

    def body(effect: Effect) -> str:
        calls.append("body")
        return effect.idempotency_key

    result = await _run_effect(way, call, body)
    assert calls == expected_calls
    assert result == expected


@three_ways
async def test_unknown_close_answer_does_not_hide_the_failure_of_the_body(
    way: Way,
) -> None:
    """An unrecognized journal reply cannot establish that the Effect is uncertain."""
    failure = ValueError("aborted")
    calls: list[str] = []

    def call(method: str, _params: object) -> object:
        calls.append(method)
        if method == "effect.open":
            return {"answer": "perform", "entry": "eff-1", "idempotency_key": "idem"}
        return {"judged": "future"}

    def body(_effect: Effect) -> str:
        raise failure

    with pytest.raises(ValueError) as raised:
        await _run_effect(way, call, body)
    assert calls == ["effect.open", "effect.close"]
    assert raised.value is failure


@pytest.mark.parametrize(
    ("closed", "expected", "cause"),
    [
        pytest.param(
            {"judged": "dropped", "sent": False},
            EffectOutputInvalidError,
            NoneType,
            id="dropped",
        ),
        pytest.param(
            {"judged": "future"},
            EffectOutputInvalidError,
            NoneType,
            id="unknown",
        ),
        pytest.param(
            {
                "judged": "uncertain",
                "cause": "effect_output_invalid",
                "effect": {
                    "entry": "eff-1",
                    "key": "k",
                    "request": None,
                    "reason": "failed_after_send",
                    "since": "2026-11-28T12:00:00Z",
                },
            },
            EffectUncertainError,
            EffectOutputInvalidError,
            id="uncertain",
        ),
    ],
)
@three_ways
async def test_returned_output_the_journal_did_not_keep_raises_why(
    way: Way,
    closed: dict[str, object],
    expected: type[EffectOutputInvalidError | EffectUncertainError],
    cause: type[EffectOutputInvalidError | None],
) -> None:
    """A body that returned still fails when its output is not in the journal."""

    def call(method: str, _params: object) -> object:
        if method == "effect.open":
            return {"answer": "perform", "entry": "eff-1", "idempotency_key": "idem"}
        return closed

    with pytest.raises(expected) as raised:
        await _run_effect(way, call, lambda _effect: "done")
    assert isinstance(raised.value.__cause__, cause)

"""Unit tests for declared Effects: unknown source and non-JSON output (ADR 0106)."""

from __future__ import annotations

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


@pytest.mark.anyio
@pytest.mark.parametrize("answer", ["perform", "journal", "reconciled"])
async def test_sync_and_async_effects_follow_the_same_journal_answer(
    answer: str,
) -> None:
    """Only a fresh Effect executes the body and closes the journal entry."""
    calls: list[str] = []
    at = "2026-11-28T12:00:00Z"

    def call(method: str, _params: object) -> object:
        calls.append(method)
        if method == "effect.close":
            return {"judged": "done", "performed_at": at}
        if answer == "journal":
            return {"answer": answer, "output": "prior", "performed_at": at}
        if answer == "reconciled":
            return {"answer": answer, "reconciled_by": "owner", "reconciled_at": at}
        return {"answer": answer, "entry": "eff-1", "idempotency_key": "idem"}

    def body(effect: Effect) -> str:
        calls.append("body")
        return effect.idempotency_key

    async def async_call(method: str, params: object) -> object:
        return call(method, params)

    async def async_body(effect: Effect) -> str:
        return body(effect)

    sync = run_effect_sync(call, "run-1", "k", body)
    asynchronous = await run_effect_async(async_call, "run-1", "k", async_body)
    assert sync == asynchronous
    if answer == "perform":
        assert calls == ["effect.open", "body", "effect.close"] * 2
        assert isinstance(sync, EffectDone)
        assert (sync.source, sync.output) == ("performed", "idem")
    else:
        assert calls == ["effect.open"] * 2
        if answer == "journal":
            assert isinstance(sync, EffectDone)
            assert (sync.source, sync.output) == ("journal", "prior")
        else:
            assert isinstance(sync, EffectReconciled)
            assert sync.reconciled_by == "owner"


def test_unknown_close_answer_does_not_hide_the_failure_of_the_body() -> None:
    """An unrecognized journal reply cannot establish that the Effect is uncertain."""
    failure = ValueError("aborted")

    def call(method: str, _params: object) -> object:
        if method == "effect.open":
            return {"answer": "perform", "entry": "eff-1", "idempotency_key": "idem"}
        return {"judged": "future"}

    def body(_effect: Effect) -> str:
        raise failure

    with pytest.raises(ValueError) as raised:
        run_effect_sync(call, "run-1", "k", body)
    assert raised.value is failure


@pytest.mark.parametrize(
    ("closed", "expected", "problem"),
    [
        pytest.param(
            {"judged": "dropped", "sent": False},
            EffectOutputInvalidError,
            "the engine dropped the Effect entry",
            id="dropped",
        ),
        pytest.param(
            {"judged": "future"},
            EffectOutputInvalidError,
            "the engine dropped the Effect entry",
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
            "output exceeded `effect.output.max_size`",
            id="uncertain",
        ),
    ],
)
def test_returned_output_the_journal_did_not_keep_raises_why(
    closed: dict[str, object],
    expected: type[EffectOutputInvalidError | EffectUncertainError],
    problem: str,
) -> None:
    """A body that returned still fails when its output is not in the journal."""

    def call(method: str, _params: object) -> object:
        if method == "effect.open":
            return {"answer": "perform", "entry": "eff-1", "idempotency_key": "idem"}
        return closed

    with pytest.raises(expected) as raised:
        run_effect_sync(call, "run-1", "k", lambda _effect: "done")
    invalid = (
        raised.value.__cause__ if expected is EffectUncertainError else raised.value
    )
    assert isinstance(invalid, EffectOutputInvalidError)
    assert problem in str(invalid)

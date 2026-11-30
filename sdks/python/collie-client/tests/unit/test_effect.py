"""Unit tests for declared Effects: unknown source and non-JSON output (ADR 0106)."""

from __future__ import annotations

import pytest
from goodfetch_collie_client.effect import (
    Effect,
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

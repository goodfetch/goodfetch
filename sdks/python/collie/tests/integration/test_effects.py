"""Declared Effects (`run.effect`, ADR 0106; issue 1287).

Played three ways (asyncio, Trio and sync `Collie`), attached and as a Daemon,
against the Scripted engine. TypeScript's `effects.test.ts` is its twin.
"""

from __future__ import annotations

from dataclasses import dataclass
from datetime import datetime
from typing import TYPE_CHECKING, Any, TypeVar, cast

import pytest
from collie_calls import engine_warnings, exit_code, failure, open_collie
from goodfetch_collie import (
    CallCancelledError,
    Effect,
    EffectDone,
    EffectKeyInvalidError,
    EffectKeyReusedError,
    EffectOutputInvalidError,
    EffectReconciled,
    EffectResult,
    EffectUncertainError,
    PageError,
    ProgramError,
)
from goodfetch_test_support import (
    ClientCaseRecord,
    TestEnv,
    Way,
    scripted_engine_env,
    start_scripted_daemon,
    three_ways,
)
from goodfetch_test_support import Product as ToolProduct

if TYPE_CHECKING:
    from collections.abc import Awaitable, Callable, Mapping

    from goodfetch_collie import AsyncRun, EngineChoice

_T = TypeVar("_T")

RUN_ID = "01ke6p4ym0j8x3v5wq2rtbn7hc"

COVERS = pytest.mark.covers(
    "story:11-134",
    "story:11-135",
    "story:11-136",
    "story:11-137",
    "operation:effect.open",
    "operation:effect.close",
    "error:effect_key_invalid",
    "error:effect_key_reused",
    "error:effect_output_invalid",
    "error:effect_uncertain",
)


async def _any_failure(call: Awaitable[object]) -> BaseException:
    """Awaits `call` and returns any exception it raises."""
    try:
        await call
    except BaseException as error:
        return error
    raise AssertionError("expected call to raise")


async def _run_effect(
    run: AsyncRun,
    way: Way,
    key: str,
    sync_body: Callable[[Effect], _T],
    *,
    repeatable: bool = False,
) -> EffectResult[_T]:
    """Calls `run.effect` with a sync body on `Way.SYNC` and an async body otherwise."""
    if way is Way.SYNC:
        # `way.api` wraps sync `Run` with async-typed methods; pass sync body directly.
        sync_proxy: Any = run
        return cast(
            "EffectResult[_T]",
            await sync_proxy.effect(key, sync_body, repeatable=repeatable),
        )

    async def _async_body(effect: Effect) -> _T:
        return sync_body(effect)

    return await run.effect(key, _async_body, repeatable=repeatable)


@dataclass(frozen=True, slots=True)
class Played:
    """What the case's calls answered."""

    first_result: EffectResult[dict[str, str]]
    first_effect_key: str
    first_idempotency_key: str
    journal_result: EffectResult[dict[str, str]]
    journal_body_runs: int
    uncertain_from_close: BaseException
    uncertain_on_next_open: BaseException
    reconciled_result: EffectResult[dict[str, str]]
    reconciled_body_runs: int
    repeatable_first_err: BaseException
    repeatable_second_result: EffectResult[dict[str, bool]]
    repeatable_keys: list[str]
    key_invalid_err: BaseException
    key_reused_err: BaseException
    output_invalid_err: BaseException
    cancelled_err: BaseException


async def _play(
    way: Way,
    env: Mapping[str, str],
    engine: EngineChoice = "auto",
) -> Played:
    collie = await open_collie(way, env, engine=engine)
    run = await collie.start(run_id=RUN_ID)

    first_effect_key = ""
    first_idempotency_key = ""

    def _first(effect: Effect) -> dict[str, str]:
        nonlocal first_effect_key, first_idempotency_key
        first_effect_key = effect.key
        first_idempotency_key = effect.idempotency_key
        return {"order_id": "ord-42"}

    first_result = await _run_effect(run, way, "order-1", _first)

    journal_body_runs = 0

    def _journal(_effect: Effect) -> dict[str, str]:
        nonlocal journal_body_runs
        journal_body_runs += 1
        return {"order_id": "should-not-run"}

    journal_result = await _run_effect(run, way, "order-1", _journal)

    def _raise_gateway(_effect: Effect) -> dict[str, str]:
        raise RuntimeError("gateway timeout")

    uncertain_from_close = await failure(
        _run_effect(run, way, "charge-1", _raise_gateway)
    )
    uncertain_on_next_open = await failure(
        _run_effect(run, way, "charge-1", _raise_gateway)
    )

    reconciled_body_runs = 0

    def _reconciled(_effect: Effect) -> dict[str, str]:
        nonlocal reconciled_body_runs
        reconciled_body_runs += 1
        return {"order_id": "never"}

    reconciled_result = await _run_effect(run, way, "charge-1", _reconciled)

    repeatable_keys: list[str] = []

    def _rep_fail(effect: Effect) -> dict[str, bool]:
        repeatable_keys.append(effect.idempotency_key)
        raise RuntimeError("temporary network blip")

    def _rep_ok(effect: Effect) -> dict[str, bool]:
        repeatable_keys.append(effect.idempotency_key)
        return {"sent": True}

    repeatable_first_err = await _any_failure(
        _run_effect(run, way, "notify-1", _rep_fail, repeatable=True)
    )
    repeatable_second_result = await _run_effect(
        run, way, "notify-1", _rep_ok, repeatable=True
    )

    def _ok(_effect: Effect) -> dict[str, str]:
        return {"data": "too-large"}

    key_invalid_err = await failure(_run_effect(run, way, "a" * 256, _ok))
    key_reused_err = await failure(_run_effect(run, way, "dup-1", _ok))
    output_invalid_err = await failure(_run_effect(run, way, "big-1", _ok))

    def _cancel(_effect: Effect) -> dict[str, str]:
        raise CallCancelledError("cancelled by caller")

    cancelled_err = await failure(_run_effect(run, way, "cancel-1", _cancel))

    await run.finish()
    await collie.close()

    return Played(
        first_result=first_result,
        first_effect_key=first_effect_key,
        first_idempotency_key=first_idempotency_key,
        journal_result=journal_result,
        journal_body_runs=journal_body_runs,
        uncertain_from_close=uncertain_from_close,
        uncertain_on_next_open=uncertain_on_next_open,
        reconciled_result=reconciled_result,
        reconciled_body_runs=reconciled_body_runs,
        repeatable_first_err=repeatable_first_err,
        repeatable_second_result=repeatable_second_result,
        repeatable_keys=repeatable_keys,
        key_invalid_err=key_invalid_err,
        key_reused_err=key_reused_err,
        output_invalid_err=output_invalid_err,
        cancelled_err=cancelled_err,
    )


def _verify(
    played: Played,
    client_case: ClientCaseRecord,
    caplog: pytest.LogCaptureFixture,
) -> None:
    with client_case.check(
        "first declaration runs body once with key and idempotency_key; "
        "restart returns journal without running body"
    ):
        assert played.first_effect_key == "order-1"
        assert played.first_idempotency_key == "idem-order-1"
        assert isinstance(played.first_result, EffectDone)
        assert played.first_result.source == "performed"
        assert played.first_result.output == {"order_id": "ord-42"}
        assert isinstance(played.first_result.performed_at, datetime)
        assert played.journal_body_runs == 0
        assert isinstance(played.journal_result, EffectDone)
        assert played.journal_result.source == "journal"
        assert played.journal_result.output == {"order_id": "ord-42"}

    with client_case.check(
        "body that failed after send raises non-retryable effect_uncertain "
        "until reconciled"
    ):
        assert isinstance(played.uncertain_from_close, EffectUncertainError)
        assert isinstance(played.uncertain_from_close, PageError)
        assert played.uncertain_from_close.code == "effect_uncertain"
        assert played.uncertain_from_close.retryable is False
        assert isinstance(played.uncertain_on_next_open, EffectUncertainError)
        assert played.reconciled_body_runs == 0
        assert isinstance(played.reconciled_result, EffectReconciled)
        assert played.reconciled_result.source == "reconciled"
        assert played.reconciled_result.reconciled_by == "alice"
        assert isinstance(played.reconciled_result.reconciled_at, datetime)

    with client_case.check(
        "repeatable propagates original error and re-runs with the same idempotency_key"
    ):
        assert isinstance(played.repeatable_first_err, RuntimeError)
        assert not isinstance(played.repeatable_first_err, EffectUncertainError)
        assert played.repeatable_keys == ["idem-notify-1", "idem-notify-1"]
        assert isinstance(played.repeatable_second_result, EffectDone)
        assert played.repeatable_second_result.source == "performed"

    with client_case.check(
        "key over 255 chars, reused key, and oversized output raise named "
        "ProgramError codes"
    ):
        assert isinstance(played.key_invalid_err, EffectKeyInvalidError)
        assert isinstance(played.key_invalid_err, ProgramError)
        assert isinstance(played.key_reused_err, EffectKeyReusedError)
        assert isinstance(played.key_reused_err, ProgramError)
        assert isinstance(played.output_invalid_err, EffectOutputInvalidError)
        assert isinstance(played.output_invalid_err, ProgramError)

    with client_case.check(
        "cancelled body sends cut_short and propagates original error unchanged"
    ):
        assert isinstance(played.cancelled_err, CallCancelledError)
        assert not isinstance(played.cancelled_err, EffectUncertainError)

    with client_case.check(
        "scripted engine saw the exact expected effect.open and effect.close sequence"
    ):
        assert engine_warnings(caplog) == []


@COVERS
@pytest.mark.client_case(id="effects-declared-and-journalled", mode="attached")
@three_ways
async def test_effects_attached(
    way: Way,
    test_env: TestEnv,
    product: ToolProduct,
    client_case: ClientCaseRecord,
    caplog: pytest.LogCaptureFixture,
) -> None:
    """Declared Effects over an Attached Scripted engine."""
    env = scripted_engine_env(test_env, product, "sdk-python/run/effects.json")
    played = await _play(way, env)
    _verify(played, client_case, caplog)


@COVERS
@pytest.mark.client_case(id="effects-declared-and-journalled", mode="daemon")
@three_ways
async def test_effects_daemon(
    way: Way,
    test_env: TestEnv,
    client_case: ClientCaseRecord,
    caplog: pytest.LogCaptureFixture,
) -> None:
    """Declared Effects over a Scripted Daemon."""
    daemon = start_scripted_daemon(
        test_env, "sdk-python/run/effects-from-a-daemon.json", "socket"
    )
    played = await _play(way, test_env.env, engine="daemon")
    code = await exit_code(daemon.wait)
    _verify(played, client_case, caplog)
    with client_case.check("the Daemon played its script through"):
        assert code == 0

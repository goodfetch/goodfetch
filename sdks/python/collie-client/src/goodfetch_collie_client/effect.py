"""Declared Effects (ADR 0106): `run.effect(key, body, repeatable=False)`.

Wraps a block that changes the world outside, keeping its JSON output in the
Run's Effect journal under `key`. On a restart under the same Run ID, the
journal returns that output instead of running the body again. A body that sent
something and did not return leaves the Effect uncertain (`effect_uncertain`)
until a person reconciles it, unless declared `repeatable`.
"""

from __future__ import annotations

import logging
from dataclasses import dataclass
from typing import TYPE_CHECKING, Generic, Literal, TypeAlias, TypeVar, cast

import anyio

from goodfetch_collie_client._framing import object_members
from goodfetch_collie_client.caller import result_of
from goodfetch_collie_client.generated.errors import (
    CallCancelledError,
    EffectOutputInvalidError,
    EffectUncertainError,
)
from goodfetch_collie_client.generated.operations import (
    DEPRECATED_OPERATIONS,
    EXPERIMENTAL_OPERATIONS,
)
from goodfetch_collie_client.goodfetch_error import BaseGoodfetchError, runtime_message
from goodfetch_collie_client.host_logging import CLIENT_LOGGER
from goodfetch_collie_client.json_values import non_json
from goodfetch_collie_client.markers import warn_entry

if TYPE_CHECKING:
    from collections.abc import Awaitable, Callable, Mapping

    from goodfetch_collie_client.generated.models import (
        EffectCloseParams,
        EffectOpenParams,
        EffectOutcome,
        UncertainEffect,
    )
    from goodfetch_collie_client.point_in_time import PointInTime

__all__ = [
    "Effect",
    "EffectDone",
    "EffectReconciled",
    "EffectResult",
    "EffectSourceUnknown",
]

_Output = TypeVar("_Output", covariant=True)
_T = TypeVar("_T")
_logger = logging.getLogger(CLIENT_LOGGER)


@dataclass(frozen=True)
class Effect:
    """Context passed to a declared Effect's body (ADR 0106)."""

    key: str
    """The Effect key the program chose."""
    idempotency_key: str
    """An opaque key, the same on every attempt and resume of this Effect on
    any machine and different in every Run and install, for the body to send
    as a site's `Idempotency-Key` header."""


@dataclass(frozen=True)
class EffectDone(Generic[_Output]):
    """An Effect that ran now (`performed`) or answered from the `journal`."""

    source: Literal["performed", "journal"]
    """Where the answer came from: `performed` or `journal`."""
    output: _Output
    """What the body returned."""
    performed_at: PointInTime
    """When it was performed."""


@dataclass(frozen=True)
class EffectReconciled:
    """An Effect a person reconciled as 'it happened' (ADR 0029)."""

    reconciled_by: str
    """Who answered."""
    reconciled_at: PointInTime
    """When they answered."""
    source: Literal["reconciled"] = "reconciled"
    """Where the answer came from: `reconciled`."""


@dataclass(frozen=True)
class EffectSourceUnknown:
    """A source a newer engine sent that this SDK does not know (ADR 0079)."""

    source: str
    """The `answer` string the engine sent."""
    raw: Mapping[str, object]
    """The raw JSON object the engine sent."""


EffectResult: TypeAlias = EffectDone[_Output] | EffectReconciled | EffectSourceUnknown
"""What a declared Effect answered (ADR 0106)."""


def _is_cut_short(error: BaseException, *, in_async: bool) -> bool:
    """Whether `error` is a cancellation or attempt end to propagate unchanged."""
    if in_async and isinstance(error, anyio.get_cancelled_exc_class()):
        return True
    if isinstance(error, (KeyboardInterrupt, CallCancelledError)):
        return True
    if isinstance(error, BaseGoodfetchError) and error.code in (
        "call_cancelled",
        "attempt_ended",
    ):
        return True
    return False


def _uncertain_error(effect: UncertainEffect) -> EffectUncertainError:
    details = effect.model_dump(mode="json", exclude_none=False)
    key = effect.key or ""
    message = runtime_message(
        f"The Effect {key!r} may or may not have happened ({effect.reason}): "
        "it is never run again until a person reconciles it."
    )
    return EffectUncertainError(message, details=details)


def _output_invalid_error(key: str, problem: str) -> EffectOutputInvalidError:
    message = runtime_message(
        f"The body of the Effect {key!r} returned a value the Effect journal "
        f"cannot keep: {problem}"
    )
    return EffectOutputInvalidError(
        message,
        details={"key": key, "problem": problem},
    )


def _decode_opened(
    raw: object,
) -> tuple[str, str] | EffectResult[object]:
    """Decodes `effect.open` into `(entry, idempotency_key)` or a finished result."""
    members = object_members(raw)
    answer = members.get("answer") if members is not None else None
    if answer not in ("perform", "journal", "reconciled"):
        return EffectSourceUnknown(
            source=str(answer or ""),
            raw=dict(members) if members is not None else {},
        )
    from goodfetch_collie_client.generated.models import (
        EffectOpened,
        EffectOpened1,
        EffectOpened2,
        EffectOpened3,
    )

    opened = result_of(EffectOpened, raw).root
    if isinstance(opened, EffectOpened1):
        return (opened.entry, opened.idempotency_key)
    if isinstance(opened, EffectOpened2):
        return EffectDone(
            source="journal",
            output=opened.output,
            performed_at=opened.performed_at,
        )
    assert isinstance(opened, EffectOpened3)
    return EffectReconciled(
        reconciled_by=opened.reconciled_by,
        reconciled_at=opened.reconciled_at,
    )


def _finish_returned(key: str, value: _T, raw_closed: object) -> EffectDone[_T]:
    from goodfetch_collie_client.generated.models import (
        EffectClosed,
        EffectClosed1,
        EffectClosed3,
    )

    closed = result_of(EffectClosed, raw_closed).root
    if isinstance(closed, EffectClosed1):
        return EffectDone(
            source="performed",
            output=value,
            performed_at=closed.performed_at,
        )
    if isinstance(closed, EffectClosed3):
        err = _uncertain_error(closed.effect)
        if closed.cause == "effect_output_invalid":
            raise err from _output_invalid_error(
                key, "output exceeded `effect.output.max_size`"
            )
        raise err
    raise _output_invalid_error(key, "the engine dropped the Effect entry")


def _open_params(run_id: str, key: str, repeatable: bool) -> EffectOpenParams:
    from goodfetch_collie_client.generated.models import EffectOpenParams, RunId

    return EffectOpenParams(run_id=RunId(run_id), key=key, repeatable=repeatable)


def _close_params(run_id: str, entry: str, outcome: EffectOutcome) -> EffectCloseParams:
    from goodfetch_collie_client.generated.models import EffectCloseParams, RunId

    return EffectCloseParams(run_id=RunId(run_id), entry=entry, outcome=outcome)


async def run_effect_async(
    call: Callable[[str, EffectOpenParams | EffectCloseParams], Awaitable[object]],
    run_id: str,
    key: str,
    body: Callable[[Effect], Awaitable[_T]],
    *,
    repeatable: bool = False,
) -> EffectResult[_T]:
    """Runs `effect.open`, `body`, and `effect.close` on an async Run."""
    from goodfetch_collie_client.generated.models import (
        EffectClosed,
        EffectClosed3,
        EffectOutcome,
        EffectOutcome1,
        EffectOutcome2,
        EffectOutcome3,
    )

    warn_entry("effect.open", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
    warn_entry("effect.close", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)

    raw_opened = await call("effect.open", _open_params(run_id, key, repeatable))
    decoded = _decode_opened(raw_opened)
    if not isinstance(decoded, tuple):
        return cast("EffectResult[_T]", decoded)

    entry, idempotency_key = decoded
    effect = Effect(key=key, idempotency_key=idempotency_key)
    try:
        value = await body(effect)
    except BaseException as error:
        cut_short = _is_cut_short(error, in_async=True)
        outcome: EffectOutcome = EffectOutcome(
            EffectOutcome3(ended="cut_short")
            if cut_short
            else EffectOutcome2(ended="threw")
        )
        if cut_short:
            with anyio.CancelScope(shield=True):
                try:
                    await call("effect.close", _close_params(run_id, entry, outcome))
                except BaseException as close_error:
                    # Propagate the original cancellation unchanged (ADRs 0080, 0106).
                    _logger.debug(
                        "effect.close(cut_short) failed during cancellation: %s",
                        close_error,
                    )
            raise
        raw_closed = await call("effect.close", _close_params(run_id, entry, outcome))
        closed = result_of(EffectClosed, raw_closed).root
        if isinstance(closed, EffectClosed3):
            raise _uncertain_error(closed.effect) from error
        raise

    bad = non_json(value)
    if bad is not None:
        problem = f"{bad.found} at {bad.path or '/'}"
        output_error = _output_invalid_error(key, problem)
        raw_closed = await call(
            "effect.close",
            _close_params(run_id, entry, EffectOutcome(EffectOutcome2(ended="threw"))),
        )
        closed = result_of(EffectClosed, raw_closed).root
        if isinstance(closed, EffectClosed3):
            raise _uncertain_error(closed.effect) from output_error
        raise output_error

    raw_closed = await call(
        "effect.close",
        _close_params(
            run_id,
            entry,
            EffectOutcome(EffectOutcome1(ended="returned", output=value)),
        ),
    )
    return _finish_returned(key, value, raw_closed)


def run_effect_sync(
    call: Callable[[str, EffectOpenParams | EffectCloseParams], object],
    run_id: str,
    key: str,
    body: Callable[[Effect], _T],
    *,
    repeatable: bool = False,
) -> EffectResult[_T]:
    """Runs `effect.open`, `body`, and `effect.close` on a sync Run."""
    from goodfetch_collie_client.generated.models import (
        EffectClosed,
        EffectClosed3,
        EffectOutcome,
        EffectOutcome1,
        EffectOutcome2,
        EffectOutcome3,
    )

    warn_entry("effect.open", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
    warn_entry("effect.close", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)

    raw_opened = call("effect.open", _open_params(run_id, key, repeatable))
    decoded = _decode_opened(raw_opened)
    if not isinstance(decoded, tuple):
        return cast("EffectResult[_T]", decoded)

    entry, idempotency_key = decoded
    effect = Effect(key=key, idempotency_key=idempotency_key)
    try:
        value = body(effect)
    except BaseException as error:
        cut_short = _is_cut_short(error, in_async=False)
        outcome: EffectOutcome = EffectOutcome(
            EffectOutcome3(ended="cut_short")
            if cut_short
            else EffectOutcome2(ended="threw")
        )
        if cut_short:
            try:
                call("effect.close", _close_params(run_id, entry, outcome))
            except BaseException as close_error:
                _logger.debug(
                    "effect.close(cut_short) failed during cancellation: %s",
                    close_error,
                )
            raise
        raw_closed = call("effect.close", _close_params(run_id, entry, outcome))
        closed = result_of(EffectClosed, raw_closed).root
        if isinstance(closed, EffectClosed3):
            raise _uncertain_error(closed.effect) from error
        raise

    bad = non_json(value)
    if bad is not None:
        problem = f"{bad.found} at {bad.path or '/'}"
        output_error = _output_invalid_error(key, problem)
        raw_closed = call(
            "effect.close",
            _close_params(run_id, entry, EffectOutcome(EffectOutcome2(ended="threw"))),
        )
        closed = result_of(EffectClosed, raw_closed).root
        if isinstance(closed, EffectClosed3):
            raise _uncertain_error(closed.effect) from output_error
        raise output_error

    raw_closed = call(
        "effect.close",
        _close_params(
            run_id,
            entry,
            EffectOutcome(EffectOutcome1(ended="returned", output=value)),
        ),
    )
    return _finish_returned(key, value, raw_closed)

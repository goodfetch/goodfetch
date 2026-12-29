"""Multi-Run planning, review, start, inspect, stop, and Needs you (ADR 0081).

Composes existing catalog operations (`run.start`, `recipe.start`,
`catalog_run.start`, `run.list`, `run.stop`) without automatic
transport retries on selected starts/stops or leaking inaccessible Run results.
"""

from __future__ import annotations

import contextlib
import copy
import inspect
import os
import threading
import time
from dataclasses import dataclass, field, replace
from datetime import datetime, timedelta
from typing import TYPE_CHECKING, Generic, Literal, Protocol, Self, TypedDict, TypeVar

import anyio
import anyio.from_thread
import anyio.lowlevel
import anyio.to_thread

from goodfetch_collie_client.caller import result_of
from goodfetch_collie_client.connection_type import (
    AsyncConnection,
    sync_connection_parts,
)
from goodfetch_collie_client.generated.errors import (
    CallCancelledError,
    ConnectionLostError,
    DeadlineExceededError,
    ProgramError,
)
from goodfetch_collie_client.goodfetch_error import (
    GoodfetchError,
    is_engine_reply_error,
    is_local_validation_error,
    mark_local_validation,
)
from goodfetch_collie_client.handle import NotGiven, not_given
from goodfetch_collie_client.portal import LoopStopped, closed_error
from goodfetch_collie_client.run import Run

if TYPE_CHECKING:
    from collections.abc import (
        Awaitable,
        Callable,
        Generator,
        Iterable,
        Mapping,
        Sequence,
    )

    from pydantic import JsonValue

    from goodfetch_collie_client.connection_type import Connection
    from goodfetch_collie_client.generated.models import (
        NeedsYouItem,
        Recording,
        RunIndexRow,
        RunListReport,
        RunReport,
    )
    from goodfetch_collie_client.generated.settings import RunSettings
    from goodfetch_collie_client.handlerless import CatalogTarget
    from goodfetch_collie_client.limits import Limits
    from goodfetch_collie_client.portal import PrivateLoop
    from goodfetch_collie_client.run import AsyncRun

__all__ = [
    "AsyncRunSelection",
    "BaseSelection",
    "DispatchDecision",
    "InspectRunOutcome",
    "PlannedEntry",
    "PlannedRun",
    "RunSelection",
    "SelectedRunSpec",
    "SelectionCancel",
    "SelectionReview",
    "SelectionReviewSnapshot",
    "StartRunOutcome",
    "StartSelectionOptions",
    "StopRunOutcome",
    "StopRunTarget",
    "UnsentReason",
    "async_inspect_runs",
    "async_stop_runs",
    "classify_start_error",
    "dispatch_async_selection",
    "dispatch_sync_selection",
    "empty_credentials",
    "empty_effect_approvals",
    "inspect_runs",
    "invalid_selection_params",
    "new_planned_run_id",
    "sort_needs_you_items",
    "stop_runs",
    "verify_review_header",
]

_AUTHORIZATION_CODES = frozenset(
    {"token_not_authorized", "unauthorized", "permission_denied"}
)
_REFUSAL_CODES = frozenset({"run_conflict", "run_not_found"}) | _AUTHORIZATION_CODES
_RUN_LIST_REPORT_LIMIT = 256
"""Maximum number of deduplicated Run IDs per `run.list` batch (ADR 0102)."""

_TItem = TypeVar("_TItem", bound="NeedsYouItem")


def _current_native_token() -> object | None:
    try:
        return anyio.lowlevel.current_token().native_token
    except Exception:
        return None


class SelectionCancel:
    """Cooperative cancellation handle for multi-Run operations.

    Calling `cancel()` aborts any queued or in-flight calls bound to this
    handle without discarding outcomes recorded for other entries, and stops
    remaining unsent entries with zero wire sends.
    """

    def __init__(self) -> None:
        """Creates a new uncancelled handle."""
        self._lock = threading.Lock()
        self._cancelled = False
        self._scopes: dict[anyio.CancelScope, anyio.lowlevel.EventLoopToken] = {}

    def cancel(self) -> None:
        """Signals cancellation to every operation sharing this handle."""
        with self._lock:
            if self._cancelled:
                return
            self._cancelled = True
            targets = list(self._scopes.items())
            self._scopes.clear()
        current_native = _current_native_token()
        for scope, token in targets:
            if current_native is not None and token.native_token is current_native:
                scope.cancel()
            else:
                with contextlib.suppress(RuntimeError, anyio.EndOfStream):
                    anyio.from_thread.run_sync(scope.cancel, token=token)

    @property
    def is_cancelled(self) -> bool:
        """Whether cancellation has been signalled."""
        with self._lock:
            return self._cancelled

    def __call__(self) -> bool:
        """Returns whether cancellation has been signalled."""
        return self.is_cancelled

    @contextlib.contextmanager
    def scope(self) -> Generator[anyio.CancelScope, None, None]:
        """Opens a per-operation `anyio.CancelScope` bound to this handle."""
        token = anyio.lowlevel.current_token()
        scope = anyio.CancelScope()
        with self._lock:
            if self._cancelled:
                scope.cancel()
            else:
                self._scopes[scope] = token
        try:
            with scope:
                yield scope
        finally:
            with self._lock:
                self._scopes.pop(scope, None)


def _resolve_cancel(
    cancel: SelectionCancel | None,
    cancelled: Callable[[], bool] | None,
) -> SelectionCancel | None:
    if cancel is not None:
        return cancel
    if isinstance(cancelled, SelectionCancel):
        return cancelled
    return None


def _is_cancelled(
    cancel: SelectionCancel | None,
    cancelled: Callable[[], bool] | None,
) -> bool:
    return (cancel is not None and cancel.is_cancelled) or (
        cancelled is not None and cancelled()
    )


@contextlib.contextmanager
def _bind_cancel_scope(
    cancel: SelectionCancel | None,
) -> Generator[anyio.CancelScope, None, None]:
    if cancel is None:
        with anyio.CancelScope() as scope:
            yield scope
        return
    with cancel.scope() as scope:
        yield scope


def _client_cancelled_error(message: str) -> CallCancelledError:
    return CallCancelledError(message, details={"by": "client"})


@dataclass(frozen=True, slots=True)
class InspectRunOutcome:
    """Per-Run outcome reported by `async_inspect_runs` / `inspect_runs`."""

    kind: Literal["inspected", "not_found", "denied", "cancelled", "failed"]
    run_id: str
    row: RunIndexRow | None = None
    report: RunReport | None = None
    error: BaseException | None = None


@dataclass(frozen=True, slots=True)
class StopRunTarget:
    """One selected Run target for `async_stop_runs` / `stop_runs`."""

    run_id: str
    expected_instance: str | None = None
    timeout: int | None = None


@dataclass(frozen=True, slots=True)
class StopRunOutcome:
    """Per-Run outcome reported by `async_stop_runs` / `stop_runs`."""

    kind: Literal["stopped", "unsent", "uncertain", "refused", "failed"]
    run_id: str
    report: RunReport | None = None
    error: BaseException | None = None
    continuity_failed: bool = False


def _inspection_failure(
    run_id: str,
    error: BaseException,
    *,
    cancelled: bool,
    row: RunIndexRow | None = None,
) -> InspectRunOutcome:
    if cancelled:
        return InspectRunOutcome(kind="cancelled", run_id=run_id, error=error)
    if isinstance(error, GoodfetchError) and error.code in _AUTHORIZATION_CODES:
        return InspectRunOutcome(kind="denied", run_id=run_id, error=error)
    if row is None:
        return InspectRunOutcome(kind="failed", run_id=run_id, error=error)
    return InspectRunOutcome(kind="inspected", run_id=run_id, row=row, error=error)


def _list_failure(
    run_ids: Sequence[str], error: BaseException, *, cancelled: bool
) -> list[InspectRunOutcome]:
    return [
        _inspection_failure(run_id, error, cancelled=cancelled) for run_id in run_ids
    ]


def _dedup_run_ids(run_ids: Sequence[str]) -> list[str]:
    return list(dict.fromkeys(run_ids))


def _resolve_batch_entry(
    run_id: str,
    rows_by_id: Mapping[str, RunIndexRow],
    reports: Mapping[str, RunListReport] | None,
    *,
    include_report: bool,
) -> InspectRunOutcome:
    from goodfetch_collie_client._rpc import error_of_reply
    from goodfetch_collie_client.generated.errors import ERROR_CLASSES
    from goodfetch_collie_client.generated.models import Lifecycle, RunListReport1

    row = rows_by_id.get(run_id)
    if row is None:
        return InspectRunOutcome(kind="not_found", run_id=run_id)
    if not include_report or row.lifecycle == Lifecycle.running:
        return InspectRunOutcome(kind="inspected", run_id=run_id, row=row)
    entry = None if reports is None else reports.get(run_id)
    if entry is None:
        return InspectRunOutcome(kind="inspected", run_id=run_id, row=row)
    inner = entry.root
    if isinstance(inner, RunListReport1):
        return InspectRunOutcome(
            kind="inspected", run_id=run_id, row=row, report=inner.report
        )
    decoded = error_of_reply(inner.error.model_dump(mode="json"), ERROR_CLASSES)
    return _inspection_failure(run_id, decoded, cancelled=False, row=row)


def _stop_failure(run_id: str, error: BaseException) -> StopRunOutcome:
    if isinstance(
        error,
        (ConnectionLostError, DeadlineExceededError, CallCancelledError),
    ):
        return StopRunOutcome(kind="uncertain", run_id=run_id, error=error)
    if isinstance(error, GoodfetchError) and error.code in _REFUSAL_CODES:
        return StopRunOutcome(
            kind="refused",
            run_id=run_id,
            error=error,
            continuity_failed=error.code == "run_conflict",
        )
    return StopRunOutcome(kind="failed", run_id=run_id, error=error)


def _target_of(entry: str | StopRunTarget) -> StopRunTarget:
    return StopRunTarget(run_id=entry) if isinstance(entry, str) else entry


async def async_inspect_runs(
    connection: AsyncConnection,
    run_ids: Sequence[str],
    *,
    include_report: bool = False,
    cancel: SelectionCancel | None = None,
    cancelled: Callable[[], bool] | None = None,
) -> list[InspectRunOutcome]:
    """Inspects each Run ID via bounded, authorized `run.list` batches (ADR 0102).

    Chunks deduplicated Run IDs at `<= 256` per `run.list` call, requesting
    stored ended-Run reports inline when `include_report=True` (zero
    `run.report` calls). Preserves caller order, duplicates, `missing` and
    `erased` rows, and reports `lifecycle`, `verdict`, and `completeness`
    separately with zero Run starts. Empty input sends zero wire calls.
    """
    if not run_ids:
        return []
    handle = _resolve_cancel(cancel, cancelled)
    unique = _dedup_run_ids(run_ids)

    from goodfetch_collie_client.generated.models import RunList

    resolved: dict[str, InspectRunOutcome] = {}
    for offset in range(0, len(unique), _RUN_LIST_REPORT_LIMIT):
        remaining = unique[offset:]
        if _is_cancelled(handle, cancelled):
            for run_id in remaining:
                resolved[run_id] = InspectRunOutcome(kind="cancelled", run_id=run_id)
            break
        chunk = unique[offset : offset + _RUN_LIST_REPORT_LIMIT]
        run_ids_param: list[JsonValue] = list(chunk)
        params: dict[str, JsonValue] = {"run_ids": run_ids_param}
        if include_report:
            params["include_report"] = True

        listed: RunList | None = None
        list_error: Exception | None = None
        with _bind_cancel_scope(handle) as list_scope:
            try:
                raw = await connection.call("run.list", params)
                listed = result_of(RunList, raw)
            except Exception as error:
                list_error = error
        if listed is None:
            if list_scope.cancelled_caught:
                cancel_error = _client_cancelled_error(
                    "run.list was cancelled before completion"
                )
                for run_id in chunk:
                    resolved[run_id] = _inspection_failure(
                        run_id, cancel_error, cancelled=True
                    )
                for run_id in remaining[len(chunk) :]:
                    resolved[run_id] = InspectRunOutcome(
                        kind="cancelled", run_id=run_id
                    )
            else:
                assert list_error is not None
                was_cancelled = _is_cancelled(handle, cancelled)
                for run_id in remaining:
                    resolved[run_id] = _inspection_failure(
                        run_id, list_error, cancelled=was_cancelled
                    )
            break

        rows_by_id = {row.run_id.root: row for row in listed.runs}
        for run_id in chunk:
            resolved[run_id] = _resolve_batch_entry(
                run_id, rows_by_id, listed.reports, include_report=include_report
            )

    return [
        resolved.get(run_id) or InspectRunOutcome(kind="cancelled", run_id=run_id)
        for run_id in run_ids
    ]


def inspect_runs(
    connection: Connection,
    run_ids: Sequence[str],
    *,
    include_report: bool = False,
    cancel: SelectionCancel | None = None,
    cancelled: Callable[[], bool] | None = None,
) -> list[InspectRunOutcome]:
    """Sync twin of `async_inspect_runs`."""
    if not run_ids:
        return []
    handle = _resolve_cancel(cancel, cancelled)
    if handle is not None and handle.is_cancelled:
        return [
            InspectRunOutcome(kind="cancelled", run_id=run_id) for run_id in run_ids
        ]
    loop, client = sync_connection_parts(connection)

    async def _run() -> list[InspectRunOutcome]:
        return await async_inspect_runs(
            AsyncConnection(client),
            run_ids,
            include_report=include_report,
            cancel=cancel,
            cancelled=cancelled,
        )

    try:
        return loop.call(_run)
    except LoopStopped:
        if _is_cancelled(handle, cancelled):
            return [
                InspectRunOutcome(kind="cancelled", run_id=run_id) for run_id in run_ids
            ]
        return _list_failure(
            run_ids,
            closed_error("run.list"),
            cancelled=False,
        )


async def async_stop_runs(
    connection: AsyncConnection,
    targets: Sequence[str | StopRunTarget],
    *,
    cancel: SelectionCancel | None = None,
    cancelled: Callable[[], bool] | None = None,
) -> list[StopRunOutcome]:
    """Stops each selected Run with `resend=False` and optional continuity check.

    Cancelling `cancel` (or flipping `cancelled()`) midway aborts any in-flight
    `run.stop` call (classified as `uncertain`) and reports remaining targets as
    `unsent` without wire sends; zero starts and zero retries are issued.
    """
    if not targets:
        return []
    handle = _resolve_cancel(cancel, cancelled)
    outcomes: list[StopRunOutcome] = []
    for entry in targets:
        target = _target_of(entry)
        if _is_cancelled(handle, cancelled):
            outcomes.append(StopRunOutcome(kind="unsent", run_id=target.run_id))
            continue
        view = await connection.open_run(target.run_id)
        try:
            with _bind_cancel_scope(handle) as stop_scope:
                try:
                    report = await view.stop(
                        timeout=target.timeout,
                        expected_instance=target.expected_instance,
                        resend=False,
                    )
                    outcomes.append(
                        StopRunOutcome(
                            kind="stopped", run_id=target.run_id, report=report
                        )
                    )
                except Exception as error:
                    outcomes.append(_stop_failure(target.run_id, error))
            if stop_scope.cancelled_caught:
                outcomes.append(
                    _stop_failure(
                        target.run_id,
                        _client_cancelled_error(
                            "run.stop was cancelled before completion"
                        ),
                    )
                )
        finally:
            await view.close()
    return outcomes


def stop_runs(
    connection: Connection,
    targets: Sequence[str | StopRunTarget],
    *,
    cancel: SelectionCancel | None = None,
    cancelled: Callable[[], bool] | None = None,
) -> list[StopRunOutcome]:
    """Sync twin of `async_stop_runs`."""
    if not targets:
        return []
    handle = _resolve_cancel(cancel, cancelled)
    if handle is not None and handle.is_cancelled:
        return [
            StopRunOutcome(kind="unsent", run_id=_target_of(entry).run_id)
            for entry in targets
        ]
    loop, client = sync_connection_parts(connection)

    async def _run() -> list[StopRunOutcome]:
        return await async_stop_runs(
            AsyncConnection(client),
            targets,
            cancel=cancel,
            cancelled=cancelled,
        )

    try:
        return loop.call(_run)
    except LoopStopped:
        if _is_cancelled(handle, cancelled):
            return [
                StopRunOutcome(kind="unsent", run_id=_target_of(entry).run_id)
                for entry in targets
            ]
        raise closed_error("open_run") from None


def _parsed_since(since: datetime | str) -> datetime:
    if isinstance(since, datetime):
        return since
    return datetime.fromisoformat(since.replace("Z", "+00:00"))


def sort_needs_you_items(items: Sequence[_TItem]) -> list[_TItem]:
    """Orders Needs you items by parsed instant (`since`) ascending, then `id`."""
    return sorted(items, key=lambda item: (_parsed_since(item.since), item.id))


_CROCKFORD = "0123456789abcdefghjkmnpqrstvwxyz"
_MASK_48 = (1 << 48) - 1
_MASK_80 = (1 << 80) - 1


@dataclass(slots=True)
class _UlidState:
    last_ms: int = -1
    last_rand: int = 0


_ULID_LOCK = threading.Lock()
_ULID_STATE = _UlidState()


def new_planned_run_id() -> str:
    """Generates a distinct 26-character lowercase Crockford Base32 ULID Run ID."""
    now_ms = (time.time_ns() // 1_000_000) & _MASK_48
    with _ULID_LOCK:
        if _ULID_STATE.last_ms < 0 or now_ms > _ULID_STATE.last_ms:
            ms = now_ms
            rand = int.from_bytes(os.urandom(10), "big")
        else:
            ms = _ULID_STATE.last_ms
            rand = (_ULID_STATE.last_rand + 1) & _MASK_80
            if rand == 0:
                ms = (ms + 1) & _MASK_48
        _ULID_STATE.last_ms = ms
        _ULID_STATE.last_rand = rand

    chars = ["0"] * 26
    ts = ms
    for index in range(9, -1, -1):
        chars[index] = _CROCKFORD[ts & 0x1F]
        ts >>= 5
    tail = rand
    for index in range(25, 9, -1):
        chars[index] = _CROCKFORD[tail & 0x1F]
        tail >>= 5
    return "".join(chars)


def invalid_selection_params(operation: str, message: str, fix: str) -> ProgramError:
    """Builds a client-side `invalid_params` `ProgramError` for selection checks."""
    return mark_local_validation(
        ProgramError(
            message,
            code="invalid_params",
            group="program",
            retryable=False,
            operation=operation,
            fix=fix,
        )
    )


def verify_review_header(
    current_id: str,
    current_revision: int,
    review_id: str,
    review_revision: int,
    run_ids: Iterable[str],
) -> None:
    """Checks `(selection_id, revision)` and Run ID uniqueness before any wire call."""
    if review_id != current_id:
        raise invalid_selection_params(
            "selection.start",
            "the review belongs to a different Run selection",
            "Call `review()` on this selection before starting it.",
        )
    if review_revision != current_revision:
        raise invalid_selection_params(
            "selection.start",
            f"the selection changed after review (reviewed revision {review_revision},"
            f" current revision {current_revision})",
            "Review the modified selection again before starting it.",
        )
    seen: set[str] = set()
    for run_id in run_ids:
        if run_id in seen:
            raise invalid_selection_params(
                "selection.start",
                f"duplicate planned Run ID `{run_id}` in selection review",
                "Assign a distinct planned Run ID to every selected entry.",
            )
        seen.add(run_id)


@dataclass(frozen=True, slots=True)
class UnsentReason:
    """Why a planned Run was never sent (never proof of acceptance)."""

    kind: Literal[
        "cancelled",
        "permission_revoked",
        "effect_approval_revoked",
        "overloaded",
        "queue_expired",
        "invalid_input",
    ]
    reason: str | None = None
    effect: str | None = None
    waited_for: str | None = None

    @classmethod
    def cancelled(cls) -> UnsentReason:
        """Cooperative cancellation stopped the entry before dispatch."""
        return cls(kind="cancelled")

    @classmethod
    def permission_revoked(cls, reason: str) -> UnsentReason:
        """Pre-dispatch authorization recheck reported missing or revoked permission."""
        return cls(kind="permission_revoked", reason=reason)

    @classmethod
    def effect_approval_revoked(cls, effect: str, reason: str) -> UnsentReason:
        """Pre-dispatch recheck reported a missing or revoked Effect approval."""
        return cls(kind="effect_approval_revoked", effect=effect, reason=reason)

    @classmethod
    def overloaded(cls) -> UnsentReason:
        """The Connection's local pending-call/queued-byte bound rejected the start."""
        return cls(kind="overloaded")

    @classmethod
    def queue_expired(cls, waited_for: str) -> UnsentReason:
        """Queued start deadline elapsed before dispatch (`calls_in_flight`/`hello`)."""
        return cls(kind="queue_expired", waited_for=waited_for)

    @classmethod
    def invalid_input(cls) -> UnsentReason:
        """Client-side input validation failed before sending the start."""
        return cls(kind="invalid_input")


@dataclass(frozen=True, slots=True)
class DispatchDecision:
    """Result of a pre-dispatch authorization and Effect-approval recheck."""

    allowed: bool
    reason: UnsentReason | None = None

    @classmethod
    def allow(cls) -> DispatchDecision:
        """Permission and every Effect approval still hold; send the start."""
        return cls(allowed=True)

    @classmethod
    def deny(cls, reason: UnsentReason) -> DispatchDecision:
        """Do not send the start; record an `unsent` outcome with `reason`."""
        return cls(allowed=False, reason=reason)

    @classmethod
    def permission_revoked(cls, reason: str) -> DispatchDecision:
        """Blocks dispatch due to revoked or missing permission."""
        return cls.deny(UnsentReason.permission_revoked(reason))

    @classmethod
    def effect_approval_revoked(cls, effect: str, reason: str) -> DispatchDecision:
        """Blocks dispatch due to a revoked or missing Effect approval."""
        return cls.deny(UnsentReason.effect_approval_revoked(effect, reason))


def classify_start_error(
    error: BaseException,
    *,
    dispatched: bool,
    cancelled: bool,
) -> tuple[Literal["unsent", "refused", "uncertain"], UnsentReason | None]:
    """Classifies a failed start call by origin marker (ADR 0095) and dispatch."""
    if isinstance(error, GoodfetchError):
        if error.code == "connection_overloaded":
            return ("unsent", UnsentReason.overloaded())
        if error.code == "deadline_exceeded":
            waited_for = error.details.get("waited_for")
            if waited_for in {"calls_in_flight", "hello"}:
                return ("unsent", UnsentReason.queue_expired(str(waited_for)))
        from_engine = is_engine_reply_error(error)
        if not from_engine and not dispatched and is_local_validation_error(error):
            return ("unsent", UnsentReason.invalid_input())
        if not from_engine and not dispatched and error.code == "call_cancelled":
            return ("unsent", UnsentReason.cancelled())
        if from_engine:
            return ("refused", None)
    if not dispatched and cancelled:
        return ("unsent", UnsentReason.cancelled())
    return ("uncertain", None)


class _SelectionSpec(Protocol):
    def with_effect_approvals(self, approvals: frozenset[str]) -> Self: ...

    def with_credentials(self, credentials: dict[str, str]) -> Self: ...

    def with_session_name(self, session_name: str | None) -> Self: ...


_TSpec = TypeVar("_TSpec", bound=_SelectionSpec)
_TRun = TypeVar("_TRun")


def empty_credentials() -> dict[str, str]:
    """Returns a fresh empty credentials mapping."""
    return {}


def empty_effect_approvals() -> frozenset[str]:
    """Returns an empty Effect approvals set."""
    return frozenset()


@dataclass(frozen=True, slots=True)
class SelectedRunSpec:
    """Isolated configuration for one independent Run inside a selection."""

    kind: Literal["run", "recipe", "catalog_run"] = "run"
    plan: str | None = None
    accept_plugin_change: tuple[str, ...] = ()
    recipe: str | None = None
    target: CatalogTarget | None = None
    detached: bool = False
    label: str | None = None
    tags: tuple[str, ...] | None = None
    limits: Limits | None = None
    settings: RunSettings | None = None
    recording: Recording | None = None
    timeout: timedelta | NotGiven | None = not_given
    group_member: str | None = None
    session_name: str | None = None
    credentials: Mapping[str, str] = field(default_factory=empty_credentials)
    effect_approvals: frozenset[str] = field(default_factory=empty_effect_approvals)

    @classmethod
    def run(
        cls,
        *,
        plan: str | None = None,
        accept_plugin_change: Iterable[str] | None = None,
        label: str | None = None,
        tags: Iterable[str] | None = None,
        limits: Limits | None = None,
        settings: RunSettings | None = None,
        recording: Recording | None = None,
        timeout: timedelta | NotGiven | None = not_given,
        group_member: str | None = None,
        session_name: str | None = None,
        credentials: Mapping[str, str] | None = None,
        effect_approvals: Iterable[str] | None = None,
    ) -> SelectedRunSpec:
        """Builds an interactive Run entry (`run.start`)."""
        return cls(
            kind="run",
            plan=plan,
            accept_plugin_change=()
            if accept_plugin_change is None
            else tuple(accept_plugin_change),
            label=label,
            tags=None if tags is None else tuple(tags),
            limits=limits,
            settings=settings,
            recording=recording,
            timeout=timeout,
            group_member=group_member,
            session_name=session_name,
            credentials={} if credentials is None else dict(credentials),
            effect_approvals=frozenset()
            if effect_approvals is None
            else frozenset(effect_approvals),
        )

    @classmethod
    def recipe_run(
        cls,
        recipe: str,
        *,
        detached: bool = False,
        label: str | None = None,
        tags: Iterable[str] | None = None,
        limits: Limits | None = None,
        settings: RunSettings | None = None,
        recording: Recording | None = None,
        timeout: timedelta | NotGiven | None = not_given,
        group_member: str | None = None,
        session_name: str | None = None,
        credentials: Mapping[str, str] | None = None,
        effect_approvals: Iterable[str] | None = None,
    ) -> SelectedRunSpec:
        """Builds a Recipe Run entry (`recipe.start`)."""
        return cls(
            kind="recipe",
            recipe=recipe,
            detached=detached,
            label=label,
            tags=None if tags is None else tuple(tags),
            limits=limits,
            settings=settings,
            recording=recording,
            timeout=timeout,
            group_member=group_member,
            session_name=session_name,
            credentials={} if credentials is None else dict(credentials),
            effect_approvals=frozenset()
            if effect_approvals is None
            else frozenset(effect_approvals),
        )

    @classmethod
    def catalog_run(
        cls,
        target: CatalogTarget,
        *,
        detached: bool = False,
        label: str | None = None,
        tags: Iterable[str] | None = None,
        limits: Limits | None = None,
        settings: RunSettings | None = None,
        recording: Recording | None = None,
        timeout: timedelta | NotGiven | None = not_given,
        group_member: str | None = None,
        session_name: str | None = None,
        credentials: Mapping[str, str] | None = None,
        effect_approvals: Iterable[str] | None = None,
    ) -> SelectedRunSpec:
        """Builds a code-free catalog Run entry (`catalog_run.start`)."""
        return cls(
            kind="catalog_run",
            target=target,
            detached=detached,
            label=label,
            tags=None if tags is None else tuple(tags),
            limits=limits,
            settings=settings,
            recording=recording,
            timeout=timeout,
            group_member=group_member,
            session_name=session_name,
            credentials={} if credentials is None else dict(credentials),
            effect_approvals=frozenset()
            if effect_approvals is None
            else frozenset(effect_approvals),
        )

    def with_effect_approvals(self, approvals: frozenset[str]) -> SelectedRunSpec:
        """Returns a copy with replaced Effect approvals."""
        return replace(self, effect_approvals=approvals)

    def with_credentials(self, credentials: dict[str, str]) -> SelectedRunSpec:
        """Returns a copy with replaced isolated credentials."""
        return replace(self, credentials=credentials)

    def with_session_name(self, session_name: str | None) -> SelectedRunSpec:
        """Returns a copy with replaced isolated Session name."""
        return replace(self, session_name=session_name)


def _isolate_run_spec(spec: SelectedRunSpec) -> SelectedRunSpec:
    return SelectedRunSpec(
        kind=spec.kind,
        plan=spec.plan,
        accept_plugin_change=tuple(spec.accept_plugin_change),
        recipe=spec.recipe,
        target=copy.deepcopy(spec.target),
        detached=spec.detached,
        label=spec.label,
        tags=None if spec.tags is None else tuple(spec.tags),
        limits=copy.deepcopy(spec.limits),
        settings=copy.deepcopy(spec.settings),
        recording=copy.deepcopy(spec.recording),
        timeout=spec.timeout,
        group_member=spec.group_member,
        session_name=spec.session_name,
        credentials=dict(spec.credentials),
        effect_approvals=frozenset(spec.effect_approvals),
    )


@dataclass(frozen=True, slots=True)
class PlannedEntry(Generic[_TSpec]):
    """One selected entry snapshot inside a selection review."""

    position: int
    run_id: str
    spec: _TSpec


PlannedRun = PlannedEntry[SelectedRunSpec]


@dataclass(frozen=True, slots=True)
class SelectionReviewSnapshot(Generic[_TSpec]):
    """Immutable review snapshot of the selected entries in a selection."""

    selection_id: str
    revision: int
    planned: tuple[PlannedEntry[_TSpec], ...]

    def __len__(self) -> int:
        """Returns the number of selected entries in this review."""
        return len(self.planned)


SelectionReview = SelectionReviewSnapshot[SelectedRunSpec]


@dataclass(frozen=True, slots=True)
class StartSelectionOptions:
    """Options governing dispatch of a reviewed Run selection."""

    max_concurrency: int = 1
    cancel: SelectionCancel | None = None
    cancelled: Callable[[], bool] | None = None
    dispatch_timeout: timedelta | None = None
    authorize: (
        Callable[[PlannedRun], DispatchDecision | Awaitable[DispatchDecision]] | None
    ) = None


@dataclass(frozen=True, slots=True)
class StartRunOutcome(Generic[_TRun]):
    """Independent per-entry outcome reported by starting a reviewed selection."""

    kind: Literal["started", "unsent", "refused", "uncertain"]
    position: int
    run_id: str
    run: _TRun | None = None
    reason: UnsentReason | None = None
    error: BaseException | None = None


@dataclass(slots=True)
class _SelectionEntry(Generic[_TSpec]):
    run_id: str
    selected: bool
    spec: _TSpec


class BaseSelection(Generic[_TSpec]):
    """Shared editable selection base for Collie and Foxhound selections."""

    def __init__(self, isolate: Callable[[_TSpec], _TSpec]) -> None:
        """Creates an empty selection with a fresh identifier."""
        self._selection_id = new_planned_run_id()
        self._revision = 0
        self._entries: list[_SelectionEntry[_TSpec]] = []
        self._isolate = isolate

    @property
    def selection_id(self) -> str:
        """Unique identifier of this selection."""
        return self._selection_id

    @property
    def revision(self) -> int:
        """Monotonic mutation revision; incremented on every edit."""
        return self._revision

    def __len__(self) -> int:
        """Returns total entries (selected and deselected)."""
        return len(self._entries)

    def add(self, spec: _TSpec) -> int:
        """Appends a selected entry with a distinct planned ULID Run ID."""
        run_id = new_planned_run_id()
        while any(entry.run_id == run_id for entry in self._entries):
            run_id = new_planned_run_id()
        position = len(self._entries)
        self._entries.append(
            _SelectionEntry(run_id=run_id, selected=True, spec=self._isolate(spec))
        )
        self._revision += 1
        return position

    def add_with_run_id(self, run_id: str, spec: _TSpec) -> int:
        """Appends a selected entry with `run_id`, rejecting duplicates first."""
        if any(entry.run_id == run_id for entry in self._entries):
            raise invalid_selection_params(
                "selection.add",
                f"planned Run ID `{run_id}` is already assigned in this selection",
                "Assign a distinct Run ID to each position in the selection.",
            )
        position = len(self._entries)
        self._entries.append(
            _SelectionEntry(run_id=run_id, selected=True, spec=self._isolate(spec))
        )
        self._revision += 1
        return position

    def remove(self, position: int) -> None:
        """Removes the entry at `position` and bumps `revision`."""
        self._require_index("selection.remove", position)
        del self._entries[position]
        self._revision += 1

    def select(self, position: int) -> None:
        """Marks the entry at `position` as selected and bumps `revision`."""
        entry = self._require_entry("selection.select", position)
        entry.selected = True
        self._revision += 1

    def deselect(self, position: int) -> None:
        """Marks the entry at `position` as deselected and bumps `revision`."""
        entry = self._require_entry("selection.deselect", position)
        entry.selected = False
        self._revision += 1

    def is_selected(self, position: int) -> bool | None:
        """Whether the entry at `position` is currently selected."""
        if position < 0 or position >= len(self._entries):
            return None
        return self._entries[position].selected

    def planned_run_id(self, position: int) -> str | None:
        """Returns the planned Run ID assigned to `position`, if present."""
        if position < 0 or position >= len(self._entries):
            return None
        return self._entries[position].run_id

    def set_effect_approvals(self, position: int, approvals: Iterable[str]) -> None:
        """Replaces isolated Effect approvals for `position` and bumps revision."""
        entry = self._require_entry("selection.set_effect_approvals", position)
        entry.spec = entry.spec.with_effect_approvals(frozenset(approvals))
        self._revision += 1

    def set_credentials(self, position: int, credentials: Mapping[str, str]) -> None:
        """Replaces the isolated credentials map for `position` and bumps `revision`."""
        entry = self._require_entry("selection.set_credentials", position)
        entry.spec = entry.spec.with_credentials(dict(credentials))
        self._revision += 1

    def set_session_name(self, position: int, session_name: str | None) -> None:
        """Replaces the isolated Session name for `position` and bumps `revision`."""
        entry = self._require_entry("selection.set_session_name", position)
        entry.spec = entry.spec.with_session_name(session_name)
        self._revision += 1

    def review(self) -> SelectionReviewSnapshot[_TSpec]:
        """Snapshots all currently selected entries with `(selection_id, revision)`."""
        planned = tuple(
            PlannedEntry(
                position=position,
                run_id=entry.run_id,
                spec=self._isolate(entry.spec),
            )
            for position, entry in enumerate(self._entries)
            if entry.selected
        )
        return SelectionReviewSnapshot(
            selection_id=self._selection_id,
            revision=self._revision,
            planned=planned,
        )

    def verify_review(self, review: SelectionReviewSnapshot[_TSpec]) -> None:
        """Verifies `(selection_id, revision)` and Run ID uniqueness on `review`."""
        verify_review_header(
            self._selection_id,
            self._revision,
            review.selection_id,
            review.revision,
            (entry.run_id for entry in review.planned),
        )

    def _require_index(self, operation: str, position: int) -> None:
        if position < 0 or position >= len(self._entries):
            raise invalid_selection_params(
                operation,
                f"selection position {position} is out of range"
                f" (length {len(self._entries)})",
                "Pass a valid zero-based entry position from this selection.",
            )

    def _require_entry(self, operation: str, position: int) -> _SelectionEntry[_TSpec]:
        self._require_index(operation, position)
        return self._entries[position]


async def dispatch_async_selection(
    planned: Sequence[PlannedEntry[_TSpec]],
    *,
    max_concurrency: int,
    cancel: SelectionCancel | None = None,
    cancelled: Callable[[], bool] | None,
    authorize: Callable[
        [PlannedEntry[_TSpec]], DispatchDecision | Awaitable[DispatchDecision]
    ]
    | None,
    send: Callable[[PlannedEntry[_TSpec], Callable[[], None]], Awaitable[_TRun]],
) -> list[StartRunOutcome[_TRun]]:
    """Dispatches reviewed selection entries asynchronously with bounded concurrency."""
    if not planned:
        return []
    handle = _resolve_cancel(cancel, cancelled)

    async def start_one(entry: PlannedEntry[_TSpec]) -> StartRunOutcome[_TRun]:
        if _is_cancelled(handle, cancelled):
            return StartRunOutcome(
                kind="unsent",
                position=entry.position,
                run_id=entry.run_id,
                reason=UnsentReason.cancelled(),
            )
        if authorize is not None:
            raw_decision = authorize(entry)
            if inspect.isawaitable(raw_decision):
                decision = DispatchDecision.allow()
                with _bind_cancel_scope(handle) as auth_scope:
                    decision = await raw_decision
                if auth_scope.cancelled_caught:
                    return StartRunOutcome(
                        kind="unsent",
                        position=entry.position,
                        run_id=entry.run_id,
                        reason=UnsentReason.cancelled(),
                    )
            else:
                decision = raw_decision
            if not decision.allowed:
                return StartRunOutcome(
                    kind="unsent",
                    position=entry.position,
                    run_id=entry.run_id,
                    reason=decision.reason
                    or UnsentReason.permission_revoked("authorization denied"),
                )
        dispatched = False

        def mark_dispatched() -> None:
            nonlocal dispatched
            dispatched = True

        recorded: list[StartRunOutcome[_TRun]] = []
        with _bind_cancel_scope(handle) as call_scope:
            try:
                run = await send(entry, mark_dispatched)
                recorded.append(
                    StartRunOutcome(
                        kind="started",
                        position=entry.position,
                        run_id=entry.run_id,
                        run=run,
                    )
                )
            except Exception as error:
                kind, reason = classify_start_error(
                    error,
                    dispatched=dispatched,
                    cancelled=_is_cancelled(handle, cancelled),
                )
                recorded.append(
                    StartRunOutcome(
                        kind=kind,
                        position=entry.position,
                        run_id=entry.run_id,
                        reason=reason,
                        error=error,
                    )
                )
        if recorded:
            return recorded[0]
        cancel_error = _client_cancelled_error(
            "the start call was cancelled before completion"
        )
        kind, reason = classify_start_error(
            cancel_error,
            dispatched=dispatched,
            cancelled=call_scope.cancelled_caught or _is_cancelled(handle, cancelled),
        )
        return StartRunOutcome(
            kind=kind,
            position=entry.position,
            run_id=entry.run_id,
            reason=reason,
            error=cancel_error,
        )

    limit = max(1, max_concurrency)
    if limit == 1:
        return [await start_one(entry) for entry in planned]

    results: list[StartRunOutcome[_TRun] | None] = [None] * len(planned)
    limiter = anyio.CapacityLimiter(limit)

    async def run_slot(index: int, entry: PlannedEntry[_TSpec]) -> None:
        if _is_cancelled(handle, cancelled):
            results[index] = StartRunOutcome(
                kind="unsent",
                position=entry.position,
                run_id=entry.run_id,
                reason=UnsentReason.cancelled(),
            )
            return
        acquired = False
        with _bind_cancel_scope(handle) as wait_scope:
            await limiter.acquire()
            acquired = True
        if not acquired:
            if wait_scope.cancelled_caught:
                results[index] = StartRunOutcome(
                    kind="unsent",
                    position=entry.position,
                    run_id=entry.run_id,
                    reason=UnsentReason.cancelled(),
                )
            return
        try:
            results[index] = await start_one(entry)
        finally:
            limiter.release()

    async with anyio.create_task_group() as group:
        for index, entry in enumerate(planned):
            group.start_soon(run_slot, index, entry)

    return [outcome for outcome in results if outcome is not None]


class _InvalidSyncAuthorize(Exception):
    """Sentinel carrying `invalid_params` out of a TaskGroup worker thread."""

    def __init__(self, error: ProgramError) -> None:
        super().__init__(str(error))
        self.error = error


def _first_invalid_sync_authorize(
    group: BaseExceptionGroup[_InvalidSyncAuthorize],
) -> _InvalidSyncAuthorize:
    for exc in group.exceptions:
        if isinstance(exc, _InvalidSyncAuthorize):
            return exc
        return _first_invalid_sync_authorize(exc)
    message = "invariant: matched BaseExceptionGroup is non-empty"
    raise RuntimeError(message)


def dispatch_sync_selection(
    loop: PrivateLoop,
    planned: Sequence[PlannedEntry[_TSpec]],
    *,
    max_concurrency: int,
    cancel: SelectionCancel | None = None,
    cancelled: Callable[[], bool] | None,
    authorize: (
        Callable[[PlannedEntry[_TSpec]], DispatchDecision | Awaitable[DispatchDecision]]
        | None
    ),
    send: Callable[[PlannedEntry[_TSpec], Callable[[], None]], Awaitable[_TRun]],
    sync_caller: str = "RunSelection.start",
    async_caller: str = "AsyncRunSelection",
    closed_operation: str = "run.start",
) -> list[StartRunOutcome[_TRun]]:
    """Dispatches reviewed selection entries synchronously via `PrivateLoop`."""
    if authorize is not None and inspect.iscoroutinefunction(authorize):
        raise invalid_selection_params(
            "selection.start",
            f"sync `{sync_caller}` received an async `authorize` callback",
            f"Return a `DispatchDecision` sync, or use `{async_caller}`.",
        )
    if not planned:
        return []
    handle = _resolve_cancel(cancel, cancelled)
    if handle is not None and handle.is_cancelled:
        return [
            StartRunOutcome(
                kind="unsent",
                position=entry.position,
                run_id=entry.run_id,
                reason=UnsentReason.cancelled(),
            )
            for entry in planned
        ]

    async_authorize: (
        Callable[[PlannedEntry[_TSpec]], Awaitable[DispatchDecision]] | None
    ) = None
    if authorize is not None:
        sync_authorize = authorize

        def _run_sync_authorize(entry: PlannedEntry[_TSpec]) -> DispatchDecision:
            decision = sync_authorize(entry)
            if inspect.isawaitable(decision):
                if inspect.iscoroutine(decision):
                    decision.close()
                raise _InvalidSyncAuthorize(
                    invalid_selection_params(
                        "selection.start",
                        f"sync `{sync_caller}` received an async `authorize` callback",
                        f"Return a `DispatchDecision` sync, or use `{async_caller}`.",
                    )
                )
            return decision

        async def _authorize_in_thread(
            entry: PlannedEntry[_TSpec],
        ) -> DispatchDecision:
            return await anyio.to_thread.run_sync(
                _run_sync_authorize, entry, abandon_on_cancel=True
            )

        async_authorize = _authorize_in_thread

    async def _run() -> list[StartRunOutcome[_TRun]]:
        return await dispatch_async_selection(
            planned,
            max_concurrency=max_concurrency,
            cancel=cancel,
            cancelled=cancelled,
            authorize=async_authorize,
            send=send,
        )

    try:
        return loop.call(_run)
    except _InvalidSyncAuthorize as invalid:
        raise invalid.error from None
    except BaseExceptionGroup as group:
        matched, rest = group.split(_InvalidSyncAuthorize)
        if matched is not None and rest is None:
            raise _first_invalid_sync_authorize(matched).error from None
        raise
    except LoopStopped:
        if _is_cancelled(handle, cancelled):
            return [
                StartRunOutcome(
                    kind="unsent",
                    position=entry.position,
                    run_id=entry.run_id,
                    reason=UnsentReason.cancelled(),
                )
                for entry in planned
            ]
        return [
            StartRunOutcome(
                kind="unsent",
                position=entry.position,
                run_id=entry.run_id,
                reason=None,
                error=closed_error(closed_operation),
            )
            for entry in planned
        ]


class _CommonStartKwargs(TypedDict):
    run_id: str
    tags: tuple[str, ...] | None
    limits: Limits | None
    settings: RunSettings | None
    recording: Recording | None
    timeout: timedelta | NotGiven | None
    group_member: str | None
    resend: bool
    dispatch_timeout: timedelta | None
    on_dispatch: Callable[[], None]


@dataclass(frozen=True, slots=True)
class _RecipeStartSpec:
    recipe: str
    detached: bool
    common: _CommonStartKwargs


@dataclass(frozen=True, slots=True)
class _CatalogStartSpec:
    target: CatalogTarget
    detached: bool
    common: _CommonStartKwargs


@dataclass(frozen=True, slots=True)
class _DriverStartSpec:
    plan: str | None
    accept_plugin_change: tuple[str, ...] | None
    common: _CommonStartKwargs


def _start_call_spec(
    entry: PlannedRun,
    opts: StartSelectionOptions,
    on_dispatch: Callable[[], None],
) -> _RecipeStartSpec | _CatalogStartSpec | _DriverStartSpec:
    spec = entry.spec
    common: _CommonStartKwargs = {
        "run_id": entry.run_id,
        "tags": spec.tags,
        "limits": spec.limits,
        "settings": spec.settings,
        "recording": spec.recording,
        "timeout": spec.timeout,
        "group_member": spec.group_member,
        "resend": False,
        "dispatch_timeout": opts.dispatch_timeout,
        "on_dispatch": on_dispatch,
    }
    if spec.kind == "recipe":
        if spec.recipe is None:
            raise invalid_selection_params(
                "selection.start",
                "recipe entry is missing its recipe name or path",
                "Use `SelectedRunSpec.recipe_run(recipe)` for recipes.",
            )
        return _RecipeStartSpec(
            recipe=spec.recipe, detached=spec.detached, common=common
        )
    if spec.kind == "catalog_run":
        if spec.target is None:
            raise invalid_selection_params(
                "selection.start",
                "catalog Run entry is missing its target",
                "Use `SelectedRunSpec.catalog_run(target)` for catalog Runs.",
            )
        return _CatalogStartSpec(
            target=spec.target, detached=spec.detached, common=common
        )
    return _DriverStartSpec(
        plan=spec.plan,
        accept_plugin_change=spec.accept_plugin_change or None,
        common=common,
    )


async def _send_async_run_start(
    connection: AsyncConnection,
    entry: PlannedRun,
    opts: StartSelectionOptions,
    on_dispatch: Callable[[], None],
) -> AsyncRun:
    call = _start_call_spec(entry, opts, on_dispatch)
    if isinstance(call, _RecipeStartSpec):
        return await connection.start_recipe(
            call.recipe, detached=call.detached, **call.common
        )
    if isinstance(call, _CatalogStartSpec):
        return await connection.start_catalog_run(
            call.target, detached=call.detached, **call.common
        )
    return await connection.start(
        plan=call.plan,
        accept_plugin_change=call.accept_plugin_change,
        **call.common,
    )


class AsyncRunSelection(BaseSelection[SelectedRunSpec]):
    """Async editable selection of independent Runs reviewed before dispatch."""

    def __init__(self) -> None:
        """Creates an empty async Run selection."""
        super().__init__(_isolate_run_spec)

    async def start(
        self,
        review: SelectionReview,
        connection: AsyncConnection,
        options: StartSelectionOptions | None = None,
    ) -> list[StartRunOutcome[AsyncRun]]:
        """Starts every selected Run in `review` with `resend=False`."""
        self.verify_review(review)
        opts = StartSelectionOptions() if options is None else options

        async def send_one(
            entry: PlannedRun, on_dispatch: Callable[[], None]
        ) -> AsyncRun:
            return await _send_async_run_start(connection, entry, opts, on_dispatch)

        return await dispatch_async_selection(
            review.planned,
            max_concurrency=opts.max_concurrency,
            cancel=opts.cancel,
            cancelled=opts.cancelled,
            authorize=opts.authorize,
            send=send_one,
        )


class RunSelection(BaseSelection[SelectedRunSpec]):
    """Sync editable selection of independent Runs reviewed before dispatch."""

    def __init__(self) -> None:
        """Creates an empty sync Run selection."""
        super().__init__(_isolate_run_spec)

    def start(
        self,
        review: SelectionReview,
        connection: Connection,
        options: StartSelectionOptions | None = None,
    ) -> list[StartRunOutcome[Run]]:
        """Starts every selected Run in `review` with `resend=False`."""
        self.verify_review(review)
        opts = StartSelectionOptions() if options is None else options
        loop, client = sync_connection_parts(connection)
        async_connection = AsyncConnection(client)

        async def send_one(entry: PlannedRun, on_dispatch: Callable[[], None]) -> Run:
            async_run = await _send_async_run_start(
                async_connection, entry, opts, on_dispatch
            )
            return Run(loop, async_run)

        return dispatch_sync_selection(
            loop,
            review.planned,
            max_concurrency=opts.max_concurrency,
            cancel=opts.cancel,
            cancelled=opts.cancelled,
            authorize=opts.authorize,
            send=send_one,
        )

"""Multi-Run planning, review, start, inspect, stop, and Needs you (ADR 0081).

Composes existing catalog operations (`run.start`, `recipe.start`,
`catalog_run.start`, `run.list`, `run.report`, `run.stop`) without automatic
transport retries on selected starts/stops or leaking inaccessible Run results.
"""

from __future__ import annotations

import copy
import inspect
import os
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass, field, replace
from datetime import datetime, timedelta
from typing import TYPE_CHECKING, Generic, Literal, Protocol, Self, TypeVar

import anyio

from goodfetch_collie_client.caller import result_of
from goodfetch_collie_client.generated.errors import (
    CallCancelledError,
    ConnectionLostError,
    DeadlineExceededError,
    ProgramError,
)
from goodfetch_collie_client.goodfetch_error import (
    GoodfetchError,
    is_engine_reply_error,
)
from goodfetch_collie_client.handle import NotGiven, not_given

if TYPE_CHECKING:
    from collections.abc import Awaitable, Callable, Iterable, Mapping, Sequence

    from goodfetch_collie_client.connection_type import AsyncConnection, Connection
    from goodfetch_collie_client.generated.models import (
        NeedsYouItem,
        Recording,
        RunIndexRow,
        RunReport,
    )
    from goodfetch_collie_client.generated.settings import RunSettings
    from goodfetch_collie_client.handlerless import CatalogTarget
    from goodfetch_collie_client.limits import Limits
    from goodfetch_collie_client.run import AsyncRun, Run

_AUTHORIZATION_CODES = frozenset(
    {"token_not_authorized", "unauthorized", "permission_denied"}
)
_REFUSAL_CODES = frozenset({"run_conflict", "run_not_found"}) | _AUTHORIZATION_CODES

_TItem = TypeVar("_TItem", bound="NeedsYouItem")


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


def _is_authorization_refusal(error: BaseException) -> bool:
    return isinstance(error, GoodfetchError) and error.code in _AUTHORIZATION_CODES


def _is_stop_uncertain(error: BaseException) -> bool:
    return isinstance(
        error,
        (ConnectionLostError, DeadlineExceededError, CallCancelledError),
    )


def _is_stop_refusal(error: BaseException) -> bool:
    return isinstance(error, GoodfetchError) and error.code in _REFUSAL_CODES


def _target_of(entry: str | StopRunTarget) -> StopRunTarget:
    return StopRunTarget(run_id=entry) if isinstance(entry, str) else entry


async def async_inspect_runs(
    connection: AsyncConnection,
    run_ids: Sequence[str],
    *,
    include_report: bool = False,
    cancelled: Callable[[], bool] | None = None,
) -> list[InspectRunOutcome]:
    """Inspects each Run ID via an authorized `run.list` (`run_ids`) lookup.

    Preserves `missing` and `erased` rows and reports `lifecycle`, `verdict`,
    and `completeness` separately with zero Run starts. Empty input sends
    zero wire calls.
    """
    if not run_ids:
        return []
    if cancelled is not None and cancelled():
        return [
            InspectRunOutcome(kind="cancelled", run_id=run_id) for run_id in run_ids
        ]

    from goodfetch_collie_client.generated.models import Lifecycle, RunList

    try:
        raw = await connection.call("run.list", {"run_ids": list(run_ids)})
        listed = result_of(RunList, raw)
        rows_by_id = {row.run_id.root: row for row in listed.runs}
    except Exception as error:
        if cancelled is not None and cancelled():
            return [
                InspectRunOutcome(kind="cancelled", run_id=run_id, error=error)
                for run_id in run_ids
            ]
        if _is_authorization_refusal(error):
            return [
                InspectRunOutcome(kind="denied", run_id=run_id, error=error)
                for run_id in run_ids
            ]
        return [
            InspectRunOutcome(kind="failed", run_id=run_id, error=error)
            for run_id in run_ids
        ]

    outcomes: list[InspectRunOutcome] = []
    for run_id in run_ids:
        if cancelled is not None and cancelled():
            outcomes.append(InspectRunOutcome(kind="cancelled", run_id=run_id))
            continue
        row = rows_by_id.get(run_id)
        if row is None:
            outcomes.append(InspectRunOutcome(kind="not_found", run_id=run_id))
            continue
        if not include_report or row.lifecycle == Lifecycle.running:
            outcomes.append(InspectRunOutcome(kind="inspected", run_id=run_id, row=row))
            continue
        view = await connection.open_run(run_id)
        try:
            report = await view.report()
            outcomes.append(
                InspectRunOutcome(
                    kind="inspected", run_id=run_id, row=row, report=report
                )
            )
        except Exception as report_error:
            if cancelled is not None and cancelled():
                outcomes.append(
                    InspectRunOutcome(
                        kind="cancelled", run_id=run_id, error=report_error
                    )
                )
            elif _is_authorization_refusal(report_error):
                outcomes.append(
                    InspectRunOutcome(kind="denied", run_id=run_id, error=report_error)
                )
            else:
                outcomes.append(
                    InspectRunOutcome(
                        kind="inspected",
                        run_id=run_id,
                        row=row,
                        error=report_error,
                    )
                )
        finally:
            await view.close()
    return outcomes


def inspect_runs(
    connection: Connection,
    run_ids: Sequence[str],
    *,
    include_report: bool = False,
    cancelled: Callable[[], bool] | None = None,
) -> list[InspectRunOutcome]:
    """Sync twin of `async_inspect_runs`."""
    if not run_ids:
        return []
    if cancelled is not None and cancelled():
        return [
            InspectRunOutcome(kind="cancelled", run_id=run_id) for run_id in run_ids
        ]

    from goodfetch_collie_client.generated.models import Lifecycle, RunList

    try:
        raw = connection.call("run.list", {"run_ids": list(run_ids)})
        listed = result_of(RunList, raw)
        rows_by_id = {row.run_id.root: row for row in listed.runs}
    except Exception as error:
        if cancelled is not None and cancelled():
            return [
                InspectRunOutcome(kind="cancelled", run_id=run_id, error=error)
                for run_id in run_ids
            ]
        if _is_authorization_refusal(error):
            return [
                InspectRunOutcome(kind="denied", run_id=run_id, error=error)
                for run_id in run_ids
            ]
        return [
            InspectRunOutcome(kind="failed", run_id=run_id, error=error)
            for run_id in run_ids
        ]

    outcomes: list[InspectRunOutcome] = []
    for run_id in run_ids:
        if cancelled is not None and cancelled():
            outcomes.append(InspectRunOutcome(kind="cancelled", run_id=run_id))
            continue
        row = rows_by_id.get(run_id)
        if row is None:
            outcomes.append(InspectRunOutcome(kind="not_found", run_id=run_id))
            continue
        if not include_report or row.lifecycle == Lifecycle.running:
            outcomes.append(InspectRunOutcome(kind="inspected", run_id=run_id, row=row))
            continue
        view = connection.open_run(run_id)
        try:
            report = view.report()
            outcomes.append(
                InspectRunOutcome(
                    kind="inspected", run_id=run_id, row=row, report=report
                )
            )
        except Exception as report_error:
            if cancelled is not None and cancelled():
                outcomes.append(
                    InspectRunOutcome(
                        kind="cancelled", run_id=run_id, error=report_error
                    )
                )
            elif _is_authorization_refusal(report_error):
                outcomes.append(
                    InspectRunOutcome(kind="denied", run_id=run_id, error=report_error)
                )
            else:
                outcomes.append(
                    InspectRunOutcome(
                        kind="inspected",
                        run_id=run_id,
                        row=row,
                        error=report_error,
                    )
                )
        finally:
            view.close()
    return outcomes


async def async_stop_runs(
    connection: AsyncConnection,
    targets: Sequence[str | StopRunTarget],
    *,
    cancelled: Callable[[], bool] | None = None,
) -> list[StopRunOutcome]:
    """Stops each selected Run with `resend=False` and optional continuity check.

    When `cancelled()` turns true midway, remaining targets are reported as
    `unsent` without wire sends; zero starts and zero retries are issued.
    """
    if not targets:
        return []
    outcomes: list[StopRunOutcome] = []
    for entry in targets:
        target = _target_of(entry)
        if cancelled is not None and cancelled():
            outcomes.append(StopRunOutcome(kind="unsent", run_id=target.run_id))
            continue
        view = await connection.open_run(target.run_id)
        try:
            report = await view.stop(
                timeout=target.timeout,
                expected_instance=target.expected_instance,
                resend=False,
            )
            outcomes.append(
                StopRunOutcome(kind="stopped", run_id=target.run_id, report=report)
            )
        except Exception as error:
            if _is_stop_uncertain(error):
                outcomes.append(
                    StopRunOutcome(kind="uncertain", run_id=target.run_id, error=error)
                )
            elif _is_stop_refusal(error):
                outcomes.append(
                    StopRunOutcome(
                        kind="refused",
                        run_id=target.run_id,
                        error=error,
                        continuity_failed=(
                            isinstance(error, GoodfetchError)
                            and error.code == "run_conflict"
                        ),
                    )
                )
            else:
                outcomes.append(
                    StopRunOutcome(kind="failed", run_id=target.run_id, error=error)
                )
        finally:
            await view.close()
    return outcomes


def stop_runs(
    connection: Connection,
    targets: Sequence[str | StopRunTarget],
    *,
    cancelled: Callable[[], bool] | None = None,
) -> list[StopRunOutcome]:
    """Sync twin of `async_stop_runs`."""
    if not targets:
        return []
    outcomes: list[StopRunOutcome] = []
    for entry in targets:
        target = _target_of(entry)
        if cancelled is not None and cancelled():
            outcomes.append(StopRunOutcome(kind="unsent", run_id=target.run_id))
            continue
        view = connection.open_run(target.run_id)
        try:
            report = view.stop(
                timeout=target.timeout,
                expected_instance=target.expected_instance,
                resend=False,
            )
            outcomes.append(
                StopRunOutcome(kind="stopped", run_id=target.run_id, report=report)
            )
        except Exception as error:
            if _is_stop_uncertain(error):
                outcomes.append(
                    StopRunOutcome(kind="uncertain", run_id=target.run_id, error=error)
                )
            elif _is_stop_refusal(error):
                outcomes.append(
                    StopRunOutcome(
                        kind="refused",
                        run_id=target.run_id,
                        error=error,
                        continuity_failed=(
                            isinstance(error, GoodfetchError)
                            and error.code == "run_conflict"
                        ),
                    )
                )
            else:
                outcomes.append(
                    StopRunOutcome(kind="failed", run_id=target.run_id, error=error)
                )
        finally:
            view.close()
    return outcomes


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
    return ProgramError(
        message,
        code="invalid_params",
        group="program",
        retryable=False,
        operation=operation,
        fix=fix,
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


_LOCAL_INVALID_INPUT_CODES = frozenset(
    {
        "setting_invalid",
        "setting_not_applicable",
        "recording_invalid",
        "invalid_params",
        "label_unhandled",
        "label_unknown",
        "payload_invalid",
        "crawl_not_importable",
        "edge_handlers_unsupported",
    }
)


def classify_start_error(
    error: BaseException,
    *,
    dispatched: bool,
    cancelled: bool,
) -> tuple[Literal["unsent", "refused", "uncertain"], UnsentReason | None]:
    """Classifies a failed start call by error code, `waited_for`, and dispatch."""
    if isinstance(error, GoodfetchError):
        if error.code == "connection_overloaded":
            return ("unsent", UnsentReason.overloaded())
        if error.code == "deadline_exceeded":
            waited_for = error.details.get("waited_for")
            if waited_for in {"calls_in_flight", "hello"}:
                return ("unsent", UnsentReason.queue_expired(str(waited_for)))
        from_engine = is_engine_reply_error(error)
        if (
            not from_engine
            and not dispatched
            and error.code in _LOCAL_INVALID_INPUT_CODES
        ):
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

    async def start_one(entry: PlannedEntry[_TSpec]) -> StartRunOutcome[_TRun]:
        if cancelled is not None and cancelled():
            return StartRunOutcome(
                kind="unsent",
                position=entry.position,
                run_id=entry.run_id,
                reason=UnsentReason.cancelled(),
            )
        if authorize is not None:
            raw_decision = authorize(entry)
            decision = (
                await raw_decision
                if inspect.isawaitable(raw_decision)
                else raw_decision
            )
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

        try:
            run = await send(entry, mark_dispatched)
            return StartRunOutcome(
                kind="started",
                position=entry.position,
                run_id=entry.run_id,
                run=run,
            )
        except Exception as error:
            kind, reason = classify_start_error(
                error,
                dispatched=dispatched,
                cancelled=cancelled is not None and cancelled(),
            )
            return StartRunOutcome(
                kind=kind,
                position=entry.position,
                run_id=entry.run_id,
                reason=reason,
                error=error,
            )

    limit = max(1, max_concurrency)
    if limit == 1:
        return [await start_one(entry) for entry in planned]

    results: list[StartRunOutcome[_TRun] | None] = [None] * len(planned)
    limiter = anyio.CapacityLimiter(limit)

    async def run_slot(index: int, entry: PlannedEntry[_TSpec]) -> None:
        async with limiter:
            results[index] = await start_one(entry)

    async with anyio.create_task_group() as group:
        for index, entry in enumerate(planned):
            group.start_soon(run_slot, index, entry)

    return [outcome for outcome in results if outcome is not None]


def dispatch_sync_selection(
    planned: Sequence[PlannedEntry[_TSpec]],
    *,
    max_concurrency: int,
    cancelled: Callable[[], bool] | None,
    authorize: Callable[[PlannedEntry[_TSpec]], DispatchDecision] | None,
    send: Callable[[PlannedEntry[_TSpec], Callable[[], None]], _TRun],
) -> list[StartRunOutcome[_TRun]]:
    """Dispatches reviewed selection entries synchronously with bounded concurrency."""
    if not planned:
        return []

    def start_one(entry: PlannedEntry[_TSpec]) -> StartRunOutcome[_TRun]:
        if cancelled is not None and cancelled():
            return StartRunOutcome(
                kind="unsent",
                position=entry.position,
                run_id=entry.run_id,
                reason=UnsentReason.cancelled(),
            )
        if authorize is not None:
            decision = authorize(entry)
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

        try:
            run = send(entry, mark_dispatched)
            return StartRunOutcome(
                kind="started",
                position=entry.position,
                run_id=entry.run_id,
                run=run,
            )
        except Exception as error:
            kind, reason = classify_start_error(
                error,
                dispatched=dispatched,
                cancelled=cancelled is not None and cancelled(),
            )
            return StartRunOutcome(
                kind=kind,
                position=entry.position,
                run_id=entry.run_id,
                reason=reason,
                error=error,
            )

    limit = max(1, max_concurrency)
    if limit == 1:
        return [start_one(entry) for entry in planned]

    with ThreadPoolExecutor(max_workers=min(limit, len(planned))) as pool:
        return list(pool.map(start_one, planned))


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
            spec = entry.spec
            if spec.kind == "recipe":
                if spec.recipe is None:
                    raise invalid_selection_params(
                        "selection.start",
                        "recipe entry is missing its recipe name or path",
                        "Use `SelectedRunSpec.recipe_run(recipe)` for recipes.",
                    )
                return await connection.start_recipe(
                    spec.recipe,
                    run_id=entry.run_id,
                    tags=spec.tags,
                    limits=spec.limits,
                    settings=spec.settings,
                    recording=spec.recording,
                    timeout=spec.timeout,
                    detached=spec.detached,
                    group_member=spec.group_member,
                    resend=False,
                    dispatch_timeout=opts.dispatch_timeout,
                    on_dispatch=on_dispatch,
                )
            if spec.kind == "catalog_run":
                if spec.target is None:
                    raise invalid_selection_params(
                        "selection.start",
                        "catalog Run entry is missing its target",
                        "Use `SelectedRunSpec.catalog_run(target)` for catalog Runs.",
                    )
                return await connection.start_catalog_run(
                    spec.target,
                    run_id=entry.run_id,
                    tags=spec.tags,
                    limits=spec.limits,
                    settings=spec.settings,
                    recording=spec.recording,
                    timeout=spec.timeout,
                    detached=spec.detached,
                    group_member=spec.group_member,
                    resend=False,
                    dispatch_timeout=opts.dispatch_timeout,
                    on_dispatch=on_dispatch,
                )
            return await connection.start(
                run_id=entry.run_id,
                tags=spec.tags,
                limits=spec.limits,
                settings=spec.settings,
                timeout=spec.timeout,
                plan=spec.plan,
                recording=spec.recording,
                accept_plugin_change=spec.accept_plugin_change or None,
                group_member=spec.group_member,
                resend=False,
                dispatch_timeout=opts.dispatch_timeout,
                on_dispatch=on_dispatch,
            )

        return await dispatch_async_selection(
            review.planned,
            max_concurrency=opts.max_concurrency,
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

        def sync_authorize(entry: PlannedRun) -> DispatchDecision:
            if opts.authorize is None:
                return DispatchDecision.allow()
            decision = opts.authorize(entry)
            if inspect.isawaitable(decision):
                raise invalid_selection_params(
                    "selection.start",
                    "sync `RunSelection.start` received an async `authorize` callback",
                    "Return a `DispatchDecision` sync, or use `AsyncRunSelection`.",
                )
            return decision

        def send_one(entry: PlannedRun, on_dispatch: Callable[[], None]) -> Run:
            spec = entry.spec
            if spec.kind == "recipe":
                if spec.recipe is None:
                    raise invalid_selection_params(
                        "selection.start",
                        "recipe entry is missing its recipe name or path",
                        "Use `SelectedRunSpec.recipe_run(recipe)` for recipes.",
                    )
                return connection.start_recipe(
                    spec.recipe,
                    run_id=entry.run_id,
                    tags=spec.tags,
                    limits=spec.limits,
                    settings=spec.settings,
                    recording=spec.recording,
                    timeout=spec.timeout,
                    detached=spec.detached,
                    group_member=spec.group_member,
                    resend=False,
                    dispatch_timeout=opts.dispatch_timeout,
                    on_dispatch=on_dispatch,
                )
            if spec.kind == "catalog_run":
                if spec.target is None:
                    raise invalid_selection_params(
                        "selection.start",
                        "catalog Run entry is missing its target",
                        "Use `SelectedRunSpec.catalog_run(target)` for catalog Runs.",
                    )
                return connection.start_catalog_run(
                    spec.target,
                    run_id=entry.run_id,
                    tags=spec.tags,
                    limits=spec.limits,
                    settings=spec.settings,
                    recording=spec.recording,
                    timeout=spec.timeout,
                    detached=spec.detached,
                    group_member=spec.group_member,
                    resend=False,
                    dispatch_timeout=opts.dispatch_timeout,
                    on_dispatch=on_dispatch,
                )
            return connection.start(
                run_id=entry.run_id,
                tags=spec.tags,
                limits=spec.limits,
                settings=spec.settings,
                timeout=spec.timeout,
                plan=spec.plan,
                recording=spec.recording,
                accept_plugin_change=spec.accept_plugin_change or None,
                group_member=spec.group_member,
                resend=False,
                dispatch_timeout=opts.dispatch_timeout,
                on_dispatch=on_dispatch,
            )

        return dispatch_sync_selection(
            review.planned,
            max_concurrency=opts.max_concurrency,
            cancelled=opts.cancelled,
            authorize=None if opts.authorize is None else sync_authorize,
            send=send_one,
        )

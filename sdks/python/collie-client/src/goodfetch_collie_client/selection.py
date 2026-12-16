"""Multi-Run inspection, stopping, and Needs you ordering (ADR 0081, #4833).

Composes existing catalog operations (`run.list`, `run.report`, `run.stop`)
without automatic transport retries on selected stops or leaking inaccessible
Run results.
"""

from __future__ import annotations

from dataclasses import dataclass
from datetime import datetime
from typing import TYPE_CHECKING, Literal, TypeVar

from goodfetch_collie_client.caller import result_of
from goodfetch_collie_client.generated.errors import (
    CallCancelledError,
    ConnectionLostError,
    DeadlineExceededError,
)
from goodfetch_collie_client.goodfetch_error import GoodfetchError

if TYPE_CHECKING:
    from collections.abc import Callable, Sequence

    from goodfetch_collie_client.connection_type import AsyncConnection, Connection
    from goodfetch_collie_client.generated.models import (
        NeedsYouItem,
        RunIndexRow,
        RunReport,
    )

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

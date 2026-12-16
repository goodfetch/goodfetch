"""Indexed batch execution and delivery-cursor resume (`batch.*`, spec #4753).

`AsyncFoxhound.start_batch` and `Foxhound.start_batch` open an `AsyncBatchRun`
or sync `BatchRun` with an immutable `InputPosition` per accepted input.
`AsyncFoxhound.open_batch` and `Foxhound.open_batch` open a read-only
`AsyncBatchView` or sync `BatchView` with no round trip and no writer lock
(ADR 0103, #4819, #4820). TypeScript's `batch.ts` and Rust's `batch.rs` are
its twins.
"""

from __future__ import annotations

import functools
from typing import TYPE_CHECKING, Any, cast

from goodfetch_collie_client._followed import PagedReading
from goodfetch_collie_client.caller import result_of
from goodfetch_collie_client.connection import closed_error
from goodfetch_collie_client.generated.models import (
    Lifecycle,
    Product,
    RecordingMode,
    RunFinishParams,
    RunId,
    RunInstance,
    RunParams,
    RunProgressParams,
    RunStarted,
    RunStopParams,
    StartedAs,
)
from goodfetch_collie_client.handle import NotGiven, not_given, timeout_of
from goodfetch_collie_client.limits import limit_list
from goodfetch_collie_client.listeners import spawner
from goodfetch_collie_client.markers import (
    warn_deprecated_settings,
    warn_entry,
    warn_experimental,
)
from goodfetch_collie_client.portal import LoopStopped
from goodfetch_collie_client.run import AsyncRun, Run
from goodfetch_collie_client.run_view import AsyncRunView, RunView
from goodfetch_collie_client.sequence import AsyncSequence, Sequence
from goodfetch_collie_client.settings import settings_on_wire

from goodfetch_foxhound.generated.models import (
    BatchAppended,
    BatchAppendParams,
    BatchDeliveriesPage,
    BatchDeliverParams,
    BatchInput,
    BatchInputReceipt,
    BatchRetried,
    BatchRetryParams,
    BatchSnapshotPage,
    BatchSnapshotParams,
    BatchStarted,
    BatchStartParams,
    CrawlExtraction,
    CrawlRunProgress,
    CrawlRunReport,
    DeliveryCursor,
    InputPosition,
)
from goodfetch_foxhound.generated.operations import (
    DEPRECATED_OPERATIONS,
    EXPERIMENTAL_OPERATIONS,
)
from goodfetch_foxhound.generated.settings import (
    DEPRECATED_SETTINGS as FOXHOUND_DEPRECATED_SETTINGS,
)

if TYPE_CHECKING:
    import os
    from collections.abc import Awaitable, Callable, Iterable
    from datetime import timedelta

    from goodfetch_collie_client.connection import ClientConnection
    from goodfetch_collie_client.generated.models import Recording
    from goodfetch_collie_client.limits import Limits
    from goodfetch_collie_client.portal import PrivateLoop
    from pydantic import BaseModel

    from goodfetch_foxhound.generated.settings import CrawlSettings

__all__ = [
    "AsyncBatchRun",
    "AsyncBatchView",
    "BatchRun",
    "BatchView",
]


def _normalize_input(item: BatchInput | str) -> BatchInput:
    return BatchInput(url=item) if isinstance(item, str) else item


def _normalize_position(position: InputPosition | int) -> InputPosition:
    return position if isinstance(position, InputPosition) else InputPosition(position)


def _normalize_cursor(cursor: DeliveryCursor | str) -> DeliveryCursor:
    return cursor if isinstance(cursor, DeliveryCursor) else DeliveryCursor(cursor)


def _deliver_params(
    run_id: RunId,
    *,
    after: DeliveryCursor | str | None,
    limit: int | None,
    max_bytes: int | None,
    wait: bool,
) -> BatchDeliverParams:
    fields: dict[str, Any] = {"run_id": run_id}
    if after is not None:
        fields["after"] = _normalize_cursor(after)
    if limit is not None:
        fields["limit"] = limit
    if max_bytes is not None:
        fields["max_bytes"] = max_bytes
    if wait:
        fields["wait"] = True
    return BatchDeliverParams.model_construct(None, **fields)


def _snapshot_params(
    run_id: RunId,
    *,
    through_delivery: int | None,
    through_digest: str | None,
    through_positions: int | None,
    after_position: InputPosition | int | None,
    continue_from: BatchSnapshotPage | None,
    limit: int | None,
    max_bytes: int | None,
) -> BatchSnapshotParams:
    fields: dict[str, Any] = {"run_id": run_id}
    delivery = (
        through_delivery
        if through_delivery is not None
        else (None if continue_from is None else continue_from.through_delivery)
    )
    digest = (
        through_digest
        if through_digest is not None
        else (None if continue_from is None else continue_from.through_digest)
    )
    positions = (
        through_positions
        if through_positions is not None
        else (None if continue_from is None else continue_from.total_positions)
    )
    after = (
        _normalize_position(after_position)
        if after_position is not None
        else (None if continue_from is None else continue_from.next_after_position)
    )
    if delivery is not None:
        fields["through_delivery"] = delivery
    if digest is not None:
        fields["through_digest"] = digest
    if positions is not None:
        fields["through_positions"] = positions
    if after is not None:
        fields["after_position"] = after
    if limit is not None:
        fields["limit"] = limit
    if max_bytes is not None:
        fields["max_bytes"] = max_bytes
    return BatchSnapshotParams.model_construct(None, **fields)


async def _read_deliveries(
    send: Callable[[str, BaseModel], Awaitable[object]],
    run_id: RunId,
    *,
    after: DeliveryCursor | str | None,
    limit: int | None,
    max_bytes: int | None,
    wait: bool,
) -> BatchDeliveriesPage:
    warn_entry("batch.deliver", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
    params = _deliver_params(
        run_id, after=after, limit=limit, max_bytes=max_bytes, wait=wait
    )
    return result_of(BatchDeliveriesPage, await send("batch.deliver", params))


async def _read_snapshot(
    send: Callable[[str, BaseModel], Awaitable[object]],
    run_id: RunId,
    *,
    through_delivery: int | None,
    through_digest: str | None,
    through_positions: int | None,
    after_position: InputPosition | int | None,
    continue_from: BatchSnapshotPage | None,
    limit: int | None,
    max_bytes: int | None,
) -> BatchSnapshotPage:
    warn_entry("batch.snapshot", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
    params = _snapshot_params(
        run_id,
        through_delivery=through_delivery,
        through_digest=through_digest,
        through_positions=through_positions,
        after_position=after_position,
        continue_from=continue_from,
        limit=limit,
        max_bytes=max_bytes,
    )
    return result_of(BatchSnapshotPage, await send("batch.snapshot", params))


def _finish_params(
    run_id: RunId, timeout: timedelta | NotGiven | None
) -> RunFinishParams:
    params = RunFinishParams(run_id=run_id)
    if not isinstance(timeout, NotGiven):
        params.timeout = timeout_of(timeout, "timeout.run")
    return params


def _stop_params(
    run_id: RunId,
    timeout: timedelta | NotGiven | None,
    *,
    expected_instance: str | NotGiven | None = not_given,
) -> RunStopParams:
    params = RunStopParams(run_id=run_id)
    if not isinstance(timeout, NotGiven):
        params.timeout = timeout_of(timeout, "timeout.close")
    if not isinstance(expected_instance, NotGiven):
        params.expected_instance = (
            None if expected_instance is None else RunInstance(expected_instance)
        )
    return params


async def async_start_batch(
    connection: ClientConnection,
    inputs: Iterable[BatchInput | str],
    *,
    run_id: str | None = None,
    checkpoint: str | os.PathLike[str] | None = None,
    tags: Iterable[str] | None = None,
    extraction: CrawlExtraction | None = None,
    limits: Limits | None = None,
    timeout: timedelta | NotGiven | None = not_given,
    settings: CrawlSettings | None = None,
    recording: Recording | None = None,
    detached: bool = False,
) -> AsyncBatchRun:
    """Sends `batch.start` on `connection` and returns an `AsyncBatchRun`."""
    warn_entry("batch.start", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
    warn_deprecated_settings(settings, FOXHOUND_DEPRECATED_SETTINGS)
    connection.ensure_owner("batch.start")
    params_fields: dict[str, Any] = {
        "inputs": [_normalize_input(item) for item in inputs]
    }
    if run_id is not None:
        params_fields["run_id"] = run_id
    if checkpoint is not None:
        params_fields["checkpoint"] = str(checkpoint)
    if tags is not None:
        params_fields["tags"] = list(tags)
    if extraction is not None:
        params_fields["extraction"] = extraction
    run_limits = limit_list(limits)
    if run_limits:
        params_fields["limits"] = run_limits
    if not isinstance(timeout, NotGiven):
        params_fields["timeout"] = timeout_of(timeout, "timeout.run")
    if settings is not None:
        params_fields["settings"] = settings_on_wire(settings)
    prepared_recording, recording_bytes = await connection.prepare_recording(recording)
    record_path: str | None = None
    if prepared_recording is not None:
        params_fields["recording"] = prepared_recording
        if prepared_recording.mode == RecordingMode.record:
            record_path = prepared_recording.path
    if recording_bytes is not None:
        params_fields["recording_bytes"] = recording_bytes
    project = connection.project
    if project is not None:
        params_fields["project"] = project
    if detached:
        params_fields["detached"] = True
    params = BatchStartParams.model_construct(None, **params_fields)

    started_box: list[BatchStarted] = []

    async def _send_start() -> RunStarted:
        raw = await connection.call("batch.start", params)
        started = result_of(BatchStarted, raw)
        started_box.append(started)
        return RunStarted(
            run_id=started.run_id,
            started_as=StartedAs.new,
            lifecycle=Lifecycle.running,
            needs=Product.foxhound,
        )

    def _make_run(run_started: RunStarted) -> AsyncBatchRun:
        return AsyncBatchRun(
            connection,
            run_started,
            started_box[0],
            detached=detached,
            record_path=record_path,
        )

    return await connection.start_run("batch.start", _send_start, _make_run)


class AsyncBatchRun(AsyncRun):
    """A live or ended indexed batch Run opened by `AsyncFoxhound.start_batch`."""

    def __init__(
        self,
        connection: ClientConnection,
        run_started: RunStarted,
        started: BatchStarted,
        *,
        detached: bool = False,
        record_path: str | None = None,
    ) -> None:
        """Takes the Connection, `RunStarted`, and `BatchStarted` reply."""
        super().__init__(
            connection, run_started, detached=detached, record_path=record_path
        )
        self._client = connection
        self._started = started

    @property
    def run_epoch(self) -> int:
        """Writer epoch returned when the batch started or resumed."""
        return self._started.run_epoch

    @property
    def accepted_positions(self) -> int:
        """Number of inputs assigned immutable positions at start."""
        return self._started.accepted_positions

    @property
    def initial_upper_bound(self) -> int:
        """Highest committed delivery sequence staged when the batch started."""
        return self._started.initial_upper_bound

    @property
    def positions(self) -> list[BatchInputReceipt]:
        """Per-input admission receipts in ascending `InputPosition` order."""
        return list(self._started.positions)

    async def append(self, inputs: Iterable[BatchInput | str]) -> BatchAppended:
        """Appends additional inputs while intake is open (`batch.append`).

        Appends additional inputs to an open live batch Run while intake is
        open, assigning contiguous immutable input positions without creating
        orphaned positions on intake closure.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_entry("batch.append", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
        params = BatchAppendParams(
            run_id=self._host.id,
            inputs=[_normalize_input(item) for item in inputs],
        )
        return result_of(BatchAppended, await self._host.call("batch.append", params))

    async def deliveries(
        self,
        *,
        after: DeliveryCursor | str | None = None,
        limit: int | None = None,
        max_bytes: int | None = None,
        wait: bool = False,
    ) -> BatchDeliveriesPage:
        """Reads committed batch deliveries in delivery order (`batch.deliver`).

        Reads committed batch deliveries in delivery order after an optional
        cursor, bounded by count and byte limits.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        return await _read_deliveries(
            self._host.call,
            self._host.id,
            after=after,
            limit=limit,
            max_bytes=max_bytes,
            wait=wait,
        )

    async def snapshot(
        self,
        *,
        through_delivery: int | None = None,
        through_digest: str | None = None,
        through_positions: int | None = None,
        after_position: InputPosition | int | None = None,
        continue_from: BatchSnapshotPage | None = None,
        limit: int | None = None,
        max_bytes: int | None = None,
    ) -> BatchSnapshotPage:
        """Reads a pinned position-ordered snapshot (`batch.snapshot`).

        Reads a bounded position-ordered snapshot of a batch Run pinned to
        page 1's delivery upper bound.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        return await _read_snapshot(
            self._host.call,
            self._host.id,
            through_delivery=through_delivery,
            through_digest=through_digest,
            through_positions=through_positions,
            after_position=after_position,
            continue_from=continue_from,
            limit=limit,
            max_bytes=max_bytes,
        )

    async def retry(
        self,
        *,
        positions: Iterable[InputPosition | int] | None = None,
        blocked: bool = False,
        settings: CrawlSettings | None = None,
    ) -> BatchRetried:
        """Retries failed or blocked batch requests (`batch.retry`).

        Retries failed or blocked requests in a batch Run, updating existing
        input positions without adding new ones.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_entry("batch.retry", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
        warn_deprecated_settings(settings, FOXHOUND_DEPRECATED_SETTINGS)
        fields: dict[str, Any] = {"run_id": self._host.id}
        if positions is not None:
            pos_list = [_normalize_position(pos) for pos in positions]
            if pos_list:
                fields["positions"] = pos_list
        if blocked:
            fields["blocked"] = True
        if settings is not None:
            fields["settings"] = settings_on_wire(settings)
        project = self._client.project
        if project is not None:
            fields["project"] = project
        params = BatchRetryParams.model_construct(None, **fields)
        return result_of(BatchRetried, await self._host.call("batch.retry", params))

    async def finish(
        self, *, timeout: timedelta | NotGiven | None = not_given
    ) -> CrawlRunReport:
        """Waits for the batch Run to end and answers its Run report (`run.finish`).

        Lets a Run finish and answers its Run report: a Run its program drives
        ends at once, `finished` and `complete`; a crawl ends once its work
        items are done, and a keep-alive crawl (`crawl.keep_alive`), which
        waits for new work while nothing is left, ends once this call lets it
        and its work items are done. A Run something stopped first answers its
        report saying `stopped`. A Run that ended `failed` fails the call with
        the error that failed it, and a write at its end that failed, such as
        its Plan file's, with that write's error. Cancelling the call, or its
        `timeout` passing, which fails it with `deadline_exceeded`, ends only
        the wait.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_experimental("run.finish")
        params = _finish_params(self._host.id, timeout)
        answer = await self._host.call(
            "run.finish", params, timeout_setting="timeout.run"
        )
        return result_of(CrawlRunReport, answer)

    async def stop(
        self,
        *,
        expected_instance: str | NotGiven | None = not_given,
        timeout: timedelta | NotGiven | None = not_given,
    ) -> CrawlRunReport:
        """Stops the batch Run with a Checkpoint and answers its report (`run.stop`).

        Stops a Run at its next safe point with a Checkpoint, `stopped` and
        `incomplete` as an abort by its program, resumable by its Run ID, and
        answers its Run report; an ended Run's report is answered as it is. By
        default, waiting for the safe point is bounded by `timeout.close` and
        the safe point then waits up to `timeout.close` for any running Effect
        bodies to settle; an explicit `timeout` bounds the whole wait (or
        `null` for no bound). Past the bound, the call fails with
        `deadline_exceeded` and the Run still stops. A Run that ended `failed`
        fails the call as `run.finish` does.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_experimental("run.stop")
        params = _stop_params(
            self._host.id, timeout, expected_instance=expected_instance
        )
        answer = await self._host.call(
            "run.stop", params, timeout_setting="timeout.close"
        )
        return result_of(CrawlRunReport, answer)

    async def report(self) -> CrawlRunReport:
        """Reads the batch Run's report (`run.report`).

        Reads a Run's report: at once for a Run that ended, and at its end for
        a live one, which the read never ends. A Run another engine works is
        read through that engine, and one no engine works from its committed
        state, never taking its writer lock. A Run that has no live writer and
        has not ended fails with `run_interrupted`, whose `fix` names a start
        with its Run ID, and a Run ID the Run index does not list with
        `run_not_found`.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_experimental("run.report")
        params = RunParams(run_id=self._host.id)
        return result_of(CrawlRunReport, await self._host.call("run.report", params))

    def progress(self) -> AsyncSequence[CrawlRunProgress]:
        """Follows the batch Run's progress (`run.progress`).

        Reads a Run's progress: what it does and why it waits. Without `after`,
        it answers at once; given `after`, the position of the value the reader
        last read, it waits for a change and answers the latest value, so
        values in between are coalesced. The value whose `last` is true ends
        the sequence: the Run ended, and its `lifecycle` and `stop_reason` say
        how, or no engine works it (`writer: none`) until a start with its Run
        ID resumes it. A Run another engine works is read through that engine,
        the owner the Run index names, and one no engine works from its
        committed state; a read never takes the Run's writer lock. A Run ID
        the Run index does not list fails with `run_not_found`.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        return self._progress(CrawlRunProgress)


class BatchRun(Run):
    """A live or ended indexed batch Run opened by `Foxhound.start_batch`."""

    def __init__(self, loop: PrivateLoop, run: AsyncBatchRun) -> None:
        """Takes the Connection's private loop and the async batch Run."""
        super().__init__(loop, run)
        self._batch_run = run

    @property
    def run_epoch(self) -> int:
        """Writer epoch returned when the batch started or resumed."""
        return self._batch_run.run_epoch

    @property
    def accepted_positions(self) -> int:
        """Number of inputs assigned immutable positions at start."""
        return self._batch_run.accepted_positions

    @property
    def initial_upper_bound(self) -> int:
        """Highest committed delivery sequence staged when the batch started."""
        return self._batch_run.initial_upper_bound

    @property
    def positions(self) -> list[BatchInputReceipt]:
        """Per-input admission receipts in ascending `InputPosition` order."""
        return self._batch_run.positions

    def append(self, inputs: Iterable[BatchInput | str]) -> BatchAppended:
        """Appends additional inputs while intake is open (`batch.append`).

        Appends additional inputs to an open live batch Run while intake is
        open, assigning contiguous immutable input positions without creating
        orphaned positions on intake closure.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        items = list(inputs)
        try:
            return self._loop.call(functools.partial(self._batch_run.append, items))
        except LoopStopped:
            raise closed_error("batch.append") from None

    def deliveries(
        self,
        *,
        after: DeliveryCursor | str | None = None,
        limit: int | None = None,
        max_bytes: int | None = None,
        wait: bool = False,
    ) -> BatchDeliveriesPage:
        """Reads committed batch deliveries in delivery order (`batch.deliver`).

        Reads committed batch deliveries in delivery order after an optional
        cursor, bounded by count and byte limits.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        try:
            return self._loop.call(
                functools.partial(
                    self._batch_run.deliveries,
                    after=after,
                    limit=limit,
                    max_bytes=max_bytes,
                    wait=wait,
                )
            )
        except LoopStopped:
            raise closed_error("batch.deliver") from None

    def snapshot(
        self,
        *,
        through_delivery: int | None = None,
        through_digest: str | None = None,
        through_positions: int | None = None,
        after_position: InputPosition | int | None = None,
        continue_from: BatchSnapshotPage | None = None,
        limit: int | None = None,
        max_bytes: int | None = None,
    ) -> BatchSnapshotPage:
        """Reads a pinned position-ordered snapshot (`batch.snapshot`).

        Reads a bounded position-ordered snapshot of a batch Run pinned to
        page 1's delivery upper bound.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        try:
            return self._loop.call(
                functools.partial(
                    self._batch_run.snapshot,
                    through_delivery=through_delivery,
                    through_digest=through_digest,
                    through_positions=through_positions,
                    after_position=after_position,
                    continue_from=continue_from,
                    limit=limit,
                    max_bytes=max_bytes,
                )
            )
        except LoopStopped:
            raise closed_error("batch.snapshot") from None

    def retry(
        self,
        *,
        positions: Iterable[InputPosition | int] | None = None,
        blocked: bool = False,
        settings: CrawlSettings | None = None,
    ) -> BatchRetried:
        """Retries failed or blocked batch requests (`batch.retry`).

        Retries failed or blocked requests in a batch Run, updating existing
        input positions without adding new ones.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        pos_list = None if positions is None else list(positions)
        try:
            return self._loop.call(
                functools.partial(
                    self._batch_run.retry,
                    positions=pos_list,
                    blocked=blocked,
                    settings=settings,
                )
            )
        except LoopStopped:
            raise closed_error("batch.retry") from None

    def finish(
        self, *, timeout: timedelta | NotGiven | None = not_given
    ) -> CrawlRunReport:
        """Waits for the batch Run to end and answers its Run report (`run.finish`).

        Lets a Run finish and answers its Run report: a Run its program drives
        ends at once, `finished` and `complete`; a crawl ends once its work
        items are done, and a keep-alive crawl (`crawl.keep_alive`), which
        waits for new work while nothing is left, ends once this call lets it
        and its work items are done. A Run something stopped first answers its
        report saying `stopped`. A Run that ended `failed` fails the call with
        the error that failed it, and a write at its end that failed, such as
        its Plan file's, with that write's error. Cancelling the call, or its
        `timeout` passing, which fails it with `deadline_exceeded`, ends only
        the wait.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        try:
            return self._loop.call(
                functools.partial(self._batch_run.finish, timeout=timeout)
            )
        except LoopStopped:
            raise closed_error("run.finish") from None

    def stop(
        self,
        *,
        expected_instance: str | NotGiven | None = not_given,
        timeout: timedelta | NotGiven | None = not_given,
    ) -> CrawlRunReport:
        """Stops the batch Run with a Checkpoint and answers its report (`run.stop`).

        Stops a Run at its next safe point with a Checkpoint, `stopped` and
        `incomplete` as an abort by its program, resumable by its Run ID, and
        answers its Run report; an ended Run's report is answered as it is. By
        default, waiting for the safe point is bounded by `timeout.close` and
        the safe point then waits up to `timeout.close` for any running Effect
        bodies to settle; an explicit `timeout` bounds the whole wait (or
        `null` for no bound). Past the bound, the call fails with
        `deadline_exceeded` and the Run still stops. A Run that ended `failed`
        fails the call as `run.finish` does.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        try:
            return self._loop.call(
                functools.partial(
                    self._batch_run.stop,
                    expected_instance=expected_instance,
                    timeout=timeout,
                )
            )
        except LoopStopped:
            raise closed_error("run.stop") from None

    def report(self) -> CrawlRunReport:
        """Reads the batch Run's report (`run.report`).

        Reads a Run's report: at once for a Run that ended, and at its end for
        a live one, which the read never ends. A Run another engine works is
        read through that engine, and one no engine works from its committed
        state, never taking its writer lock. A Run that has no live writer and
        has not ended fails with `run_interrupted`, whose `fix` names a start
        with its Run ID, and a Run ID the Run index does not list with
        `run_not_found`.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        try:
            return self._loop.call(self._batch_run.report)
        except LoopStopped:
            raise closed_error("run.report") from None

    def progress(self) -> Sequence[CrawlRunProgress]:
        """Follows the batch Run's progress (`run.progress`).

        Reads a Run's progress: what it does and why it waits. Without `after`,
        it answers at once; given `after`, the position of the value the reader
        last read, it waits for a change and answers the latest value, so
        values in between are coalesced. The value whose `last` is true ends
        the sequence: the Run ended, and its `lifecycle` and `stop_reason` say
        how, or no engine works it (`writer: none`) until a start with its Run
        ID resumes it. A Run another engine works is read through that engine,
        the owner the Run index names, and one no engine works from its
        committed state; a read never takes the Run's writer lock. A Run ID
        the Run index does not list fails with `run_not_found`.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        return cast("Sequence[CrawlRunProgress]", super().progress())


class AsyncBatchView(AsyncRunView):
    """Read-only view of an indexed batch Run opened by `AsyncFoxhound.open_batch`."""

    def __init__(self, connection: ClientConnection, run_id: str) -> None:
        """Takes the Connection and the Run ID `open_batch()` was given."""
        super().__init__(connection, run_id)

    async def _checked_call(self, operation: str, params: BaseModel) -> object:
        self._ensure_open(operation)
        return await self._connection.call(operation, params)

    async def deliveries(
        self,
        *,
        after: DeliveryCursor | str | None = None,
        limit: int | None = None,
        max_bytes: int | None = None,
        wait: bool = False,
    ) -> BatchDeliveriesPage:
        """Reads committed batch deliveries in delivery order (`batch.deliver`).

        Reads committed batch deliveries in delivery order after an optional
        cursor, bounded by count and byte limits.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        return await _read_deliveries(
            self._checked_call,
            RunId(self._id),
            after=after,
            limit=limit,
            max_bytes=max_bytes,
            wait=wait,
        )

    async def snapshot(
        self,
        *,
        through_delivery: int | None = None,
        through_digest: str | None = None,
        through_positions: int | None = None,
        after_position: InputPosition | int | None = None,
        continue_from: BatchSnapshotPage | None = None,
        limit: int | None = None,
        max_bytes: int | None = None,
    ) -> BatchSnapshotPage:
        """Reads a pinned position-ordered snapshot (`batch.snapshot`).

        Reads a bounded position-ordered snapshot of a batch Run pinned to
        page 1's delivery upper bound.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        return await _read_snapshot(
            self._checked_call,
            RunId(self._id),
            through_delivery=through_delivery,
            through_digest=through_digest,
            through_positions=through_positions,
            after_position=after_position,
            continue_from=continue_from,
            limit=limit,
            max_bytes=max_bytes,
        )

    async def report(self) -> CrawlRunReport:
        """Reads the batch Run's report (`run.report`).

        Reads a Run's report: at once for a Run that ended, and at its end for
        a live one, which the read never ends. A Run another engine works is
        read through that engine, and one no engine works from its committed
        state, never taking its writer lock. A Run that has no live writer and
        has not ended fails with `run_interrupted`, whose `fix` names a start
        with its Run ID, and a Run ID the Run index does not list with
        `run_not_found`.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_entry("run.report", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
        self._ensure_open("run.report")
        raw = await self._connection.call(
            "run.report", RunParams(run_id=RunId(self._id))
        )
        return result_of(CrawlRunReport, raw)

    def progress(self) -> AsyncSequence[CrawlRunProgress]:
        """Follows the batch Run's progress (`run.progress`).

        Reads a Run's progress: what it does and why it waits. Without `after`,
        it answers at once; given `after`, the position of the value the reader
        last read, it waits for a change and answers the latest value, so
        values in between are coalesced. The value whose `last` is true ends
        the sequence: the Run ended, and its `lifecycle` and `stop_reason` say
        how, or no engine works it (`writer: none`) until a start with its Run
        ID resumes it. A Run another engine works is read through that engine,
        the owner the Run index names, and one no engine works from its
        committed state; a read never takes the Run's writer lock. A Run ID
        the Run index does not list fails with `run_not_found`.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_entry("run.progress", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
        self._ensure_open("run.progress")
        run_id = RunId(self._id)

        async def read(after: int | None) -> CrawlRunProgress:
            self._ensure_open("run.progress")
            params = RunProgressParams(run_id=run_id)
            if after is not None:
                params.after = after
            return result_of(
                CrawlRunProgress, await self._connection.call("run.progress", params)
            )

        reading = PagedReading(
            read,
            items=lambda value: (value,),
            position=lambda value: value.position,
            last=lambda value: value.last,
            credits=1,
            regrant=1,
        )
        spawner()(reading.run)
        return AsyncSequence(reading)


class BatchView(RunView):
    """Read-only view of an indexed batch Run opened by `Foxhound.open_batch`."""

    def __init__(self, loop: PrivateLoop, view: AsyncBatchView) -> None:
        """Takes the Connection's private loop and the async batch view."""
        super().__init__(loop, view)
        self._batch_view = view

    def deliveries(
        self,
        *,
        after: DeliveryCursor | str | None = None,
        limit: int | None = None,
        max_bytes: int | None = None,
        wait: bool = False,
    ) -> BatchDeliveriesPage:
        """Reads committed batch deliveries in delivery order (`batch.deliver`).

        Reads committed batch deliveries in delivery order after an optional
        cursor, bounded by count and byte limits.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        try:
            return self._loop.call(
                functools.partial(
                    self._batch_view.deliveries,
                    after=after,
                    limit=limit,
                    max_bytes=max_bytes,
                    wait=wait,
                )
            )
        except LoopStopped:
            raise closed_error("batch.deliver") from None

    def snapshot(
        self,
        *,
        through_delivery: int | None = None,
        through_digest: str | None = None,
        through_positions: int | None = None,
        after_position: InputPosition | int | None = None,
        continue_from: BatchSnapshotPage | None = None,
        limit: int | None = None,
        max_bytes: int | None = None,
    ) -> BatchSnapshotPage:
        """Reads a pinned position-ordered snapshot (`batch.snapshot`).

        Reads a bounded position-ordered snapshot of a batch Run pinned to
        page 1's delivery upper bound.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        try:
            return self._loop.call(
                functools.partial(
                    self._batch_view.snapshot,
                    through_delivery=through_delivery,
                    through_digest=through_digest,
                    through_positions=through_positions,
                    after_position=after_position,
                    continue_from=continue_from,
                    limit=limit,
                    max_bytes=max_bytes,
                )
            )
        except LoopStopped:
            raise closed_error("batch.snapshot") from None

    def report(self) -> CrawlRunReport:
        """Reads the batch Run's report (`run.report`).

        Reads a Run's report: at once for a Run that ended, and at its end for
        a live one, which the read never ends. A Run another engine works is
        read through that engine, and one no engine works from its committed
        state, never taking its writer lock. A Run that has no live writer and
        has not ended fails with `run_interrupted`, whose `fix` names a start
        with its Run ID, and a Run ID the Run index does not list with
        `run_not_found`.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        try:
            return self._loop.call(self._batch_view.report)
        except LoopStopped:
            raise closed_error("run.report") from None

    def progress(self) -> Sequence[CrawlRunProgress]:
        """Follows the batch Run's progress (`run.progress`).

        Reads a Run's progress: what it does and why it waits. Without `after`,
        it answers at once; given `after`, the position of the value the reader
        last read, it waits for a change and answers the latest value, so
        values in between are coalesced. The value whose `last` is true ends
        the sequence: the Run ended, and its `lifecycle` and `stop_reason` say
        how, or no engine works it (`writer: none`) until a start with its Run
        ID resumes it. A Run another engine works is read through that engine,
        the owner the Run index names, and one no engine works from its
        committed state; a read never takes the Run's writer lock. A Run ID
        the Run index does not list fails with `run_not_found`.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        view = self._batch_view

        async def reading() -> AsyncSequence[CrawlRunProgress]:
            return view.progress()

        try:
            sequence = self._loop.call(reading)
        except LoopStopped:
            raise closed_error("run.progress") from None
        return Sequence(self._loop, sequence, lambda: closed_error("run.progress"))

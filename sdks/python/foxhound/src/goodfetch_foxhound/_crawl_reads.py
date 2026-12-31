"""Shared crawl-Run read and Export helpers (ADRs 0102, 0103).

Mirrors TypeScript's `crawl-reads.ts`: owns `CrawlReadHost`,
`CommittedRecordsReading`, `record_of`, `resumed_records`, and the six read
and Export operations shared by `AsyncCrawlRun` and `AsyncCrawlRunView`.
"""

from __future__ import annotations

import os
from dataclasses import dataclass
from typing import TYPE_CHECKING, Any, Literal, Protocol, TypeVar, cast

import anyio
from goodfetch_collie_client._runtime import (
    ReadItems,
    ResumableStream,
    ResumedStream,
    object_members,
)
from goodfetch_collie_client.caller import result_of
from goodfetch_collie_client.goodfetch_error import BaseGoodfetchError
from goodfetch_collie_client.listeners import CREDITS, REGRANT
from goodfetch_collie_client.sequence import AsyncSequence, Reading
from goodfetch_collie_client.settings import settings_on_wire

from goodfetch_foxhound.crawl import (
    DatasetRecord,
    Label,
    read_record,
)
from goodfetch_foxhound.export import AsyncExport, AsyncStaticExport
from goodfetch_foxhound.generated.models import (
    CrawlRequestOutcome,
    CrawlRequestOutcomes,
    DatasetList,
    DatasetListParams,
    DatasetPage,
    ExportCompression,
    ExportFormat,
    FailedRequests,
    Now,
    OutcomesAfter,
    OutcomesAfter1,
    RejectedRecord,
    RejectedRecords,
    RunExportParams,
    RunExportStaticParams,
    RunFailedRequestsParams,
    RunOutcomesParams,
    RunRejectedRecordsParams,
)
from goodfetch_foxhound.generated.models import Export as WireExport
from goodfetch_foxhound.generated.models import StaticExport as WireStaticExport

if TYPE_CHECKING:
    from collections.abc import Awaitable, Callable, Iterable, Mapping
    from collections.abc import Sequence as Items

    from goodfetch_collie_client.connection import ClientConnection
    from goodfetch_collie_client.generated.models import RunId
    from goodfetch_collie_client.listeners import Order, Streams
    from pydantic import BaseModel

    from goodfetch_foxhound.crawl import Dataset
    from goodfetch_foxhound.generated.open_values import OutcomeKind
    from goodfetch_foxhound.generated.settings import CrawlSettings

RECORD = "$/record"
"""The notification each Record `run.records` reads comes in."""

R = TypeVar("R")
_Item = TypeVar("_Item")
_Page = TypeVar("_Page")


class _ReadStream(Protocol):
    def __call__(
        self,
        operation: str,
        params: Mapping[str, object],
        item_of: Callable[[str, object], _Item | None],
        *,
        resume: ResumableStream | None = None,
    ) -> AsyncSequence[_Item]: ...


class _OpenPaged(Protocol):
    def __call__(
        self,
        operation: str,
        read: Callable[[int | None], Awaitable[_Page]],
        *,
        items: Callable[[_Page], Items[_Item]],
        position: Callable[[_Page], int],
        last: Callable[[_Page], bool],
        credits: int = 1,
        regrant: int = 1,
    ) -> AsyncSequence[_Item]: ...


@dataclass(frozen=True)
class CrawlReadHost:
    """Read-only crawl Run host shared by `AsyncCrawlRun` and `AsyncCrawlRunView`."""

    run_id: RunId
    connection: ClientConnection
    call: Callable[[str, BaseModel], Awaitable[object]]
    read: _ReadStream
    paged: _OpenPaged
    ensure_open: Callable[[str], None] | None = None


def record_of(method: str, params: object) -> DatasetRecord[Any] | None:
    """The Record a `$/record` notification carries, unparsed; none for another."""
    if method != RECORD or not isinstance(params, dict):
        return None
    record = cast("dict[str, object]", params).get("record")
    return None if record is None else result_of(DatasetRecord[Any], record)


def _record_number_of(params: object) -> int | None:
    """The Record number a `$/record` notification carries, if present."""
    members = object_members(params)
    record = None if members is None else object_members(members.get("record"))
    number = None if record is None else record.get("number")
    return number if isinstance(number, int) and not isinstance(number, bool) else None


def resumed_records(params: Mapping[str, object]) -> ResumedStream[int]:
    """Resumes `run.records` after the last received `$/record` number (spec 606).

    Before any Record arrives, resends the original parameters unchanged
    (preserving `fresh: true` if given). Once at least one Record has arrived,
    drops `fresh` and sets `after` to the last read Record number while
    preserving `run_id`, `dataset`, `through`, and `wall`.
    """
    initial = dict(params)

    def read(method: str, notification: object) -> ReadItems[int] | None:
        if method != RECORD:
            return None
        number = _record_number_of(notification)
        return None if number is None else ReadItems(count=1, last=number)

    def resend_params(last: int | None) -> Mapping[str, object]:
        if last is None:
            return dict(initial)
        continuing = {key: value for key, value in initial.items() if key != "fresh"}
        continuing["after"] = last
        return continuing

    return ResumedStream(read=read, params=resend_params)


class CommittedRecordsReading(Reading[DatasetRecord[R]]):
    """Committed-bound `run.records` stream opened through `AsyncRun._open_sequence`.

    Holds the Run's call order until `dataset.page` (empty columns, limit 1)
    is written, then streams `run.records` bounded to `page.through` under
    `$/credit` pacing with `resumed_records` reconnect continuation and
    immediate cancellation on close or release (ADR 0103).
    """

    def __init__(
        self,
        connection: Streams,
        page_params: Mapping[str, object],
        record_params: Mapping[str, object],
        item_of: Callable[[str, object], DatasetRecord[R] | None],
        order: Order,
    ) -> None:
        """Takes the connection, snapshot/record params, item parser, and Run order."""
        super().__init__(
            connection, "run.records committed", record_params, item_of, order
        )
        self._page_params = page_params
        self._record_params = record_params

    async def _call(self) -> None:
        written = anyio.Event()

        def page_sent(_call_id: int) -> None:
            self._sent.set()

        def records_sent(call_id: int) -> None:
            self._id = call_id
            written.set()

        async with anyio.create_task_group() as group:
            group.start_soon(lambda: self._grant_first(written, release_order=False))
            with anyio.CancelScope() as call:
                group.start_soon(self._cancel_when_closed, call)
                try:
                    raw_page = await self._connection.stream(
                        "dataset.page",
                        self._page_params,
                        None,
                        sent=page_sent,
                    )
                    if not self.closed:
                        page = result_of(DatasetPage, raw_page)
                        params: dict[str, object] = {
                            **self._record_params,
                            "through": page.through,
                        }
                        await self._connection.stream(
                            "run.records",
                            params,
                            self._notified,
                            sent=records_sent,
                            resume=resumed_records(params),
                        )
                except BaseGoodfetchError as error:
                    if not self.closed and self.failure is None:
                        self.failure = error
            group.cancel_scope.cancel()


def read_crawl_records(
    host: CrawlReadHost,
    dataset: Dataset[R],
    *,
    after: int | None = None,
    through: int | None = None,
    wall: bool | None = None,
    fresh: bool = False,
    acting_for_model: bool = False,
) -> AsyncSequence[DatasetRecord[R]]:
    """Shared `run.records` reader for `AsyncCrawlRun` and `AsyncCrawlRunView`."""
    params: dict[str, object] = {"run_id": host.run_id.root, "dataset": dataset.name}
    if after is not None:
        params["after"] = after
    if through is not None:
        params["through"] = through
    if wall is not None:
        params["wall"] = wall
    if fresh:
        params["fresh"] = True
    if acting_for_model:
        params["_meta"] = {"form": "tool", "acting_for_model": True}

    def item_of(method: str, notified: object) -> DatasetRecord[R] | None:
        record = record_of(method, notified)
        return None if record is None else read_record(dataset, record)

    return host.read("run.records", params, item_of, resume=resumed_records(params))


def read_crawl_rejected_records(
    host: CrawlReadHost,
    dataset: Dataset[Any],
    *,
    after: int | None = None,
    committed: bool = False,
) -> AsyncSequence[RejectedRecord]:
    """Shared `run.rejected_records` reader for `AsyncCrawlRun`, view, and attempts."""
    bound: int | None = None

    async def through() -> int | None:
        nonlocal bound
        if committed and bound is None:
            answer = await host.call(
                "dataset.list", DatasetListParams(run_id=host.run_id)
            )
            summaries = result_of(DatasetList, answer).datasets
            rejected = (s.rejected for s in summaries if s.name == dataset.name)
            bound = next(rejected, 0)
        return bound

    async def read(position: int | None) -> RejectedRecords:
        params = RunRejectedRecordsParams(
            run_id=host.run_id,
            dataset=dataset.name,
            after=after if position is None else position,
        )
        limit = await through()
        if limit is not None:
            params = params.model_copy(update={"through": limit})
        answer = await host.call("run.rejected_records", params)
        return result_of(RejectedRecords, answer)

    return host.paged(
        "run.rejected_records",
        read,
        items=lambda page: page.records,
        position=lambda page: page.next,
        last=lambda page: page.ended,
        credits=CREDITS,
        regrant=REGRANT,
    )


async def export_crawl_dataset(
    host: CrawlReadHost,
    dataset: Dataset[Any],
    *,
    format: ExportFormat | str,
    compression: ExportCompression | str | None = None,
    wall: bool | None = None,
    settings: CrawlSettings | None = None,
) -> AsyncExport:
    """Shared `run.export` helper for `AsyncCrawlRun` and `AsyncCrawlRunView`."""
    if host.ensure_open is not None:
        host.ensure_open("run.export")
    fields: dict[str, object] = {
        "run_id": host.run_id,
        "dataset": dataset.name,
        "format": ExportFormat(format),
    }
    if compression is not None:
        fields["compression"] = ExportCompression(compression)
    if wall is not None:
        fields["wall"] = wall
    if settings is not None:
        fields["settings"] = settings_on_wire(settings)
    project = host.connection.project
    if project is not None:
        fields["project"] = project
    params = RunExportParams.model_validate(fields)
    answer = await host.call("run.export", params)
    descriptor = result_of(WireExport, answer)
    return AsyncExport(host.connection, descriptor, host.read)


async def export_crawl_static(
    host: CrawlReadHost,
    *,
    path: str | os.PathLike[str] | None = None,
    include_assets: bool | None = None,
    max_pages: int | None = None,
    max_bytes: int | None = None,
) -> AsyncStaticExport:
    """Shared `run.export_static` helper for `AsyncCrawlRun` and `AsyncCrawlRunView`."""
    if host.ensure_open is not None:
        host.ensure_open("run.export_static")
    fields: dict[str, object] = {"run_id": host.run_id}
    if path is not None:
        fields["path"] = os.fspath(path)
    if include_assets is not None:
        fields["include_assets"] = include_assets
    if max_pages is not None:
        fields["max_pages"] = max_pages
    if max_bytes is not None:
        fields["max_bytes"] = max_bytes
    params = RunExportStaticParams.model_validate(fields)
    answer = await host.call("run.export_static", params)
    descriptor = result_of(WireStaticExport, answer)
    return AsyncStaticExport(host.connection, descriptor)


def read_crawl_outcomes(
    host: CrawlReadHost,
    *,
    kinds: Iterable[OutcomeKind] | None = None,
    labels: Iterable[str | Label[Any]] | None = None,
    codes: Iterable[str] | None = None,
    after: int | Literal["now"] | None = None,
) -> AsyncSequence[CrawlRequestOutcome]:
    """Shared `run.outcomes` reader for `AsyncCrawlRun` and `AsyncCrawlRunView`."""
    if host.ensure_open is not None:
        host.ensure_open("run.outcomes")
    kind_list: list[OutcomeKind] | None = None if kinds is None else list(kinds)
    label_list = (
        None
        if labels is None
        else [lbl.name if isinstance(lbl, Label) else lbl for lbl in labels]
    )
    code_list = None if codes is None else list(codes)
    initial_after: OutcomesAfter | None = (
        None
        if after is None
        else (
            OutcomesAfter(Now.now)
            if after == "now"
            else OutcomesAfter(OutcomesAfter1(after))
        )
    )

    async def read(position: int | None) -> CrawlRequestOutcomes:
        cursor = (
            initial_after
            if position is None
            else OutcomesAfter(OutcomesAfter1(position))
        )
        params = RunOutcomesParams(
            run_id=host.run_id,
            kinds=kind_list,
            labels=label_list,
            codes=code_list,
            after=cursor,
        )
        answer = await host.call("run.outcomes", params)
        return result_of(CrawlRequestOutcomes, answer)

    return host.paged(
        "run.outcomes",
        read,
        items=lambda page: page.outcomes,
        position=lambda page: page.next,
        last=lambda page: page.ended,
        credits=CREDITS,
        regrant=REGRANT,
    )


async def read_crawl_failed_requests(
    host: CrawlReadHost,
    *,
    blocked: bool = False,
) -> list[CrawlRequestOutcome]:
    """Shared `run.failed_requests` reader for `AsyncCrawlRun` and view."""
    params = RunFailedRequestsParams(run_id=host.run_id, blocked=blocked)
    answer = await host.call("run.failed_requests", params)
    return list(result_of(FailedRequests, answer).requests)

"""A read-only view of a crawl's Run another program started (ADRs 0102, 0103).

`AsyncFoxhound.open_crawl_run()` and the sync `Foxhound.open_crawl_run()` open
an `AsyncCrawlRunView` / `CrawlRunView` by the Run's ID with no round trip and
no writer lock. Closing it frees only the view: the Run goes on.
TypeScript's `crawl-run-view.ts` and Rust's `crawl/view.rs` are its twins.
"""

from __future__ import annotations

import functools
from typing import TYPE_CHECKING, Any, Literal, TypeVar

from goodfetch_collie_client._runtime import PagedReading
from goodfetch_collie_client.generated.models import RunId
from goodfetch_collie_client.listeners import Order, spawner
from goodfetch_collie_client.markers import warn_entry
from goodfetch_collie_client.portal import call_sync, open_sequence
from goodfetch_collie_client.run_view import AsyncRunView, RunView
from goodfetch_collie_client.sequence import AsyncSequence, Reading

from goodfetch_foxhound._crawl_reads import (
    CrawlReadHost,
    export_crawl_dataset,
    export_crawl_static,
    read_crawl_failed_requests,
    read_crawl_outcomes,
    read_crawl_records,
    read_crawl_rejected_records,
)
from goodfetch_foxhound.export import (
    AsyncExport,
    AsyncStaticExport,
    Export,
    StaticExport,
)
from goodfetch_foxhound.generated.models import (
    CrawlRequestOutcome,
    CrawlRunProgress,
    CrawlRunReport,
    ExportCompression,
    ExportFormat,
    RejectedRecord,
)
from goodfetch_foxhound.generated.operations import (
    DEPRECATED_OPERATIONS,
    EXPERIMENTAL_OPERATIONS,
)

if TYPE_CHECKING:
    import os
    from collections.abc import Awaitable, Callable, Iterable, Mapping
    from collections.abc import Sequence as Items

    from goodfetch_collie_client._runtime import ResumableStream
    from goodfetch_collie_client.connection import ClientConnection
    from goodfetch_collie_client.portal import PrivateLoop
    from goodfetch_collie_client.sequence import Sequence
    from pydantic import BaseModel

    from goodfetch_foxhound.crawl import Dataset, DatasetRecord, Label
    from goodfetch_foxhound.generated.open_values import OutcomeKind
    from goodfetch_foxhound.generated.settings import CrawlSettings

__all__ = ["AsyncCrawlRunView", "CrawlRunView"]

R = TypeVar("R")
_Item = TypeVar("_Item")
_Page = TypeVar("_Page")


class AsyncCrawlRunView(AsyncRunView):
    """A read-only view of a crawl's Run opened by `AsyncFoxhound.open_crawl_run`."""

    def __init__(
        self,
        connection: ClientConnection,
        run_id: str,
        *,
        acting_for_model: bool = False,
    ) -> None:
        """Takes the Connection and the Run ID `open_crawl_run()` was given."""
        super().__init__(connection, run_id)
        self._acting_for_model = acting_for_model
        self._read_host = CrawlReadHost(
            run_id=RunId(run_id),
            connection=connection,
            call=self._call,
            read=self._read,
            paged=self._paged,
            ensure_open=self._ensure_open,
        )

    async def _call(self, operation: str, params: BaseModel) -> object:
        self._ensure_open(operation)
        return await self._connection.call(operation, params)

    def _read(
        self,
        operation: str,
        params: Mapping[str, object],
        item_of: Callable[[str, object], _Item | None],
        *,
        resume: ResumableStream | None = None,
    ) -> AsyncSequence[_Item]:
        self._ensure_open(operation)
        reading = Reading(
            self._connection, operation, params, item_of, Order(), resume=resume
        )
        spawner()(reading.run)
        return AsyncSequence(reading)

    def _paged(
        self,
        operation: str,
        read: Callable[[int | None], Awaitable[_Page]],
        *,
        items: Callable[[_Page], Items[_Item]],
        position: Callable[[_Page], int],
        last: Callable[[_Page], bool],
        credits: int = 1,
        regrant: int = 1,
    ) -> AsyncSequence[_Item]:
        self._ensure_open(operation)
        reading = PagedReading(
            read,
            items=items,
            position=position,
            last=last,
            credits=credits,
            regrant=regrant,
        )
        spawner()(reading.run)
        return AsyncSequence(reading)

    def progress(self) -> AsyncSequence[CrawlRunProgress]:
        """Follows the crawl Run's progress (`run.progress`, ADRs 0102, 0120).

        Reads a Run's progress: what it does and why it waits. Without `after`,
        it answers at once; given `after`, the position of the value the reader
        last read, it waits for a change and answers the latest value, so values
        in between are coalesced. The value whose `last` is true ends the
        sequence: the Run ended, and its `lifecycle` and `stop_reason` say how,
        or no engine works it (`writer: none`) until a start with its Run ID
        resumes it. A Run another engine works is read through that engine, the
        owner the Run index names, and one no engine works from its committed
        state; a read never takes the Run's writer lock. A Run ID the Run index
        does not list fails with `run_not_found`.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_entry("run.progress", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
        return self._progress(CrawlRunProgress)

    async def report(self) -> CrawlRunReport:
        """Reads the crawl Run's report (`run.report`, ADRs 0102, 0120).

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
        return await self._report(CrawlRunReport)

    def records(
        self,
        dataset: Dataset[R],
        *,
        after: int | None = None,
        through: int | None = None,
        wall: bool | None = None,
        fresh: bool = False,
    ) -> AsyncSequence[DatasetRecord[R]]:
        """Reads the committed Records of `dataset` in number order (`run.records`).

        Streams committed Records of a Dataset in number order from the start or
        after `after` via `$/record` paced by `$/credit`. Follows a live Run
        unless bounded by `through`, supports `wall` and `fresh` reads, never
        slows the crawl, and fails with `dataset_unknown` or `dataset_gap`.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_entry("run.records", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
        return read_crawl_records(
            self._read_host,
            dataset,
            after=after,
            through=through,
            wall=wall,
            fresh=fresh,
            acting_for_model=self._acting_for_model,
        )

    def rejected_records(
        self, dataset: Dataset[Any], *, after: int | None = None
    ) -> AsyncSequence[RejectedRecord]:
        """Reads `dataset`'s rejection table from committed state.

        Reads a crawl Dataset's rejected Records in commit order from the start
        or after `after`, with rejection reason, paths, Hook, and request
        metadata. Follows a live Run unless bounded by `through`, never slows
        the Run, and fails with `dataset_unknown`.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_entry(
            "run.rejected_records", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS
        )
        return read_crawl_rejected_records(
            self._read_host, dataset, after=after, committed=False
        )

    async def export(
        self,
        dataset: Dataset[Any],
        *,
        format: ExportFormat | str,
        compression: ExportCompression | str | None = None,
        wall: bool | None = None,
        settings: CrawlSettings | None = None,
    ) -> AsyncExport:
        """Exports `dataset`'s committed Records into an `AsyncExport` (`run.export`).

        Writes a Dataset Export of committed Records in number order to the
        Run's folder (`export.save_as` / `export.stream` read it). Supports
        table, JSON/XML/feed, and typed formats, `gzip`/`zstd` compression, and
        `wall` filtering. Fails with `dataset_unknown`, `setting_invalid`,
        `file_write_failed`, `sheet_capacity_exceeded`,
        `export_selection_changed`, or `csv_header_collision`.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_entry("run.export", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
        return await export_crawl_dataset(
            self._read_host,
            dataset,
            format=format,
            compression=compression,
            wall=wall,
            settings=settings,
        )

    async def export_static(
        self,
        *,
        path: str | os.PathLike[str] | None = None,
        include_assets: bool | None = None,
        max_pages: int | None = None,
        max_bytes: int | None = None,
    ) -> AsyncStaticExport:
        """Exports a crawl Run's captures to a static HTML folder.

        Export a crawl Run's captures to a sanitized offline static HTML folder
        with hashes and missing report.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_entry("run.export_static", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
        return await export_crawl_static(
            self._read_host,
            path=path,
            include_assets=include_assets,
            max_pages=max_pages,
            max_bytes=max_bytes,
        )

    def outcomes(
        self,
        *,
        kinds: Iterable[OutcomeKind] | None = None,
        labels: Iterable[str | Label[Any]] | None = None,
        codes: Iterable[str] | None = None,
        after: int | Literal["now"] | None = None,
    ) -> AsyncSequence[CrawlRequestOutcome]:
        """Reads the crawl's request outcomes in commit order (`run.outcomes`).

        Reads a crawl's outcomes from its committed state, in commit order: from
        the first, after a position, or with `after: "now"` from the next commit.
        Its filters, `kinds`, `labels` and `codes` (an Error code any of the
        request's failed attempts failed with), run in the engine. While the Run
        is live and nothing new matches, it waits for the next commit; a page
        says `ended` once the Run has ended, or has no live writer, and nothing
        more matches. A reader never slows the Run. A request `run.retry_failed`
        re-admits ends again, and its later outcome supersedes the earlier one
        by `request.id`.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_entry("run.outcomes", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
        return read_crawl_outcomes(
            self._read_host, kinds=kinds, labels=labels, codes=codes, after=after
        )

    async def failed_requests(
        self, *, blocked: bool = False
    ) -> list[CrawlRequestOutcome]:
        """Lists the requests whose latest outcome is `failed` (`run.failed_requests`).

        Reads from a crawl's committed state the requests whose latest outcome
        is `failed`, and with `blocked` also `blocked`, each with that outcome:
        exactly those `run.retry_failed` re-admits with the same option. A skip
        is a decision and is never listed.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_entry(
            "run.failed_requests", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS
        )
        return await read_crawl_failed_requests(self._read_host, blocked=blocked)


class CrawlRunView(RunView):
    """A read-only view of a crawl's Run opened by `Foxhound.open_crawl_run`."""

    def __init__(self, loop: PrivateLoop, view: AsyncCrawlRunView) -> None:
        """Takes the Connection's private loop and the view it opened there."""
        super().__init__(loop, view)
        self._crawl_view = view

    def progress(self) -> Sequence[CrawlRunProgress]:
        """Follows the crawl Run's progress (`run.progress`, ADRs 0102, 0120).

        Reads a Run's progress: what it does and why it waits. Without `after`,
        it answers at once; given `after`, the position of the value the reader
        last read, it waits for a change and answers the latest value, so values
        in between are coalesced. The value whose `last` is true ends the
        sequence: the Run ended, and its `lifecycle` and `stop_reason` say how,
        or no engine works it (`writer: none`) until a start with its Run ID
        resumes it. A Run another engine works is read through that engine, the
        owner the Run index names, and one no engine works from its committed
        state; a read never takes the Run's writer lock. A Run ID the Run index
        does not list fails with `run_not_found`.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        return self._progress(self._crawl_view.progress)

    def report(self) -> CrawlRunReport:
        """Reads the crawl Run's report (`run.report`, ADRs 0102, 0120).

        Reads a Run's report: at once for a Run that ended, and at its end for
        a live one, which the read never ends. A Run another engine works is
        read through that engine, and one no engine works from its committed
        state, never taking its writer lock. A Run that has no live writer and
        has not ended fails with `run_interrupted`, whose `fix` names a start
        with its Run ID, and a Run ID the Run index does not list with
        `run_not_found`.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        return self._report(self._crawl_view.report)

    def records(
        self,
        dataset: Dataset[R],
        *,
        after: int | None = None,
        through: int | None = None,
        wall: bool | None = None,
        fresh: bool = False,
    ) -> Sequence[DatasetRecord[R]]:
        """Reads the committed Records of `dataset` in number order (`run.records`).

        Streams committed Records of a Dataset in number order from the start or
        after `after` via `$/record` paced by `$/credit`. Follows a live Run
        unless bounded by `through`, supports `wall` and `fresh` reads, never
        slows the crawl, and fails with `dataset_unknown` or `dataset_gap`.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        view = self._crawl_view
        return open_sequence(
            self._loop,
            "run.records",
            lambda: view.records(
                dataset, after=after, through=through, wall=wall, fresh=fresh
            ),
        )

    def rejected_records(
        self, dataset: Dataset[Any], *, after: int | None = None
    ) -> Sequence[RejectedRecord]:
        """Reads `dataset`'s rejection table from committed state.

        Reads a crawl Dataset's rejected Records in commit order from the start
        or after `after`, with rejection reason, paths, Hook, and request
        metadata. Follows a live Run unless bounded by `through`, never slows
        the Run, and fails with `dataset_unknown`.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        return open_sequence(
            self._loop,
            "run.rejected_records",
            functools.partial(self._crawl_view.rejected_records, dataset, after=after),
        )

    def export(
        self,
        dataset: Dataset[Any],
        *,
        format: ExportFormat | str,
        compression: ExportCompression | str | None = None,
        wall: bool | None = None,
        settings: CrawlSettings | None = None,
    ) -> Export:
        """Exports `dataset`'s committed Records into an `Export` (`run.export`).

        Writes a Dataset Export of committed Records in number order to the
        Run's folder (`export.save_as` / `export.stream` read it). Supports
        table, JSON/XML/feed, and typed formats, `gzip`/`zstd` compression, and
        `wall` filtering. Fails with `dataset_unknown`, `setting_invalid`,
        `file_write_failed`, `sheet_capacity_exceeded`,
        `export_selection_changed`, or `csv_header_collision`.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        exporting = functools.partial(
            self._crawl_view.export,
            dataset,
            format=format,
            compression=compression,
            wall=wall,
            settings=settings,
        )
        exported = call_sync(self._loop, "run.export", exporting)
        return Export(self._loop, exported)

    def export_static(
        self,
        *,
        path: str | os.PathLike[str] | None = None,
        include_assets: bool | None = None,
        max_pages: int | None = None,
        max_bytes: int | None = None,
    ) -> StaticExport:
        """Exports a crawl Run's captures to a static HTML folder.

        Export a crawl Run's captures to a sanitized offline static HTML folder
        with hashes and missing report.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        exporting = functools.partial(
            self._crawl_view.export_static,
            path=path,
            include_assets=include_assets,
            max_pages=max_pages,
            max_bytes=max_bytes,
        )
        exported = call_sync(self._loop, "run.export_static", exporting)
        return StaticExport(self._loop, exported)

    def outcomes(
        self,
        *,
        kinds: Iterable[OutcomeKind] | None = None,
        labels: Iterable[str | Label[Any]] | None = None,
        codes: Iterable[str] | None = None,
        after: int | Literal["now"] | None = None,
    ) -> Sequence[CrawlRequestOutcome]:
        """Reads the crawl's request outcomes in commit order (`run.outcomes`).

        Reads a crawl's outcomes from its committed state, in commit order: from
        the first, after a position, or with `after: "now"` from the next commit.
        Its filters, `kinds`, `labels` and `codes` (an Error code any of the
        request's failed attempts failed with), run in the engine. While the Run
        is live and nothing new matches, it waits for the next commit; a page
        says `ended` once the Run has ended, or has no live writer, and nothing
        more matches. A reader never slows the Run. A request `run.retry_failed`
        re-admits ends again, and its later outcome supersedes the earlier one
        by `request.id`.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        kind_list = None if kinds is None else list(kinds)
        label_list = None if labels is None else list(labels)
        code_list = None if codes is None else list(codes)
        return open_sequence(
            self._loop,
            "run.outcomes",
            functools.partial(
                self._crawl_view.outcomes,
                kinds=kind_list,
                labels=label_list,
                codes=code_list,
                after=after,
            ),
        )

    def failed_requests(self, *, blocked: bool = False) -> list[CrawlRequestOutcome]:
        """Lists the requests whose latest outcome is `failed` (`run.failed_requests`).

        Reads from a crawl's committed state the requests whose latest outcome
        is `failed`, and with `blocked` also `blocked`, each with that outcome:
        exactly those `run.retry_failed` re-admits with the same option. A skip
        is a decision and is never listed.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        return call_sync(
            self._loop,
            "run.failed_requests",
            functools.partial(self._crawl_view.failed_requests, blocked=blocked),
        )

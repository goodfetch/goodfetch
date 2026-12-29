"""A crawl's Run (ADRs 0093, 0102 and 0103), and what serves its handlers.

`AsyncFoxhound.start_crawl` opens an `AsyncCrawlRun`, whose handlers the
engine reaches with `crawl_request.handle` requests, one per attempt at a
work item. Each attempt runs its Label's handler as a task beside the
Connection's, with an `AsyncCrawlContext` bound to its lease, and is
answered once the handler returns or raises. `Foxhound.start_crawl` opens a
`CrawlRun`, the sync twin over an `AsyncCrawlRun` on the Connection's
private loop, whose plain-function handlers run on that loop's thread pool
with a `CrawlContext`. Closing the Run cancels every attempt still running,
and each call a sync handler has in flight, and waits until each attempt is
answered, so none is left behind. `records(dataset)` reads a Dataset's
committed Records as the engine streams them, one per credit granted.
TypeScript's `crawl-run.ts` is its twin.
"""

from __future__ import annotations

import collections
import functools
import logging
import os
from typing import (
    TYPE_CHECKING,
    Any,
    Generic,
    Literal,
    Protocol,
    TypeAlias,
    TypeVar,
    cast,
    overload,
)

import anyio
from goodfetch_collie_client._framing import object_members
from goodfetch_collie_client._relink import ReadItems, ResumedStream
from goodfetch_collie_client.caller import result_of
from goodfetch_collie_client.generated.errors import (
    ClosedError,
    RunNotFoundError,
)
from goodfetch_collie_client.generated.models import (
    Lifecycle,
    Product,
    RunFinishParams,
    RunParams,
    RunStarted,
    RunStopParams,
    StartedAs,
)
from goodfetch_collie_client.goodfetch_error import (
    BaseGoodfetchError,
    mark_local_validation,
)
from goodfetch_collie_client.handle import NotGiven, not_given, timeout_of
from goodfetch_collie_client.host_logging import CLIENT_LOGGER
from goodfetch_collie_client.listeners import CREDITS, REGRANT, spawner, wait_for
from goodfetch_collie_client.markers import warn_entry, warn_experimental
from goodfetch_collie_client.portal import call_sync, open_sequence
from goodfetch_collie_client.run import AsyncRun, Run
from goodfetch_collie_client.settings import settings_on_wire
from pydantic import BaseModel

from goodfetch_foxhound._attempt import (
    Attempt,
    ThreadedAttemptHost,
    handle_crawl_hook,
    handle_crawl_request,
    register_threaded_attempt_host,
)
from goodfetch_foxhound._attempt import (
    handler_failed as handler_failed,
)
from goodfetch_foxhound._internal import (
    CrawlRunInternals,
    crawl_run_internals,
    register_crawl_run,
)
from goodfetch_foxhound._run_inputs import async_prepare_run_inputs
from goodfetch_foxhound.crawl import (
    Crawl,
    DatasetRecord,
    Label,
    build_seed_for_crawl,
    check_startable,
    crawl_declaration,
    crawl_hooks,
    read_record,
)
from goodfetch_foxhound.export import (
    AsyncExport,
    AsyncStaticExport,
    Export,
    StaticExport,
)
from goodfetch_foxhound.generated.errors import (
    CrawlNotImportableError,
)
from goodfetch_foxhound.generated.models import (
    CrawlDeclaration,
    CrawlExtraction,
    CrawlHookHandleParams,
    CrawlRequestHandleParams,
    CrawlRequestOutcome,
    CrawlRequestOutcomes,
    CrawlRunHandlerParams,
    CrawlRunHandlerResult,
    CrawlRunHookParams,
    CrawlRunHookResult,
    CrawlRunProgress,
    CrawlRunReport,
    CrawlStartParams,
    DatasetList,
    DatasetListParams,
    DatasetPage,
    Enqueued,
    ExportCompression,
    ExportFormat,
    FailedRequests,
    Now,
    OutcomesAfter,
    OutcomesAfter1,
    RejectedRecord,
    RejectedRecords,
    RetriedFailed,
    RunAddSeedParams,
    RunAddSeedsParams,
    RunExportParams,
    RunExportStaticParams,
    RunFailedRequestsParams,
    RunOutcomesParams,
    RunRejectedRecordsParams,
    RunReportSoFar,
    RunRetryFailedParams,
    SeedAttempt,
)
from goodfetch_foxhound.generated.models import (
    Export as WireExport,
)
from goodfetch_foxhound.generated.models import (
    StaticExport as WireStaticExport,
)
from goodfetch_foxhound.generated.operations import (
    DEPRECATED_OPERATIONS,
    EXPERIMENTAL_OPERATIONS,
    AsyncFoxhoundOperations,
)
from goodfetch_foxhound.seed_stream import SeedStreamReading
from goodfetch_foxhound.workers import WorkerPool, prepare_workers, spawn_workers

if TYPE_CHECKING:
    from collections.abc import AsyncIterable, Awaitable, Callable, Iterable, Mapping
    from datetime import timedelta

    from goodfetch_collie_client.connection import ClientConnection
    from goodfetch_collie_client.generated.models import Recording, RunId
    from goodfetch_collie_client.json_values import JSONObject
    from goodfetch_collie_client.limits import Limits
    from goodfetch_collie_client.listeners import Order, Streams
    from goodfetch_collie_client.portal import PrivateLoop
    from goodfetch_collie_client.sequence import AsyncSequence, Sequence

    from goodfetch_foxhound._run_inputs import CallerSite
    from goodfetch_foxhound.crawl import AsyncCrawl, Dataset
    from goodfetch_foxhound.generated.models import (
        RequestSeed,
        SitemapSeed,
        SyndicationSeed,
    )
    from goodfetch_foxhound.generated.open_values import OutcomeKind
    from goodfetch_foxhound.generated.settings import CrawlSettings

    _Handle: TypeAlias = Callable[
        [CrawlRequestHandleParams, Attempt], Awaitable[dict[str, object]]
    ]
    """What runs one attempt on the crawl's Run its request names."""
    _HandleHook: TypeAlias = Callable[
        [CrawlHookHandleParams, Attempt], Awaitable[dict[str, object]]
    ]
    """What runs one Hook call on the crawl's Run its request names."""

__all__ = ["AsyncCrawlRun", "CodeFreeCrawl", "CrawlRun"]

CodeFreeCrawl: TypeAlias = CrawlDeclaration | CrawlExtraction
"""A crawl with no handler in the program (ADR 0093).

A reviewed `CrawlDeclaration`, whose Labels follow links and extract
Records into its Datasets, or a code-free `CrawlExtraction`, its one-Label
shorthand (the Label `page` and the Dataset `pages`).
"""

RECORD = "$/record"
"""The notification each Record `run.records` reads comes in."""

R = TypeVar("R")
"""What a Dataset's Records read as."""

M = TypeVar("M", bound=BaseModel)
"""What a Pydantic Payload model types as."""

_EphemeralParams = TypeVar("_EphemeralParams", bound=BaseModel)
_EphemeralResult = TypeVar("_EphemeralResult")


class _Served(Protocol):
    """A request the engine sent, which the Client answers once."""

    @property
    def params(self) -> object:
        """Its params, as the engine sent them."""
        ...

    async def serve(self, work: Callable[[], Awaitable[object]]) -> None:
        """Runs `work` and answers the engine with what it returns or raises."""
        ...


class AsyncCrawlRun(AsyncRun):
    """A crawl's Run, opened by `AsyncFoxhound.start_crawl` (ADR 0102).

    A program never constructs one. Leaving an `async with` block or
    `close()` stops each handler's attempt still running, then the Run.
    """

    def __init__(
        self,
        connection: ClientConnection,
        started: RunStarted,
        crawl: AsyncCrawl | Crawl | None,
        crawls: CrawlRuns,
        *,
        seeds: list[Enqueued] | None = None,
        detached: bool = False,
        record_path: str | None = None,
        hold: bool = True,
    ) -> None:
        """Takes its Connection, its start's answer, its crawl and the crawls' Runs.

        A code-free crawl has no crawl of the program's, and a `detached`
        start's Run outlives its program (ADR 0102).
        """
        super().__init__(
            connection, started, detached=detached, record_path=record_path
        )
        self._client = connection
        self._crawl = crawl
        self._crawls = crawls
        self._seeds: list[Enqueued] = list(seeds or [])
        self._attempts: set[Attempt] = set()
        self._workers: WorkerPool | None = None
        self._stopping = False
        register_crawl_run(
            self,
            CrawlRunInternals(
                crawl=self._crawl,
                add_seed=AsyncCrawlRun._add_seed,
                add_seeds=AsyncCrawlRun._add_seeds,
                committed_records=AsyncCrawlRun._committed_records,
                rejected=AsyncCrawlRun._rejected,
                set_workers=AsyncCrawlRun._set_workers,
                handle=AsyncCrawlRun._handle,
                handle_hook=AsyncCrawlRun._handle_hook,
            ),
        )
        if hold:
            crawls.hold(self, self._handle, self._handle_hook)

    def _set_workers(self, pool: WorkerPool) -> None:
        self._workers = pool

    def seeds(self) -> list[Enqueued]:
        """Each seed's original answer in order, with no round trip (ADR 0102).

        Lists each seed's answer, in the order the crawl's start gave them, as
        the Frontier answered it when the Run began: added, with its crawl
        request's ID and its URL as parsed, or not added, with its reason
        (`duplicate`, `domain_policy`, `unsupported_scheme`, `invalid_url` or a
        cap's name). A relative seed is `invalid_url`, since nothing gives it a
        base. So a crawl that does nothing says why. Read from the Run's
        committed state, so it works on a Run no program holds.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        return list(self._seeds)

    @overload
    async def add_seed(
        self, seed_or_url: RequestSeed | SitemapSeed | SyndicationSeed
    ) -> Enqueued: ...
    @overload
    async def add_seed(
        self,
        seed_or_url: str,
        label: Label[None] | str,
        *,
        method: str | None = None,
        body: bytes | None = None,
        headers: Mapping[str, str] | None = None,
        priority: int | None = None,
        forefront: bool | None = None,
        key: str | None = None,
    ) -> Enqueued: ...
    @overload
    async def add_seed(
        self,
        seed_or_url: str,
        label: Label[M],
        payload: M,
        *,
        method: str | None = None,
        body: bytes | None = None,
        headers: Mapping[str, str] | None = None,
        priority: int | None = None,
        forefront: bool | None = None,
        key: str | None = None,
    ) -> Enqueued: ...
    @overload
    async def add_seed(
        self,
        seed_or_url: str,
        label: Label[JSONObject],
        payload: JSONObject,
        *,
        method: str | None = None,
        body: bytes | None = None,
        headers: Mapping[str, str] | None = None,
        priority: int | None = None,
        forefront: bool | None = None,
        key: str | None = None,
    ) -> Enqueued: ...
    async def add_seed(
        self,
        seed_or_url: RequestSeed | SitemapSeed | SyndicationSeed | str,
        label: Label[Any] | str | None = None,
        payload: object = None,
        *,
        method: str | None = None,
        body: bytes | None = None,
        headers: Mapping[str, str] | None = None,
        priority: int | None = None,
        forefront: bool | None = None,
        key: str | None = None,
    ) -> Enqueued:
        """Adds one seed to the running crawl (`run.add_seed`, ADR 0102).

        Adds one seed to a running crawl, `run.addSeed`, admitted and answered
        as soon as the Run state accepts it (written with the next Run-state
        batch at the default durability, or committed before answering at
        `full`), and answers as an enqueue does: added, with its crawl request's
        ID and its URL as parsed, or not added, with its reason (`duplicate`,
        `unsupported_scheme`, `invalid_url` or a cap's name). A relative seed is
        `invalid_url`. An idle `crawl.keep_alive` crawl takes it and goes on.
        Through a handler's context, naming its `attempt`, it is staged with
        that attempt: once the attempt ended it fails with `attempt_ended`. A
        Run this engine does not run as a live crawl, or a crawl already ending
        its Run, fails with `run_not_found`.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        candidate = build_seed_for_crawl(
            self._crawl,
            seed_or_url,
            label,
            payload,
            method,
            body,
            headers,
            priority,
            forefront,
            key,
        )
        return await self._add_seed(candidate, attempt=None)

    def add_seeds(
        self,
        seeds: Iterable[RequestSeed | SitemapSeed | SyndicationSeed]
        | AsyncIterable[RequestSeed | SitemapSeed | SyndicationSeed],
    ) -> AsyncSequence[Enqueued]:
        """Streams seeds to the running crawl (`run.add_seeds`, ADRs 0024 and 0102).

        Takes a stream of seeds for a running crawl, `run.addSeeds`, and answers
        each as `run.add_seed` does, in order, so a million seeds never sit in
        memory. The engine grants the call 256 credits with `$/credit`, one seed
        each; the Client sends seeds in `$/seeds {id, seeds, end?}` batches,
        never more than its credits, and the engine admits each batch (staged
        with `attempt` when named, or written with the next Run-state batch at
        default durability), sends its answers in one `$/enqueued {id, answers}`
        and grants as many credits again. Once it answered the batch marked
        `end`, the call answers how many seeds were added and how many were not.
        Cancelling it keeps the seeds already answered. A batch beyond the
        credits granted, or a seed that is no seed, fails the call with
        `invalid_params`; a Run this engine does not run as a live crawl, or a
        crawl already ending its Run, fails with `run_not_found`.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        return self._add_seeds(seeds, attempt=None)

    async def _add_seed(
        self,
        candidate: RequestSeed | SitemapSeed | SyndicationSeed,
        *,
        attempt: SeedAttempt | None,
    ) -> Enqueued:
        warn_entry("run.add_seed", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
        fields: dict[str, object] = {"run_id": self._host.id, "seed": _wire(candidate)}
        if attempt is not None:
            fields["attempt"] = _wire(attempt)
        params = RunAddSeedParams.model_validate(fields)
        answer = await self._host.call("run.add_seed", params)
        return result_of(Enqueued, answer)

    def _add_seeds(
        self,
        seeds: Iterable[RequestSeed | SitemapSeed | SyndicationSeed]
        | AsyncIterable[RequestSeed | SitemapSeed | SyndicationSeed],
        *,
        attempt: SeedAttempt | None,
    ) -> AsyncSequence[Enqueued]:
        warn_entry("run.add_seeds", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
        fields: dict[str, object] = {"run_id": self._host.id}
        if attempt is not None:
            fields["attempt"] = _wire(attempt)
        params = RunAddSeedsParams.model_validate(fields)
        crawl = self._crawl
        return self._open_sequence(
            "run.add_seeds",
            lambda connection, order: SeedStreamReading(
                connection, params, crawl, seeds, order
            ),
        )

    def records(
        self, dataset: Dataset[R], *, after: int | None = None, fresh: bool = False
    ) -> AsyncSequence[DatasetRecord[R]]:
        """The committed Records of `dataset`, read with `async for` (ADR 0103).

        Streams committed Records of a Dataset in number order from the start or
        after `after` via `$/record` paced by `$/credit`. Follows a live Run
        unless bounded by `through`, supports `wall` and `fresh` reads, never
        slows the crawl, and fails with `dataset_unknown` or `dataset_gap`.

        Each Record's `value` is the Dataset's own type, parsed by its model
        with each field the model does not declare kept in `model_extra`; a
        Record the model refuses ends the read with `RecordInvalidError`
        naming its `number`, past which `after` resumes, once the Records
        before it are read. `through` and `wall` are not taken yet.

        Experimental: outside semver until it is promoted (ADR 0030).

        Its stream is sent when it is called; leaving an `async with` block,
        `aclose()` or releasing it cancel it at once.

        Raises:
            ClosedError: The Run is closed; nothing is sent.
            RuntimeError: No asyncio or Trio loop runs on this thread.
        """
        warn_entry("run.records", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
        params: dict[str, object] = {"run_id": self.id, "dataset": dataset.name}
        if after is not None:
            params["after"] = after
        if fresh:
            params["fresh"] = True

        def item_of(method: str, notified: object) -> DatasetRecord[R] | None:
            record = record_of(method, notified)
            return None if record is None else read_record(dataset, record)

        return self._read(
            "run.records", params, item_of, resume=resumed_records(params)
        )

    def rejected_records(
        self, dataset: Dataset[Any], *, after: int | None = None
    ) -> AsyncSequence[RejectedRecord]:
        """The rejected Records of `dataset`, read with `async for` (ADRs 0103, 0104).

        Reads a crawl Dataset's rejected Records in commit order from the start
        or after `after`, with rejection reason, paths, Hook, and request
        metadata. Follows a live Run unless bounded by `through`, never slows
        the Run, and fails with `dataset_unknown`.

        Each entry's `data` is the Record's JSON as it was pushed, never
        parsed. The read goes page after page: its first page is asked when
        it is called, each next one once the program has read on, and it ends
        once a page says the table is read to its end. `through` is not taken
        here: a handler's `ctx.run` read bounds itself.

        Experimental: outside semver until it is promoted (ADR 0030).

        Leaving an `async with` block, `aclose()` or releasing it cancel the
        read at once.

        Raises:
            ClosedError: The Run is closed; nothing is sent.
            RuntimeError: No asyncio or Trio loop runs on this thread.
        """
        return self._rejected(dataset, after, committed=False)

    async def export(
        self,
        dataset: Dataset[Any],
        *,
        format: ExportFormat | str,
        compression: ExportCompression | str | None = None,
        wall: bool | None = None,
        settings: CrawlSettings | None = None,
    ) -> AsyncExport:
        """Exports `dataset`'s committed Records into an `AsyncExport` (ADR 0103).

        Writes a Dataset Export of committed Records in number order to the
        Run's folder (`export.save_as` / `export.stream` read it). Supports
        table, JSON/XML/feed, and typed formats, `gzip`/`zstd` compression, and
        `wall` filtering. Fails with `dataset_unknown`, `setting_invalid`,
        `file_write_failed`, `sheet_capacity_exceeded`,
        `export_selection_changed`, or `csv_header_collision`.

        Experimental: outside semver until it is promoted (ADR 0030).

        Raises:
            DatasetUnknownError: `dataset` is not declared by this crawl.
            SettingInvalidError: A setting is not valid for the chosen format.
            SheetCapacityExceededError: An `xlsx` sheet passes Excel's limits.
            FileWriteFailedError: The engine's storage refused the write.
            ExportSelectionChangedError: The Run's selected Records changed
                while the Export was being built.
            CsvHeaderCollisionError: Two flattened CSV paths collided on one
                column header.
            ClosedError: The Run is closed; nothing is sent.
        """
        warn_entry("run.export", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
        fields: dict[str, object] = {
            "run_id": self._host.id,
            "dataset": dataset.name,
            "format": ExportFormat(format),
        }
        if compression is not None:
            fields["compression"] = ExportCompression(compression)
        if wall is not None:
            fields["wall"] = wall
        if settings is not None:
            fields["settings"] = settings_on_wire(settings)
        project = self._client.project
        if project is not None:
            fields["project"] = project
        params = RunExportParams.model_validate(fields)
        answer = await self._host.call("run.export", params)
        descriptor = result_of(WireExport, answer)
        return AsyncExport(self._client, descriptor, self._read)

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
        fields: dict[str, object] = {"run_id": self._host.id}
        if path is not None:
            fields["path"] = os.fspath(path)
        if include_assets is not None:
            fields["include_assets"] = include_assets
        if max_pages is not None:
            fields["max_pages"] = max_pages
        if max_bytes is not None:
            fields["max_bytes"] = max_bytes
        params = RunExportStaticParams.model_validate(fields)
        answer = await self._host.call("run.export_static", params)
        descriptor = result_of(WireStaticExport, answer)
        return AsyncStaticExport(self._client, descriptor)

    def outcomes(
        self,
        *,
        kinds: Iterable[OutcomeKind] | None = None,
        labels: Iterable[str | Label[Any]] | None = None,
        codes: Iterable[str] | None = None,
        after: int | Literal["now"] | None = None,
    ) -> AsyncSequence[CrawlRequestOutcome]:
        """A log of endings, not current state; retries supersede by `request.id`.

        Reads a crawl's outcomes from its committed state, in commit order: from the
        first, after a position, or with `after: "now"` from the next commit. Its
        filters, `kinds`, `labels` and `codes` (an Error code any of the request's
        failed attempts failed with), run in the engine. While the Run is live and
        nothing new matches, it waits for the next commit; a page says `ended` once
        the Run has ended, or has no live writer, and nothing more matches. A reader
        never slows the Run. A request `run.retry_failed` re-admits ends again, and
        its later outcome supersedes the earlier one by `request.id`.

        Experimental: outside semver until it is promoted (ADR 0030).

        Raises:
            ClosedError: The Run is closed; nothing is sent.
            RuntimeError: No asyncio or Trio loop runs on this thread.
        """
        warn_entry("run.outcomes", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
        host = self._host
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
                run_id=host.id,
                kinds=kind_list,
                labels=label_list,
                codes=code_list,
                after=cursor,
            )
            answer = await host.call("run.outcomes", params)
            return result_of(CrawlRequestOutcomes, answer)

        return self._paged(
            "run.outcomes",
            read,
            items=lambda page: page.outcomes,
            position=lambda page: page.next,
            last=lambda page: page.ended,
            credits=CREDITS,
            regrant=REGRANT,
        )

    async def failed_requests(
        self, *, blocked: bool = False
    ) -> list[CrawlRequestOutcome]:
        """Lists the requests `retry_failed` would re-admit, each with its outcome.

        Reads from a crawl's committed state the requests whose latest outcome is
        `failed`, and with `blocked` also `blocked`, each with that outcome: exactly
        those `run.retry_failed` re-admits with the same option. A skip is a decision
        and is never listed.

        Experimental: outside semver until it is promoted (ADR 0030).

        Raises:
            ClosedError: The Run is closed; nothing is sent.
        """
        warn_entry(
            "run.failed_requests", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS
        )
        params = RunFailedRequestsParams(run_id=self._host.id, blocked=blocked)
        answer = await self._host.call("run.failed_requests", params)
        return list(result_of(FailedRequests, answer).requests)

    async def retry_failed(
        self,
        *,
        blocked: bool = False,
        settings: CrawlSettings | None = None,
    ) -> int:
        """Re-admits the requests `failed_requests` lists and answers how many.

        Re-admits every crawl request whose latest outcome is `failed` (and
        `blocked` when `blocked: true`) in the same Run, preserving ID, Label,
        Payload, and depth with fresh retries; skips are never re-admitted.
        Reopens an ended Run under `settings`. Fails with `run_interrupted` or
        `label_unknown`.

        Experimental: outside semver until it is promoted (ADR 0030).

        Raises:
            RunInterruptedError: The Run has no live writer and has not ended.
            LabelUnknownError: A request to retry names a Label no longer declared.
            ClosedError: The Run is closed; nothing is sent.
        """
        warn_entry("run.retry_failed", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
        fields: dict[str, object] = {"run_id": self._host.id, "blocked": blocked}
        if settings is not None:
            fields["settings"] = settings_on_wire(settings)
        project = self._client.project
        if project is not None:
            fields["project"] = project
        params = RunRetryFailedParams.model_validate(fields)
        answer = await self._host.call("run.retry_failed", params)
        return result_of(RetriedFailed, answer).readmitted

    def _committed_records(
        self, dataset: Dataset[R], after: int | None, *, fresh: bool = False
    ) -> AsyncSequence[DatasetRecord[R]]:
        """`ctx.run.records`: the Records of `dataset` committed when it is sent.

        Snaps `dataset.page`'s `through` (empty columns, limit 1), then streams
        `run.records` bounded to `page.through` under credits through the Run's
        sequence ordering seam so unread erased or expired Records raise
        `dataset_gap` and reconnects continue via `resumed_records` (ADR 0103).
        """
        warn_entry("run.records", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
        page_params: dict[str, object] = {
            "run_id": self.id,
            "dataset": dataset.name,
            "columns": [],
            "limit": 1,
        }
        record_params: dict[str, object] = {
            "run_id": self.id,
            "dataset": dataset.name,
        }
        if after is not None:
            record_params["after"] = after
        if fresh:
            record_params["fresh"] = True

        def item_of(method: str, notified: object) -> DatasetRecord[R] | None:
            record = record_of(method, notified)
            return None if record is None else read_record(dataset, record)

        return self._open_sequence(
            "run.records",
            lambda connection, order: _CommittedRecordsReading(
                connection, page_params, record_params, item_of, order
            ),
        )

    def _rejected(
        self, dataset: Dataset[Any], after: int | None, *, committed: bool
    ) -> AsyncSequence[RejectedRecord]:
        """The rejected Records of `dataset`, followed, or `committed` when it is sent.

        A `committed` read, `ctx.run.rejected_records`, reads through the
        `rejected` count `dataset.list` answers first, the last entry's
        number since entries have no gaps, so it ends on a live Run (ADR
        0103).
        """
        warn_entry(
            "run.rejected_records", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS
        )
        host = self._host
        bound: int | None = None

        async def through() -> int | None:
            # Asked once, before the first page: every page reads through it.
            nonlocal bound
            if committed and bound is None:
                answer = await host.call(
                    "dataset.list", DatasetListParams(run_id=host.id)
                )
                summaries = result_of(DatasetList, answer).datasets
                rejected = (s.rejected for s in summaries if s.name == dataset.name)
                bound = next(rejected, 0)
            return bound

        async def read(position: int | None) -> RejectedRecords:
            # The first page is read past `after`, each next past the last.
            params = RunRejectedRecordsParams(
                run_id=host.id,
                dataset=dataset.name,
                after=after if position is None else position,
            )
            bound = await through()
            if bound is not None:
                # Set only when bounded: an unset field stays off the wire.
                params = params.model_copy(update={"through": bound})
            answer = await host.call("run.rejected_records", params)
            return result_of(RejectedRecords, answer)

        return self._paged(
            "run.rejected_records",
            read,
            items=lambda page: page.records,
            position=lambda page: page.next,
            last=lambda page: page.ended,
            credits=CREDITS,
            regrant=REGRANT,
        )

    async def finish(
        self, *, timeout: timedelta | NotGiven | None = not_given
    ) -> CrawlRunReport:
        """Waits for the crawl's Run to end and answers a crawl's report (ADR 0120).

        Lets a Run finish and answers its Run report: a Run its program drives ends at
        once, `finished` and `complete`; a crawl ends once its work items are done, and
        a keep-alive crawl (`crawl.keep_alive`), which waits for new work while nothing
        is left, ends once this call lets it and its work items are done. A Run
        something stopped first answers its report saying `stopped`. A Run that ended
        `failed` fails the call with the error that failed it, and a write at its end
        that failed, such as its Plan file's, with that write's error. Cancelling the
        call, or its `timeout` passing, which fails it with `deadline_exceeded`, ends
        only the wait.

        Left out, `timeout` takes the Run's `timeout.run`, by default none. The
        report is a crawl's: a Run's, with its request totals, its Records per
        Dataset, its Sinks, its sitemaps and the rules it learned; its
        Completeness is `incomplete` or `unverified` when a setting cut the crawl
        short, its reason naming the setting and the count it refused.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_experimental("run.finish")
        params = _finish_params(self._host.id, timeout)
        answer = await self._host.call(
            "run.finish", params, timeout_setting="timeout.run"
        )
        report = result_of(CrawlRunReport, answer)
        if self._workers is not None:
            await self._workers.stop()
        return report

    async def stop(
        self,
        *,
        timeout: timedelta | NotGiven | None = not_given,
        expected_instance: str | NotGiven | None = not_given,
    ) -> CrawlRunReport:
        """Stops the crawl's Run with a Checkpoint and answers its report, a crawl's.

        Stops a Run at its next safe point with a Checkpoint, `stopped` and `incomplete`
        as an abort by its program, resumable by its Run ID, and answers its Run report;
        an ended Run's report is answered as it is. By default, waiting for the safe
        point is bounded by `timeout.close` and the safe point then waits up to
        `timeout.close` for any running Effect bodies to settle; an explicit `timeout`
        bounds the whole wait (or `null` for no bound). Past the bound, the call fails
        with `deadline_exceeded` and the Run still stops. A Run that ended `failed`
        fails the call as `run.finish` does.

        No attempt in flight commits, and its work items return to pending.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_experimental("run.stop")
        params = _stop_params(
            self._host.id, timeout, expected_instance=expected_instance
        )
        answer = await self._host.call(
            "run.stop", params, timeout_setting="timeout.close"
        )
        report = result_of(CrawlRunReport, answer)
        if self._workers is not None:
            await self._workers.stop()
        return report

    async def report(self) -> CrawlRunReport:
        """Reads the crawl's Run report, a crawl's.

        Reads a Run's report: at once for a Run that ended, and at its end for a live
        one, which the read never ends. A Run another engine works is read through that
        engine, and one no engine works from its committed state, never taking its
        writer lock. A Run that has no live writer and has not ended fails with
        `run_interrupted`, whose `fix` names a start with its Run ID, and a Run ID the
        Run index does not list with `run_not_found`.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_experimental("run.report")
        params = RunParams(run_id=self._host.id)
        return result_of(CrawlRunReport, await self._host.call("run.report", params))

    async def report_so_far(self) -> RunReportSoFar:
        """Reads a Continuous crawl's report while it runs.

        Reads a Continuous crawl's report while it runs: its Lifecycle, Usage,
        Learned rules, Sinks, warnings and Freshness, built from the same parts as
        the Run report, with no Verdict and no Completeness. A Run another engine
        works is read through that engine, and one no engine works from its
        committed state, never taking its writer lock. On a Run that is not a
        Continuous crawl, fails with `run_not_continuous`; on a Run ID the Run
        index does not list, fails with `run_not_found`.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_entry("run.report_so_far", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
        params = RunParams(run_id=self._host.id)
        return result_of(
            RunReportSoFar, await self._host.call("run.report_so_far", params)
        )

    def progress(self) -> AsyncSequence[CrawlRunProgress]:
        """Follows the crawl's progress, a crawl's (ADR 0120), read with `async for`.

        Reads a Run's progress: what it does and why it waits. Without `after`, it
        answers at once; given `after`, the position of the value the reader last read,
        it waits for a change and answers the latest value, so values in between are
        coalesced. The value whose `last` is true ends the sequence: the Run ended, and
        its `lifecycle` and `stop_reason` say how, or no engine works it (`writer:
        none`) until a start with its Run ID resumes it. A Run another engine works is
        read through that engine, the owner the Run index names, and one no engine works
        from its committed state; a read never takes the Run's writer lock. A Run ID the
        Run index does not list fails with `run_not_found`.

        Each value is a crawl's: a Run's progress with its requests by state, its
        concurrency, the requests in flight, the domains it waits on and whether
        it waits idle, read as a Run's progress is.

        Experimental: outside semver until it is promoted (ADR 0030).

        Raises:
            ClosedError: The Run is closed; nothing is sent.
            RuntimeError: No asyncio or Trio loop runs on this thread.
        """
        return self._progress(CrawlRunProgress)

    async def _close(self) -> None:
        """Cancels each attempt still running and waits for its answer, then closes.

        A request leased after the close began is answered `closed`.
        """
        self._stopping = True
        attempts = list(self._attempts)
        for attempt in attempts:
            attempt.cancel()
        for attempt in attempts:
            await attempt.answered.wait()
        try:
            await super()._close()
        finally:
            try:
                if self._workers is not None:
                    await self._workers.stop()
            finally:
                await self._crawls.forget(self)

    async def _handle(
        self, request: CrawlRequestHandleParams, attempt: Attempt
    ) -> dict[str, object]:
        """Runs the handler of the request's Label on its attempt.

        Raises:
            HandlerFailedError: The Label has no handler, or the handler
                raised an exception of its own.
            ClosedError: The Run is closed, which stopped the attempt.
        """
        return await handle_crawl_request(
            self,
            crawl=self._crawl,
            request=request,
            attempt=attempt,
            attempts=self._attempts,
            stopping=self._stopping,
            run_host=self._host,
            async_key_value_store=self._attempt_key_value_store,
            stopped=self._stopped,
        )

    async def _handle_hook(
        self, request: CrawlHookHandleParams, attempt: Attempt
    ) -> dict[str, object]:
        """Runs the declared Hook in code named by `request.hook` (ADR 0104)."""
        return await handle_crawl_hook(
            self,
            crawl=self._crawl,
            request=request,
            attempt=attempt,
            attempts=self._attempts,
            stopping=self._stopping,
            run_host=self._host,
            async_key_value_store=self._attempt_key_value_store,
            stopped=self._stopped,
        )

    def _stopped(self) -> ClosedError:
        """The `closed` an attempt the Run's close stopped is answered with."""
        fix = (
            "Keep the Run open until its crawl is done, or start it again by its"
            " Run ID."
        )
        return ClosedError(
            f"the Run {self.id} is closed, which stopped the handler's attempt",
            fix=fix,
        )


class CrawlRun(Run):
    """A crawl's Run of the sync API, opened by `Foxhound.start_crawl` (ADR 0102).

    Any number of threads may share it. A program never constructs one.
    Leaving a `with` block or `close()` stops each handler's attempt still
    running, its call in flight included, then the Run.
    """

    def __init__(self, loop: PrivateLoop, run: AsyncCrawlRun) -> None:
        """Takes its Connection's private loop and the crawl's Run it drives there.

        Built on the loop as the Run opens, before the engine leases any
        work item to its handlers, which call through it.
        """
        super().__init__(loop, run)
        self._crawl_run = run
        register_threaded_attempt_host(
            run,
            ThreadedAttemptHost(loop, self._host, self._attempt_key_value_store),
        )

    def seeds(self) -> list[Enqueued]:
        """Each seed's original answer in order, with no round trip (ADR 0102).

        Lists each seed's answer, in the order the crawl's start gave them, as
        the Frontier answered it when the Run began: added, with its crawl
        request's ID and its URL as parsed, or not added, with its reason
        (`duplicate`, `domain_policy`, `unsupported_scheme`, `invalid_url` or a
        cap's name). A relative seed is `invalid_url`, since nothing gives it a
        base. So a crawl that does nothing says why. Read from the Run's
        committed state, so it works on a Run no program holds.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        return self._crawl_run.seeds()

    @overload
    def add_seed(
        self, seed_or_url: RequestSeed | SitemapSeed | SyndicationSeed
    ) -> Enqueued: ...
    @overload
    def add_seed(
        self,
        seed_or_url: str,
        label: Label[None] | str,
        *,
        method: str | None = None,
        body: bytes | None = None,
        headers: Mapping[str, str] | None = None,
        priority: int | None = None,
        forefront: bool | None = None,
        key: str | None = None,
    ) -> Enqueued: ...
    @overload
    def add_seed(
        self,
        seed_or_url: str,
        label: Label[M],
        payload: M,
        *,
        method: str | None = None,
        body: bytes | None = None,
        headers: Mapping[str, str] | None = None,
        priority: int | None = None,
        forefront: bool | None = None,
        key: str | None = None,
    ) -> Enqueued: ...
    @overload
    def add_seed(
        self,
        seed_or_url: str,
        label: Label[JSONObject],
        payload: JSONObject,
        *,
        method: str | None = None,
        body: bytes | None = None,
        headers: Mapping[str, str] | None = None,
        priority: int | None = None,
        forefront: bool | None = None,
        key: str | None = None,
    ) -> Enqueued: ...
    def add_seed(
        self,
        seed_or_url: RequestSeed | SitemapSeed | SyndicationSeed | str,
        label: Label[Any] | str | None = None,
        payload: object = None,
        *,
        method: str | None = None,
        body: bytes | None = None,
        headers: Mapping[str, str] | None = None,
        priority: int | None = None,
        forefront: bool | None = None,
        key: str | None = None,
    ) -> Enqueued:
        """Adds one seed to the running crawl (`run.add_seed`), as the async Run's.

        Adds one seed to a running crawl, `run.addSeed`, admitted and answered
        as soon as the Run state accepts it (written with the next Run-state
        batch at the default durability, or committed before answering at
        `full`), and answers as an enqueue does: added, with its crawl request's
        ID and its URL as parsed, or not added, with its reason (`duplicate`,
        `unsupported_scheme`, `invalid_url` or a cap's name). A relative seed is
        `invalid_url`. An idle `crawl.keep_alive` crawl takes it and goes on.
        Through a handler's context, naming its `attempt`, it is staged with
        that attempt: once the attempt ended it fails with `attempt_ended`. A
        Run this engine does not run as a live crawl, or a crawl already ending
        its Run, fails with `run_not_found`.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        run = self._crawl_run
        internals = crawl_run_internals(run)
        candidate = build_seed_for_crawl(
            internals.crawl,
            seed_or_url,
            label,
            payload,
            method,
            body,
            headers,
            priority,
            forefront,
            key,
        )
        return call_sync(
            self._loop,
            "run.add_seed",
            functools.partial(internals.add_seed, run, candidate, attempt=None),
        )

    def add_seeds(
        self, seeds: Iterable[RequestSeed | SitemapSeed | SyndicationSeed]
    ) -> Sequence[Enqueued]:
        """Streams seeds to the running crawl (`run.add_seeds`), as the async Run's.

        Takes a stream of seeds for a running crawl, `run.addSeeds`, and answers
        each as `run.add_seed` does, in order, so a million seeds never sit in
        memory. The engine grants the call 256 credits with `$/credit`, one seed
        each; the Client sends seeds in `$/seeds {id, seeds, end?}` batches,
        never more than its credits, and the engine admits each batch (staged
        with `attempt` when named, or written with the next Run-state batch at
        default durability), sends its answers in one `$/enqueued {id, answers}`
        and grants as many credits again. Once it answered the batch marked
        `end`, the call answers how many seeds were added and how many were not.
        Cancelling it keeps the seeds already answered. A batch beyond the
        credits granted, or a seed that is no seed, fails the call with
        `invalid_params`; a Run this engine does not run as a live crawl, or a
        crawl already ending its Run, fails with `run_not_found`.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        run = self._crawl_run
        return open_sequence(
            self._loop,
            "run.add_seeds",
            lambda: crawl_run_internals(run).add_seeds(run, seeds, attempt=None),
        )

    def records(
        self, dataset: Dataset[R], *, after: int | None = None, fresh: bool = False
    ) -> Sequence[DatasetRecord[R]]:
        """The committed Records of `dataset`, read with `for`, as the async Run's.

        Streams committed Records of a Dataset in number order from the start or
        after `after` via `$/record` paced by `$/credit`. Follows a live Run
        unless bounded by `through`, supports `wall` and `fresh` reads, never
        slows the crawl, and fails with `dataset_unknown` or `dataset_gap`.

        Each Record's `value` is the Dataset's own type, parsed by its model
        with each field the model does not declare kept in `model_extra`; a
        Record the model refuses ends the read with `RecordInvalidError`
        naming its `number`, past which `after` resumes, once the Records
        before it are read. `through` and `wall` are not taken yet.

        Experimental: outside semver until it is promoted (ADR 0030).

        Any thread may read it. Leaving a `with` block, `close()` or
        releasing it cancel its read at once.

        Raises:
            ClosedError: The Run or its Connection is closed; nothing is sent.
        """
        run = self._crawl_run
        return open_sequence(
            self._loop,
            "run.records",
            lambda: run.records(dataset, after=after, fresh=fresh),
            warn=("run.records", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS),
        )

    def rejected_records(
        self, dataset: Dataset[Any], *, after: int | None = None
    ) -> Sequence[RejectedRecord]:
        """The rejected Records of `dataset`, read with `for`, as the async Run's.

        Reads a crawl Dataset's rejected Records in commit order from the start
        or after `after`, with rejection reason, paths, Hook, and request
        metadata. Follows a live Run unless bounded by `through`, never slows
        the Run, and fails with `dataset_unknown`.

        Each entry's `data` is the Record's JSON as it was pushed, never
        parsed. The read goes page after page, each next page once the
        program has read on, and ends once a page says the table is read to
        its end. `through` is not taken here: a handler's `ctx.run` read
        bounds itself.

        Experimental: outside semver until it is promoted (ADR 0030).

        Any thread may read it. Leaving a `with` block, `close()` or
        releasing it cancel its read at once.

        Raises:
            ClosedError: The Run or its Connection is closed; nothing is sent.
        """
        run = self._crawl_run
        return open_sequence(
            self._loop,
            "run.rejected_records",
            functools.partial(run.rejected_records, dataset, after=after),
            warn=(
                "run.rejected_records",
                EXPERIMENTAL_OPERATIONS,
                DEPRECATED_OPERATIONS,
            ),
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
        """Exports `dataset`'s committed Records into an `Export`, as the async Run's.

        Writes a Dataset Export of committed Records in number order to the
        Run's folder (`export.save_as` / `export.stream` read it). Supports
        table, JSON/XML/feed, and typed formats, `gzip`/`zstd` compression, and
        `wall` filtering. Fails with `dataset_unknown`, `setting_invalid`,
        `file_write_failed`, `sheet_capacity_exceeded`,
        `export_selection_changed`, or `csv_header_collision`.

        Experimental: outside semver until it is promoted (ADR 0030).

        Raises:
            DatasetUnknownError: `dataset` is not declared by this crawl.
            SettingInvalidError: A setting is not valid for the chosen format.
            SheetCapacityExceededError: An `xlsx` sheet passes Excel's limits.
            FileWriteFailedError: The engine's storage refused the write.
            ExportSelectionChangedError: The Run's selected Records changed
                while the Export was being built.
            CsvHeaderCollisionError: Two flattened CSV paths collided on one
                column header.
            ClosedError: The Run or its Connection is closed; nothing is sent.
        """
        run = self._crawl_run
        async_export = call_sync(
            self._loop,
            "run.export",
            functools.partial(
                run.export,
                dataset,
                format=format,
                compression=compression,
                wall=wall,
                settings=settings,
            ),
        )
        return Export(self._loop, async_export)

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
        run = self._crawl_run
        async_export = call_sync(
            self._loop,
            "run.export_static",
            functools.partial(
                run.export_static,
                path=path,
                include_assets=include_assets,
                max_pages=max_pages,
                max_bytes=max_bytes,
            ),
        )
        return StaticExport(self._loop, async_export)

    def outcomes(
        self,
        *,
        kinds: Iterable[OutcomeKind] | None = None,
        labels: Iterable[str | Label[Any]] | None = None,
        codes: Iterable[str] | None = None,
        after: int | Literal["now"] | None = None,
    ) -> Sequence[CrawlRequestOutcome]:
        """A log of endings, not current state; retries supersede by `request.id`.

        Reads a crawl's outcomes from its committed state, in commit order: from the
        first, after a position, or with `after: "now"` from the next commit. Its
        filters, `kinds`, `labels` and `codes` (an Error code any of the request's
        failed attempts failed with), run in the engine. While the Run is live and
        nothing new matches, it waits for the next commit; a page says `ended` once
        the Run has ended, or has no live writer, and nothing more matches. A reader
        never slows the Run. A request `run.retry_failed` re-admits ends again, and
        its later outcome supersedes the earlier one by `request.id`.

        Experimental: outside semver until it is promoted (ADR 0030).

        Raises:
            ClosedError: The Run or its Connection is closed; nothing is sent.
        """
        run = self._crawl_run
        kind_list = None if kinds is None else list(kinds)
        label_list = None if labels is None else list(labels)
        code_list = None if codes is None else list(codes)
        return open_sequence(
            self._loop,
            "run.outcomes",
            functools.partial(
                run.outcomes,
                kinds=kind_list,
                labels=label_list,
                codes=code_list,
                after=after,
            ),
            warn=("run.outcomes", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS),
        )

    def failed_requests(self, *, blocked: bool = False) -> list[CrawlRequestOutcome]:
        """Lists the requests `retry_failed` would re-admit, each with its outcome.

        Reads from a crawl's committed state the requests whose latest outcome is
        `failed`, and with `blocked` also `blocked`, each with that outcome: exactly
        those `run.retry_failed` re-admits with the same option. A skip is a decision
        and is never listed.

        Experimental: outside semver until it is promoted (ADR 0030).

        Raises:
            ClosedError: The Run or its Connection is closed; nothing is sent.
        """
        return call_sync(
            self._loop,
            "run.failed_requests",
            functools.partial(self._crawl_run.failed_requests, blocked=blocked),
        )

    def retry_failed(
        self,
        *,
        blocked: bool = False,
        settings: CrawlSettings | None = None,
    ) -> int:
        """Re-admits the requests `failed_requests` lists and answers how many.

        Re-admits every crawl request whose latest outcome is `failed` (and
        `blocked` when `blocked: true`) in the same Run, preserving ID, Label,
        Payload, and depth with fresh retries; skips are never re-admitted.
        Reopens an ended Run under `settings`. Fails with `run_interrupted` or
        `label_unknown`.

        Experimental: outside semver until it is promoted (ADR 0030).

        Raises:
            RunInterruptedError: The Run has no live writer and has not ended.
            LabelUnknownError: A request to retry names a Label no longer declared.
            ClosedError: The Run or its Connection is closed; nothing is sent.
        """
        return call_sync(
            self._loop,
            "run.retry_failed",
            functools.partial(
                self._crawl_run.retry_failed, blocked=blocked, settings=settings
            ),
        )

    def finish(
        self, *, timeout: timedelta | NotGiven | None = not_given
    ) -> CrawlRunReport:
        """Waits for the crawl's Run to end and answers its report, as the async Run's.

        Lets a Run finish and answers its Run report: a Run its program drives ends at
        once, `finished` and `complete`; a crawl ends once its work items are done, and
        a keep-alive crawl (`crawl.keep_alive`), which waits for new work while nothing
        is left, ends once this call lets it and its work items are done. A Run
        something stopped first answers its report saying `stopped`. A Run that ended
        `failed` fails the call with the error that failed it, and a write at its end
        that failed, such as its Plan file's, with that write's error. Cancelling the
        call, or its `timeout` passing, which fails it with `deadline_exceeded`, ends
        only the wait.

        Left out, `timeout` takes the Run's `timeout.run`, by default none. The
        report is a crawl's: a Run's, with its request totals, its Records per
        Dataset, its Sinks, its sitemaps and the rules it learned; its
        Completeness is `incomplete` or `unverified` when a setting cut the crawl
        short, its reason naming the setting and the count it refused.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_experimental("run.finish")
        params = _finish_params(self._host.id, timeout)
        answer = self._host.call("run.finish", params, timeout_setting="timeout.run")
        return result_of(CrawlRunReport, answer)

    def stop(
        self,
        *,
        timeout: timedelta | NotGiven | None = not_given,
        expected_instance: str | NotGiven | None = not_given,
    ) -> CrawlRunReport:
        """Stops the crawl's Run and answers its report, as the async Run's.

        Stops a Run at its next safe point with a Checkpoint, `stopped` and `incomplete`
        as an abort by its program, resumable by its Run ID, and answers its Run report;
        an ended Run's report is answered as it is. By default, waiting for the safe
        point is bounded by `timeout.close` and the safe point then waits up to
        `timeout.close` for any running Effect bodies to settle; an explicit `timeout`
        bounds the whole wait (or `null` for no bound). Past the bound, the call fails
        with `deadline_exceeded` and the Run still stops. A Run that ended `failed`
        fails the call as `run.finish` does.

        No attempt in flight commits, and its work items return to pending.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_experimental("run.stop")
        params = _stop_params(
            self._host.id, timeout, expected_instance=expected_instance
        )
        answer = self._host.call("run.stop", params, timeout_setting="timeout.close")
        return result_of(CrawlRunReport, answer)

    def report(self) -> CrawlRunReport:
        """Reads the crawl's Run report, as the async Run's.

        Reads a Run's report: at once for a Run that ended, and at its end for a live
        one, which the read never ends. A Run another engine works is read through that
        engine, and one no engine works from its committed state, never taking its
        writer lock. A Run that has no live writer and has not ended fails with
        `run_interrupted`, whose `fix` names a start with its Run ID, and a Run ID the
        Run index does not list with `run_not_found`.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_experimental("run.report")
        params = RunParams(run_id=self._host.id)
        return result_of(CrawlRunReport, self._host.call("run.report", params))

    def report_so_far(self) -> RunReportSoFar:
        """Reads a Continuous crawl's report while it runs, as the async Run's.

        Reads a Continuous crawl's report while it runs: its Lifecycle, Usage,
        Learned rules, Sinks, warnings and Freshness, built from the same parts as
        the Run report, with no Verdict and no Completeness. A Run another engine
        works is read through that engine, and one no engine works from its
        committed state, never taking its writer lock. On a Run that is not a
        Continuous crawl, fails with `run_not_continuous`; on a Run ID the Run
        index does not list, fails with `run_not_found`.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_entry("run.report_so_far", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
        params = RunParams(run_id=self._host.id)
        return result_of(RunReportSoFar, self._host.call("run.report_so_far", params))

    def progress(self) -> Sequence[CrawlRunProgress]:
        """Follows the crawl's progress, read with `for`, as the async Run's.

        Reads a Run's progress: what it does and why it waits. Without `after`, it
        answers at once; given `after`, the position of the value the reader last read,
        it waits for a change and answers the latest value, so values in between are
        coalesced. The value whose `last` is true ends the sequence: the Run ended, and
        its `lifecycle` and `stop_reason` say how, or no engine works it (`writer:
        none`) until a start with its Run ID resumes it. A Run another engine works is
        read through that engine, the owner the Run index names, and one no engine works
        from its committed state; a read never takes the Run's writer lock. A Run ID the
        Run index does not list fails with `run_not_found`.

        Experimental: outside semver until it is promoted (ADR 0030).

        Raises:
            ClosedError: The Run is closed; nothing is sent.
        """
        # Its async twin reads each value as a crawl's progress.
        return cast("Sequence[CrawlRunProgress]", super().progress())


class _CommittedRecordsReading(Generic[R]):
    """Committed-bound `run.records` stream opened through `AsyncRun._open_sequence`.

    Holds the Run's call order until `dataset.page` (empty columns, limit 1)
    is written, then streams `run.records` bounded to `page.through` under
    `$/credit` pacing with `resumed_records` reconnect continuation and
    immediate cancellation on close or release (ADR 0103).
    """

    regrant = REGRANT

    def __init__(
        self,
        connection: Streams,
        page_params: Mapping[str, object],
        record_params: Mapping[str, object],
        item_of: Callable[[str, object], DatasetRecord[R] | None],
        order: Order,
    ) -> None:
        """Takes the connection, snapshot/record params, item parser, and Run order."""
        self._connection = connection
        self._page_params = page_params
        self._record_params = record_params
        self._item_of = item_of
        self._order = order
        self._previous, self._sent = order.hold()
        self._closing: tuple[anyio.Event | None, anyio.Event] | None = None
        self._close_asked = anyio.Event()
        self._id: int | None = None
        self.received: collections.deque[DatasetRecord[R]] = collections.deque()
        self.ended = False
        self.closed = False
        self.failure: BaseGoodfetchError | None = None
        self._changed = anyio.Event()

    async def changed(self) -> None:
        """Waits until a Record arrives, the stream ends, or it is closed."""
        await self._changed.wait()

    def close(self) -> None:
        """Stops reading and cancels the active call after earlier holds."""
        if self.closed:
            return
        self.closed = True
        self.received.clear()
        self._cancel()
        self._wake()

    def _cancel(self) -> None:
        if not self.ended and self._closing is None:
            self._closing = self._order.hold()
            self._close_asked.set()

    async def grant(self, credits: int) -> None:
        """Grants the engine `credits` more Records."""
        if self._id is None:
            return
        with anyio.CancelScope(shield=True):
            await self._connection.notify(
                "$/credit", {"id": self._id, "credits": credits}
            )

    async def run(self) -> None:
        """Snaps committed `through` via `dataset.page` and streams `run.records`."""
        try:
            await wait_for(self._previous)
            if not self.closed:
                await self._call()
        except Exception:
            logging.getLogger(CLIENT_LOGGER).exception(
                "invariant: run.records committed sequence failed"
            )
        finally:
            self.ended = True
            self._sent.set()
            self._wake()
            await self._release_close()

    async def _call(self) -> None:
        written = anyio.Event()

        def page_sent(_call_id: int) -> None:
            self._sent.set()

        def records_sent(call_id: int) -> None:
            self._id = call_id
            written.set()

        async with anyio.create_task_group() as group:
            group.start_soon(self._grant_first, written)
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

    async def _grant_first(self, written: anyio.Event) -> None:
        await written.wait()
        await self.grant(CREDITS)

    async def _cancel_when_closed(self, call: anyio.CancelScope) -> None:
        await self._close_asked.wait()
        if self._closing is not None:
            await wait_for(self._closing[0])
        call.cancel()

    async def _release_close(self) -> None:
        if self._closing is None:
            return
        previous, closed = self._closing
        with anyio.CancelScope(shield=True):
            await wait_for(previous)
        closed.set()

    def _notified(self, method: str, params: object) -> None:
        if self.closed or self.failure is not None:
            return
        try:
            item = self._item_of(method, params)
        except BaseGoodfetchError as error:
            self.failure = error
            self._cancel()
            self._wake()
            return
        if item is not None:
            self.received.append(item)
            self._wake()

    def _wake(self) -> None:
        changed, self._changed = self._changed, anyio.Event()
        changed.set()


class CrawlRuns:
    """The crawls' Runs started on one Connection, which its handlers serve.

    It serves the engine's `crawl_request.handle` requests: each goes to the
    Run its `run_id` names, once that Run's start is answered.
    """

    def __init__(self, connection: ClientConnection) -> None:
        """Serves `crawl_request.handle` and `crawl_hook.handle` on `connection`."""
        self._connection = connection
        self._runs: dict[str, tuple[AsyncCrawlRun, _Handle, _HandleHook]] = {}
        self._starting: set[anyio.Event] = set()
        self._pending_run_handlers: dict[
            str, tuple[AsyncCrawl | Crawl, PrivateLoop | None]
        ] = {}
        self._pending_run_hooks: dict[
            str, tuple[AsyncCrawl | Crawl, PrivateLoop | None]
        ] = {}
        self._next_ephemeral_id = 0
        self._reading: tuple[anyio.CancelScope, anyio.Event] | None = None
        """What stops the read its crawls' Runs hold, and when it stopped."""
        connection.serve("crawl_request.handle", self._served)
        connection.serve("crawl_hook.handle", self._served_hook)

    async def _run_ephemeral(
        self,
        prefix: str,
        pending: dict[str, tuple[AsyncCrawl | Crawl, PrivateLoop | None]],
        crawl: AsyncCrawl | Crawl,
        params: _EphemeralParams,
        invoke: Callable[
            [AsyncFoxhoundOperations, _EphemeralParams],
            Awaitable[_EphemeralResult],
        ],
        *,
        loop: PrivateLoop | None = None,
    ) -> _EphemeralResult:
        self._next_ephemeral_id += 1
        request_id = f"{prefix}-{self._next_ephemeral_id}"
        wire_params = params.model_copy(update={"request_id": request_id})
        pending[request_id] = (crawl, loop)
        try:
            operations = AsyncFoxhoundOperations(self._connection)
            return await invoke(operations, wire_params)
        finally:
            pending.pop(request_id, None)

    async def run_handler(
        self,
        crawl: AsyncCrawl | Crawl,
        params: CrawlRunHandlerParams,
        *,
        loop: PrivateLoop | None = None,
    ) -> CrawlRunHandlerResult:
        """Runs one ephemeral `crawl.run_handler` attempt on this Connection."""
        return await self._run_ephemeral(
            "run-handler",
            self._pending_run_handlers,
            crawl,
            params,
            lambda ops, wire: ops.crawl_run_handler(wire),
            loop=loop,
        )

    async def run_hook(
        self,
        crawl: AsyncCrawl | Crawl,
        params: CrawlRunHookParams,
        *,
        loop: PrivateLoop | None = None,
    ) -> CrawlRunHookResult:
        """Runs one ephemeral `crawl.run_hook` call on this Connection."""
        return await self._run_ephemeral(
            "run-hook",
            self._pending_run_hooks,
            crawl,
            params,
            lambda ops, wire: ops.crawl_run_hook(wire),
            loop=loop,
        )

    async def start(
        self,
        crawl: AsyncCrawl | CodeFreeCrawl,
        *,
        seeds: Iterable[RequestSeed | SitemapSeed | SyndicationSeed],
        run_id: str | None,
        checkpoint: str | os.PathLike[str] | None = None,
        tags: Iterable[str] | None,
        limits: Limits | None,
        timeout: timedelta | NotGiven | None = not_given,
        settings: CrawlSettings | None,
        recording: Recording | None = None,
        detached: bool,
        workers: int = 1,
        resend: bool = True,
        dispatch_timeout: timedelta | None = None,
        on_dispatch: Callable[[], None] | None = None,
    ) -> AsyncCrawlRun:
        """Starts `crawl` from `seeds`: `AsyncFoxhound.start_crawl`.

        Raises:
            LabelUnhandledError: A Label has no handler; nothing is sent.
            LabelUnknownError: A seed names a Label `crawl` does not declare.
            CrawlNotImportableError: `workers > 1` on a Crawl not defined at
                module level.
            ClosedError: The Connection is closed; nothing is sent.
        """
        served = (
            None if isinstance(crawl, CrawlDeclaration | CrawlExtraction) else crawl
        )
        return await self._start(
            crawl,
            functools.partial(self._opened, served, detached),
            seeds=seeds,
            run_id=run_id,
            checkpoint=checkpoint,
            tags=tags,
            limits=limits,
            timeout=timeout,
            settings=settings,
            recording=recording,
            detached=detached,
            workers=workers,
            resend=resend,
            dispatch_timeout=dispatch_timeout,
            on_dispatch=on_dispatch,
        )

    async def start_threaded(
        self,
        loop: PrivateLoop,
        crawl: Crawl | CodeFreeCrawl,
        *,
        seeds: Iterable[RequestSeed | SitemapSeed | SyndicationSeed],
        run_id: str | None,
        checkpoint: str | os.PathLike[str] | None = None,
        tags: Iterable[str] | None,
        limits: Limits | None,
        timeout: timedelta | NotGiven | None = not_given,
        settings: CrawlSettings | None,
        recording: Recording | None = None,
        detached: bool,
        workers: int = 1,
        resend: bool = True,
        dispatch_timeout: timedelta | None = None,
        on_dispatch: Callable[[], None] | None = None,
        caller_site: CallerSite | None = None,
    ) -> CrawlRun:
        """Starts the sync `crawl` from `seeds` on `loop`: `Foxhound.start_crawl`.

        Raises:
            LabelUnhandledError: A Label has no handler; nothing is sent.
            LabelUnknownError: A seed names a Label `crawl` does not declare.
            CrawlNotImportableError: `workers > 1` on a Crawl not defined at
                module level.
            ClosedError: The Connection is closed; nothing is sent.
        """
        threaded: list[CrawlRun] = []
        served = (
            None if isinstance(crawl, CrawlDeclaration | CrawlExtraction) else crawl
        )

        def opened(
            started: RunStarted, seeds: list[Enqueued], record_path: str | None
        ) -> AsyncCrawlRun:
            run = self._opened(served, detached, started, seeds, record_path)
            threaded.append(CrawlRun(loop, run))
            return run

        await self._start(
            crawl,
            opened,
            seeds=seeds,
            run_id=run_id,
            checkpoint=checkpoint,
            tags=tags,
            limits=limits,
            timeout=timeout,
            settings=settings,
            recording=recording,
            detached=detached,
            workers=workers,
            resend=resend,
            dispatch_timeout=dispatch_timeout,
            on_dispatch=on_dispatch,
            caller_site=caller_site,
        )
        return threaded[0]

    async def _start(
        self,
        crawl: AsyncCrawl | Crawl | CodeFreeCrawl,
        opened: Callable[[RunStarted, list[Enqueued], str | None], AsyncCrawlRun],
        *,
        seeds: Iterable[RequestSeed | SitemapSeed | SyndicationSeed],
        run_id: str | None,
        checkpoint: str | os.PathLike[str] | None = None,
        tags: Iterable[str] | None,
        limits: Limits | None,
        timeout: timedelta | NotGiven | None = not_given,
        settings: CrawlSettings | None,
        recording: Recording | None = None,
        detached: bool,
        workers: int = 1,
        resend: bool = True,
        dispatch_timeout: timedelta | None = None,
        on_dispatch: Callable[[], None] | None = None,
        caller_site: CallerSite | None = None,
    ) -> AsyncCrawlRun:
        """Sends `crawl.start`, and `opened` builds the Run it answers.

        Raises:
            SettingInvalidError: A `limits` amount the SDK cannot turn
                exactly, an invalid `timeout`, or `workers < 1`; nothing is sent.
            CrawlNotImportableError: `workers > 1` on a Crawl not defined at
                module level; nothing is sent.
        """
        self._connection.ensure_owner("crawl.start")
        handler_crawl = (
            None if isinstance(crawl, CrawlDeclaration | CrawlExtraction) else crawl
        )
        plan = prepare_workers(handler_crawl, workers)
        target = None if plan is None else self._connection.worker_target
        if plan is not None and target is None:
            raise mark_local_validation(
                CrawlNotImportableError(
                    "this Connection has no private endpoint or Daemon address for "
                    "extra worker processes",
                    fix=(
                        "Connect to an Attached engine or a Daemon before starting a "
                        "crawl with workers > 1."
                    ),
                    details={"module": plan.module, "export": plan.export},
                )
            )
        sent_seeds = list(seeds)
        fields = _crawl_shape(crawl, sent_seeds)
        fields["seeds"] = [_wire(sent) for sent in sent_seeds]
        prepared = await async_prepare_run_inputs(
            self._connection,
            run_id=run_id,
            checkpoint=checkpoint,
            tags=tags,
            limits=limits,
            timeout=timeout,
            settings=settings,
            recording=recording,
            detached=detached,
            caller_site=caller_site,
        )
        fields.update(prepared.fields)
        record_path = prepared.record_path
        params = CrawlStartParams.model_construct(None, **fields)
        starting = anyio.Event()
        self._starting.add(starting)
        started_seeds: list[Enqueued] = []

        async def start_crawl() -> RunStarted:
            from goodfetch_foxhound.generated.models import CrawlStarted

            crawl_started = result_of(
                CrawlStarted,
                await self._connection.call(
                    "crawl.start",
                    params,
                    resend=resend,
                    dispatch_timeout=dispatch_timeout,
                    on_dispatch=on_dispatch,
                ),
            )
            if crawl_started.seeds:
                started_seeds.extend(crawl_started.seeds)
            return RunStarted(
                run_id=crawl_started.run_id,
                lifecycle=crawl_started.lifecycle,
                started_as=crawl_started.started_as,
                needs=crawl_started.needs,
            )

        pool = (
            await spawn_workers(plan, target)
            if plan is not None and target is not None
            else None
        )
        try:
            run = await self._connection.start_run(
                "crawl.start",
                start_crawl,
                lambda started: opened(started, started_seeds, record_path),
            )
        except BaseException:
            if pool is not None:
                await pool.stop()
            raise
        finally:
            self._starting.discard(starting)
            starting.set()
        if pool is not None:
            if run.started_as == "ended":
                await pool.stop()
            else:
                try:
                    await pool.join(run.id)
                    crawl_run_internals(run).set_workers(run, pool)
                except BaseException:
                    await pool.stop()
                    await run.close()
                    raise
        return run

    async def forget(self, run: AsyncCrawlRun) -> None:
        """Forgets a closed crawl's Run; a later start of its Run ID holds its own.

        Once no crawl's Run is left, it stops reading between calls.
        """
        held = self._runs.get(run.id)
        if held is not None and held[0] is run:
            del self._runs[run.id]
        if self._runs or self._reading is None:
            return
        scope, ended = self._reading
        self._reading = None
        scope.cancel()
        await ended.wait()

    def hold(
        self, run: AsyncCrawlRun, handle: _Handle, handle_hook: _HandleHook
    ) -> None:
        """Holds a crawl's Run just opened, whose attempts and Hooks it serves.

        While it holds one, it reads the engine's messages between calls.
        """
        self._runs[run.id] = (run, handle, handle_hook)
        if self._reading is None:
            self._reading = (anyio.CancelScope(), anyio.Event())
            spawner()(functools.partial(self._read, *self._reading))

    def _opened(
        self,
        crawl: AsyncCrawl | Crawl | None,
        detached: bool,
        started: RunStarted,
        seeds: list[Enqueued],
        record_path: str | None = None,
    ) -> AsyncCrawlRun:
        return AsyncCrawlRun(
            self._connection,
            started,
            crawl,
            self,
            seeds=seeds,
            detached=detached,
            record_path=record_path,
        )

    async def _read(self, scope: anyio.CancelScope, ended: anyio.Event) -> None:
        """Reads the engine's messages while no call does, until `scope` is cancelled.

        A crawl's handlers are leased whether or not the program waits on a
        call, so a request the engine sends between two calls is served
        then, not at the program's next call.
        """
        try:
            with scope:
                await self._connection.keep_reading()
        finally:
            ended.set()

    def _served(self, request: _Served) -> None:
        """Starts serving `request` beside the Connection's tasks."""
        spawner()(functools.partial(self._serve, request))

    def _served_hook(self, request: _Served) -> None:
        """Serves a `crawl_hook.handle` request beside the Connection's tasks."""
        spawner()(functools.partial(self._serve_hook, request))

    async def _serve(self, request: _Served) -> None:
        attempt = Attempt()
        try:
            await request.serve(
                functools.partial(self._handle, request.params, attempt)
            )
        finally:
            attempt.end()

    async def _serve_hook(self, request: _Served) -> None:
        attempt = Attempt()
        try:
            await request.serve(
                functools.partial(self._handle_hook, request.params, attempt)
            )
        finally:
            attempt.end()

    async def _resolve_or_ephemeral_run(
        self,
        *,
        pending_map: dict[str, tuple[AsyncCrawl | Crawl, PrivateLoop | None]],
        request_id: str,
        run_id: RunId,
        not_found_message: str,
        run_ephemeral: Callable[[AsyncCrawlRun], Awaitable[dict[str, object]]],
        run_held: Callable[
            [tuple[AsyncCrawlRun, _Handle, _HandleHook]],
            Awaitable[dict[str, object]],
        ],
    ) -> dict[str, object]:
        pending = pending_map.pop(request_id, None)
        if pending is not None:
            crawl, loop = pending
            started = RunStarted(
                run_id=run_id,
                started_as=StartedAs.new,
                lifecycle=Lifecycle.running,
                needs=Product.foxhound,
            )
            ephemeral = AsyncCrawlRun(
                self._connection,
                started,
                crawl,
                self,
                seeds=[],
                detached=True,
                hold=False,
            )
            # Keep a reference to the sync CrawlRun wrapper while the
            # handler or Hook runs so `_threaded[ephemeral]` stays alive.
            sync_wrapper = CrawlRun(loop, ephemeral) if loop is not None else None
            try:
                return await run_ephemeral(ephemeral)
            finally:
                del sync_wrapper
        key = run_id.root
        if key not in self._runs:
            # Its start's answer may not be read yet.
            for starting in list(self._starting):
                await starting.wait()
        held = self._runs.get(key)
        if held is None:
            raise RunNotFoundError(not_found_message, details={"run_id": key})
        return await run_held(held)

    async def _handle(self, params: object, attempt: Attempt) -> dict[str, object]:
        """Hands the request to the Run it names, once its start is answered.

        Raises:
            RunNotFoundError: No crawl started on this Connection runs it.
        """
        request = result_of(CrawlRequestHandleParams, params)
        run_id = request.run_id.root
        return await self._resolve_or_ephemeral_run(
            pending_map=self._pending_run_handlers,
            request_id=request.crawl_request.id,
            run_id=request.run_id,
            not_found_message=(
                f"the crawl request {request.crawl_request.id} names the Run "
                f"{run_id}, which no crawl started on this Connection runs"
            ),
            run_ephemeral=lambda ephemeral: crawl_run_internals(ephemeral).handle(
                ephemeral, request, attempt
            ),
            run_held=lambda held: held[1](request, attempt),
        )

    async def _handle_hook(self, params: object, attempt: Attempt) -> dict[str, object]:
        """Hands a `crawl_hook.handle` call to the Run it names."""
        request = result_of(CrawlHookHandleParams, params)
        run_id = request.run_id.root
        return await self._resolve_or_ephemeral_run(
            pending_map=self._pending_run_hooks,
            request_id=request.crawl_request.id,
            run_id=request.run_id,
            not_found_message=(
                f"the Hook call `{request.hook}` names the Run {run_id}, "
                "which no crawl started on this Connection runs"
            ),
            run_ephemeral=lambda ephemeral: crawl_run_internals(ephemeral).handle_hook(
                ephemeral, request, attempt
            ),
            run_held=lambda held: held[2](request, attempt),
        )


def _finish_params(
    run_id: RunId, timeout: timedelta | NotGiven | None
) -> RunFinishParams:
    """`run.finish`'s params, its `timeout` off the wire when not given."""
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
    """`run.stop`'s params, its `timeout` off the wire when not given."""
    params = RunStopParams(run_id=run_id)
    if not isinstance(timeout, NotGiven):
        params.timeout = timeout_of(timeout, "timeout.close")
    if isinstance(expected_instance, str):
        from goodfetch_collie_client.generated.models import RunInstance

        params.expected_instance = RunInstance(expected_instance)
    return params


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


def _crawl_shape(
    crawl: AsyncCrawl | Crawl | CodeFreeCrawl,
    seeds: list[RequestSeed | SitemapSeed | SyndicationSeed],
) -> dict[str, object]:
    """What `crawl.start` takes for `crawl`: its Labels and Datasets, or itself.

    A code-free crawl goes as its `declaration` or its `extraction`.

    Raises:
        LabelUnhandledError: A Label of the program's crawl has no handler.
        LabelUnknownError: A seed names a Label the program's crawl does not
            declare.
    """
    if isinstance(crawl, CrawlDeclaration):
        return {"declaration": _wire(crawl)}
    if isinstance(crawl, CrawlExtraction):
        return {"extraction": _wire(crawl)}
    check_startable(crawl, seeds)
    labels, datasets = crawl_declaration(crawl)
    hooks = crawl_hooks(crawl)
    fields: dict[str, object] = {
        "labels": {name: _wire(label) for name, label in labels.items()}
    }
    if datasets:
        fields["datasets"] = [_wire(dataset) for dataset in datasets]
    if hooks:
        fields["hooks"] = [_wire(hook) for hook in hooks]
    return fields


def _wire(model: BaseModel) -> dict[str, object]:
    """`model` as the wire spells it, a field left unset left out."""
    return model.model_dump(
        mode="json", by_alias=True, exclude_unset=True, warnings=False
    )

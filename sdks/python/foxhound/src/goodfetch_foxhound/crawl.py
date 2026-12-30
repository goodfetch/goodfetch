"""A crawl as its program declares it (ADR 0093, as ADRs 0082, 0099 and 0103 amend it).

An `AsyncCrawl`, whose handlers are `async def` functions, or a sync
`Crawl`, whose handlers are plain functions, holds its Labels, the handler
of each and its Datasets, and no connection: it is declared at module
scope, declaring does no I/O, and two Runs started from it share nothing.
`label` types each Label by its Payload, `@crawl.handle(label)` attaches a
handler and returns it unchanged, so a test calls it as written, and
`dataset` types each Dataset by its Records. The two are siblings, neither
a subtype of the other, so a type checker refuses an `AsyncCrawl` where a
`Crawl` goes. The engine leases each work item to the handler of its
Label, which reads its crawl request, with its typed Payload, from its
context. TypeScript's `crawl.ts` is its twin.
"""

from __future__ import annotations

import inspect
from typing import TYPE_CHECKING, Any, final, overload

from goodfetch_collie_client.caller import result_of
from goodfetch_collie_client.generated.models import PageResponse
from goodfetch_collie_client.handle import NotGiven, not_given
from goodfetch_collie_client.markers import warn_entry
from goodfetch_collie_client.response import AsyncResponse, Response

from goodfetch_foxhound._crawl_core import (
    AfterResponseContextBase,
    AttemptRunBase,
    BeforeRecordCommitContextBase,
    BeforeRequestContextBase,
    CrawlContextBase,
    CrawlDeclarationBase,
    CrawlRequest,
    Dataset,
    DatasetRecord,
    Label,
    LinkPattern,
    M,
    P,
    PageHookContextBase,
    R,
    RequestChange,
    ResponseChange,
    seed,
    sitemap,
)
from goodfetch_foxhound._crawl_core import (
    AsyncCommittedReads as AsyncCommittedReads,
)
from goodfetch_foxhound._crawl_core import (
    AttemptEnding as AttemptEnding,
)
from goodfetch_foxhound._crawl_core import (
    CommittedReads as CommittedReads,
)
from goodfetch_foxhound._crawl_core import (
    HandlerAttempt as HandlerAttempt,
)
from goodfetch_foxhound._crawl_core import (
    HookEndedError as HookEndedError,
)
from goodfetch_foxhound._crawl_core import (
    HookEnding as HookEnding,
)
from goodfetch_foxhound._crawl_core import (
    build_seed_for_crawl as build_seed_for_crawl,
)
from goodfetch_foxhound._crawl_core import (
    check_startable as check_startable,
)
from goodfetch_foxhound._crawl_core import (
    crawl_declaration as crawl_declaration,
)
from goodfetch_foxhound._crawl_core import (
    crawl_hooks as crawl_hooks,
)
from goodfetch_foxhound._crawl_core import (
    crawl_origin as crawl_origin,
)
from goodfetch_foxhound._crawl_core import (
    dataset_unknown_error as dataset_unknown_error,
)
from goodfetch_foxhound._crawl_core import (
    declared_label as declared_label,
)
from goodfetch_foxhound._crawl_core import (
    encode_handler_payload as encode_handler_payload,
)
from goodfetch_foxhound._crawl_core import (
    encode_hook_result as encode_hook_result,
)
from goodfetch_foxhound._crawl_core import (
    handler_of as handler_of,
)
from goodfetch_foxhound._crawl_core import (
    hook_of as hook_of,
)
from goodfetch_foxhound._crawl_core import (
    parse_staged_record as parse_staged_record,
)
from goodfetch_foxhound._crawl_core import (
    payload_of as payload_of,
)
from goodfetch_foxhound._crawl_core import (
    read_hook_record as read_hook_record,
)
from goodfetch_foxhound._crawl_core import (
    read_record as read_record,
)
from goodfetch_foxhound._crawl_core import (
    retry_requested_error as retry_requested_error,
)
from goodfetch_foxhound._crawl_core import (
    run_handler_declaration as run_handler_declaration,
)
from goodfetch_foxhound._crawl_core import (
    run_hook_declaration as run_hook_declaration,
)
from goodfetch_foxhound._crawl_core import (
    snapshot_hook_record as snapshot_hook_record,
)
from goodfetch_foxhound._crawl_core import (
    syndication as syndication,
)
from goodfetch_foxhound.generated.errors import RecordInvalidError
from goodfetch_foxhound.generated.operations import (
    DEPRECATED_OPERATIONS,
    EXPERIMENTAL_OPERATIONS,
)

if TYPE_CHECKING:
    from collections.abc import (
        AsyncIterable,
        Awaitable,
        Callable,
        Iterable,
        Mapping,
        Sequence,
    )
    from datetime import timedelta

    from goodfetch_collie_client.generated.handles import (
        AsyncLocator,
        AsyncPage,
        Locator,
        Page,
    )
    from goodfetch_collie_client.generated.models import PageId, RunId, UrlMatcher
    from goodfetch_collie_client.handle import AsyncHandleHost, HandleHost
    from goodfetch_collie_client.json_values import JSONObject
    from goodfetch_collie_client.key_value_store import (
        AsyncKeyValueStore,
        KeyValueStore,
    )
    from goodfetch_collie_client.sequence import AsyncSequence
    from goodfetch_collie_client.sequence import Sequence as ReadSequence

    from goodfetch_foxhound.generated.models import (
        AttemptError,
        Enqueued,
        EnqueuedLinks,
        EnqueuedLinksByClickingElements,
        MatchedLink,
        RejectedRecord,
        RequestSeed,
        SitemapSeed,
        SyndicationSeed,
    )
    from goodfetch_foxhound.generated.open_values import (
        CrawlHookStage,
        FetchTier,
    )
    from goodfetch_foxhound.generated.operations import (
        AsyncFoxhoundOperations,
        FoxhoundOperations,
    )

__all__ = [
    "AfterResponseContext",
    "AsyncAfterResponseContext",
    "AsyncAttemptRun",
    "AsyncBeforeRecordCommitContext",
    "AsyncBeforeRequestContext",
    "AsyncCrawl",
    "AsyncCrawlContext",
    "AsyncPageHookContext",
    "AttemptRun",
    "BeforeRecordCommitContext",
    "BeforeRequestContext",
    "Crawl",
    "CrawlContext",
    "CrawlRequest",
    "Dataset",
    "DatasetRecord",
    "Label",
    "LinkPattern",
    "PageHookContext",
    "RequestChange",
    "ResponseChange",
    "seed",
    "sitemap",
]


@final
class AsyncBeforeRequestContext(BeforeRequestContextBase[P]):
    """Context given to an async `before_request` Hook in code (ADR 0104)."""

    def __init__(
        self,
        request: CrawlRequest[P],
        run: AsyncAttemptRun,
        tier: FetchTier | None,
        previous_error: AttemptError | None,
        ending: HookEnding | None = None,
    ) -> None:
        """Takes the request, attempt-bound Run, tier, previous error and ending."""
        super().__init__(request, tier, previous_error, ending)
        self._run = run

    @property
    def run(self) -> AsyncAttemptRun:
        """The crawl's Run bound to this attempt."""
        return self._run


@final
class BeforeRequestContext(BeforeRequestContextBase[P]):
    """Context given to a sync `before_request` Hook in code (ADR 0104)."""

    def __init__(
        self,
        request: CrawlRequest[P],
        run: AttemptRun,
        tier: FetchTier | None,
        previous_error: AttemptError | None,
        ending: HookEnding | None = None,
    ) -> None:
        """Takes the request, attempt-bound Run, tier, previous error and ending."""
        super().__init__(request, tier, previous_error, ending)
        self._run = run

    @property
    def run(self) -> AttemptRun:
        """The crawl's Run bound to this attempt."""
        return self._run


@final
class AsyncAfterResponseContext(AfterResponseContextBase[P]):
    """Context given to an async `after_response` Hook in code (ADR 0104)."""

    def __init__(
        self,
        request: CrawlRequest[P],
        run: AsyncAttemptRun,
        tier: FetchTier | None,
        response: AsyncResponse,
        ending: HookEnding | None = None,
    ) -> None:
        """Takes the request, attempt-bound Run, tier, final response and ending."""
        super().__init__(request, tier, ending)
        self._run = run
        self._response = response

    @property
    def run(self) -> AsyncAttemptRun:
        """The crawl's Run bound to this attempt."""
        return self._run

    @property
    def response(self) -> AsyncResponse:
        """The final response after redirects."""
        return self._response


@final
class AfterResponseContext(AfterResponseContextBase[P]):
    """Context given to a sync `after_response` Hook in code (ADR 0104)."""

    def __init__(
        self,
        request: CrawlRequest[P],
        run: AttemptRun,
        tier: FetchTier | None,
        response: Response,
        ending: HookEnding | None = None,
    ) -> None:
        """Takes the request, attempt-bound Run, tier, final response and ending."""
        super().__init__(request, tier, ending)
        self._run = run
        self._response = response

    @property
    def run(self) -> AttemptRun:
        """The crawl's Run bound to this attempt."""
        return self._run

    @property
    def response(self) -> Response:
        """The final response after redirects."""
        return self._response


@final
class AsyncPageHookContext(PageHookContextBase[P]):
    """Context given to an async page-stage Hook in code (ADR 0104)."""

    def __init__(
        self,
        request: CrawlRequest[P],
        run: AsyncAttemptRun,
        tier: FetchTier | None,
        stage: CrawlHookStage,
        page: AsyncPage,
    ) -> None:
        """Takes the request, attempt-bound Run, tier, stage and page."""
        super().__init__(request, tier, stage)
        self._run = run
        self._page = page

    @property
    def run(self) -> AsyncAttemptRun:
        """The crawl's Run bound to this attempt."""
        return self._run

    @property
    def page(self) -> AsyncPage:
        """Collie's page for this attempt."""
        return self._page


@final
class PageHookContext(PageHookContextBase[P]):
    """Context given to a sync page-stage Hook in code (ADR 0104)."""

    def __init__(
        self,
        request: CrawlRequest[P],
        run: AttemptRun,
        tier: FetchTier | None,
        stage: CrawlHookStage,
        page: Page,
    ) -> None:
        """Takes the request, attempt-bound Run, tier, stage and page."""
        super().__init__(request, tier, stage)
        self._run = run
        self._page = page

    @property
    def run(self) -> AttemptRun:
        """The crawl's Run bound to this attempt."""
        return self._run

    @property
    def page(self) -> Page:
        """Collie's page for this attempt."""
        return self._page


@final
class AsyncBeforeRecordCommitContext(BeforeRecordCommitContextBase[R]):
    """Context given to an async `before_record_commit` Hook in code (ADR 0104)."""

    def __init__(
        self,
        request: CrawlRequest[object],
        run: AsyncAttemptRun,
        dataset: str,
        record: R,
        ending: HookEnding | None = None,
    ) -> None:
        """Takes the request, attempt-bound Run, Dataset name, Record and ending."""
        super().__init__(request, dataset, record, ending)
        self._run = run

    @property
    def run(self) -> AsyncAttemptRun:
        """The crawl's Run bound to this attempt."""
        return self._run


@final
class BeforeRecordCommitContext(BeforeRecordCommitContextBase[R]):
    """Context given to a sync `before_record_commit` Hook in code (ADR 0104)."""

    def __init__(
        self,
        request: CrawlRequest[object],
        run: AttemptRun,
        dataset: str,
        record: R,
        ending: HookEnding | None = None,
    ) -> None:
        """Takes the request, attempt-bound Run, Dataset name, Record and ending."""
        super().__init__(request, dataset, record, ending)
        self._run = run

    @property
    def run(self) -> AttemptRun:
        """The crawl's Run bound to this attempt."""
        return self._run


@final
class AsyncAttemptRun(AttemptRunBase):
    """A crawl's Run bound to one attempt of an `AsyncCrawl` handler: `ctx.run`.

    What is written through it is staged with the attempt, so it commits
    with the attempt's Records and enqueues when the handler returns, and is
    discarded with them when the attempt ends any other way (ADRs 0093 and
    0103).

    The trap: the program's own Run value, the one `start_crawl` answered,
    captured by a handler from the code around it, is not bound. What a
    handler writes through it commits at once, outside the attempt's lease,
    and again on every attempt that runs the handler, discarded ones
    included. Write through it only state that must outlive a failed
    attempt. A program never constructs one.
    """

    def __init__(
        self,
        run_id: str,
        key_value_store: AsyncKeyValueStore,
        reads: AsyncCommittedReads,
    ) -> None:
        """Takes the Run's ID, its attempt-bound Key-value store and its reads."""
        super().__init__(run_id)
        self._reads = reads
        self.key_value_store = key_value_store
        """The Run's Key-value store, its writes staged with the attempt.

        A read sees the attempt's own writes first; other attempts and the
        program's own Run value see them once they commit, and `keys` lists
        committed keys only. Once the attempt ends, each call fails.
        """

    def records(
        self, dataset: Dataset[R], *, after: int | None = None, fresh: bool = False
    ) -> AsyncSequence[DatasetRecord[R]]:
        """The Records of `dataset` committed when it is called, read with `async for`.

        Reads, in number order, what had committed in the attempt's Run,
        from the first Record or past `after`, the number a reader last
        handled, and ends once it has read them: unlike the program's own
        Run value's `records`, it never waits for a Record to come, since the
        Run does not end while the attempt holds it, and the attempt's own
        Records commit only once its handler returns (ADR 0103). Unread
        erased or expired committed Records raise `dataset_gap`; passing
        `fresh=True` starts a fresh read of currently retained Records
        through the committed bound (combining `fresh=True` with `after`
        fails with `invalid_params`). Each Record's `value` is the Dataset's
        own type; a Record its model refuses ends the read with
        `RecordInvalidError` naming its `number`, once the Records before it
        are read. A Dataset the crawl does not declare fails with
        `dataset_unknown`.

        Experimental: outside semver until it is promoted (ADR 0030).

        Leaving an `async with` block, `aclose()` or releasing it cancel the
        read at once.
        """
        return self._reads.records(dataset, after, fresh=fresh)

    def rejected_records(
        self, dataset: Dataset[Any], *, after: int | None = None
    ) -> AsyncSequence[RejectedRecord]:
        """The rejected Records of `dataset` committed when it is called.

        Reads, with `async for`, the entries of the Dataset's rejection
        table that had committed, from the first or past `after`, the number
        a reader last handled, and ends once it has read them, without
        waiting for the next commit (ADRs 0103, 0104). Each entry's `data` is
        the Record's JSON as it was pushed, never parsed. A Dataset the crawl
        does not declare fails with `dataset_unknown`.

        Experimental: outside semver until it is promoted (ADR 0030).

        Leaving an `async with` block, `aclose()` or releasing it cancel the
        read at once.
        """
        return self._reads.rejected_records(dataset, after)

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
        """Adds one seed staged with this attempt (`run.add_seed`, ADR 0093).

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
            self._reads.crawl,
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
        return await self._reads.add_seed(candidate)

    def add_seeds(
        self,
        seeds: Iterable[RequestSeed | SitemapSeed | SyndicationSeed]
        | AsyncIterable[RequestSeed | SitemapSeed | SyndicationSeed],
    ) -> AsyncSequence[Enqueued]:
        """Streams seeds staged with this attempt (`run.add_seeds`, ADRs 0024 and 0093).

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
        return self._reads.add_seeds(seeds)


@final
class AttemptRun(AttemptRunBase):
    """A crawl's Run bound to one attempt of a `Crawl` handler: `ctx.run`.

    What is written through it is staged with the attempt, and the program's
    own Run value, captured by a handler, is not bound, as `AsyncAttemptRun`
    says. A program never constructs one.
    """

    def __init__(
        self, run_id: str, key_value_store: KeyValueStore, reads: CommittedReads
    ) -> None:
        """Takes the Run's ID, its attempt-bound Key-value store and its reads."""
        super().__init__(run_id)
        self._reads = reads
        self.key_value_store = key_value_store
        """The Run's Key-value store, its writes staged with the attempt.

        A read sees the attempt's own writes first; other attempts and the
        program's own Run value see them once they commit, and `keys` lists
        committed keys only. Once the attempt ends, each call fails.
        """

    def records(
        self, dataset: Dataset[R], *, after: int | None = None, fresh: bool = False
    ) -> ReadSequence[DatasetRecord[R]]:
        """The Records of `dataset` committed when it is called, read with `for`.

        Reads, in number order, what had committed in the attempt's Run,
        from the first Record or past `after`, the number a reader last
        handled, and ends once it has read them: unlike the program's own
        Run value's `records`, it never waits for a Record to come, since the
        Run does not end while the attempt holds it, and the attempt's own
        Records commit only once its handler returns (ADR 0103). Unread
        erased or expired committed Records raise `dataset_gap`; passing
        `fresh=True` starts a fresh read of currently retained Records
        through the committed bound (combining `fresh=True` with `after`
        fails with `invalid_params`). Each Record's `value` is the Dataset's
        own type; a Record its model refuses ends the read with
        `RecordInvalidError` naming its `number`, once the Records before it
        are read. A Dataset the crawl does not declare fails with
        `dataset_unknown`.

        Experimental: outside semver until it is promoted (ADR 0030).

        Leaving a `with` block, `close()` or releasing it cancel the read at
        once.
        """
        return self._reads.records(dataset, after, fresh=fresh)

    def rejected_records(
        self, dataset: Dataset[Any], *, after: int | None = None
    ) -> ReadSequence[RejectedRecord]:
        """The rejected Records of `dataset` committed when it is called.

        Reads, with `for`, the entries of the Dataset's rejection table that
        had committed, from the first or past `after`, the number a reader
        last handled, and ends once it has read them, without waiting for the
        next commit (ADRs 0103, 0104). Each entry's `data` is the Record's
        JSON as it was pushed, never parsed. A Dataset the crawl does not
        declare fails with `dataset_unknown`.

        Experimental: outside semver until it is promoted (ADR 0030).

        Leaving a `with` block, `close()` or releasing it cancel the read at
        once.
        """
        return self._reads.rejected_records(dataset, after)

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
        """Adds one seed staged with this attempt (`run.add_seed`, ADR 0093).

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
            self._reads.crawl,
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
        return self._reads.add_seed(candidate)

    def add_seeds(
        self, seeds: Iterable[RequestSeed | SitemapSeed | SyndicationSeed]
    ) -> ReadSequence[Enqueued]:
        """Streams seeds staged with this attempt (`run.add_seeds`, ADRs 0024 and 0093).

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
        return self._reads.add_seeds(seeds)


@final
class AsyncCrawlContext(CrawlContextBase[P]):
    """What an `AsyncCrawl` handler's attempt at one work item holds (ADR 0093).

    `P` is the type of its Label's Payload. Once the attempt ends, or its
    Run is closed, each call fails.
    """

    def __init__(
        self,
        request: CrawlRequest[P],
        attempt: HandlerAttempt,
        run: AsyncAttemptRun,
        operations: AsyncFoxhoundOperations,
        page: AsyncPage,
        page_host: AsyncHandleHost[PageId],
        host: AsyncHandleHost[RunId],
        response: AsyncResponse,
        tier: FetchTier,
    ) -> None:
        """Takes the attempt's request, lease, Run, calls, page, response and tier."""
        super().__init__(request, attempt, tier)
        self._run = run
        self._operations = operations
        self._page = page
        self._page_host = page_host
        self._host = host
        self._response = response

    @property
    def run(self) -> AsyncAttemptRun:
        """The crawl's Run bound to this attempt, not the program's own Run value.

        Its Key-value store's writes are staged with the attempt (ADR 0093).
        """
        return self._run

    @property
    def page(self) -> AsyncPage:
        """Already navigated.

        The handler runs once the request's navigation has happened, so a
        route set on this page applies from its next navigation. To keep a
        resource kind from loading on every request, set
        `browser.block_resources`, which acts before each navigation (ADR
        0117). The work item's page: a Collie `AsyncPage`, on every fetch
        tier (ADR 0093).

        When the Label's `crawl.content_types` accepts a non-document type
        (such as `application/pdf`), the page holds no document: document
        calls (locators, `content()`, `evaluate`, screenshots, AI verbs)
        fail at once with `ResponseNotDocumentError` naming the type and
        pointing at `ctx.response`, never escalating, while
        `ctx.response.body()` holds the bytes and no download starts
        (ADR 0119). A handler's own `goto` or `reload` is not checked by
        `crawl.content_types`: navigating to a non-document response returns
        its response with its body, starts no download, and leaves the page
        holding no document until another navigation loads HTML or XHTML.
        """
        return self._page

    @property
    def response(self) -> AsyncResponse:
        """The main document's final `AsyncResponse` (ADRs 0093, 0118, 0119)."""
        return self._response

    @overload
    async def enqueue(
        self,
        url: str,
        label: Label[None],
        *,
        method: str | None = None,
        body: bytes | None = None,
        headers: Mapping[str, str] | None = None,
        priority: int | None = None,
        forefront: bool | None = None,
        key: str | None = None,
    ) -> Enqueued: ...
    @overload
    async def enqueue(
        self,
        url: str,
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
    async def enqueue(
        self,
        url: str,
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
    async def enqueue(
        self,
        url: str,
        label: Label[Any],
        payload: object = None,
        *,
        method: str | None = None,
        body: bytes | None = None,
        headers: Mapping[str, str] | None = None,
        priority: int | None = None,
        forefront: bool | None = None,
        key: str | None = None,
    ) -> Enqueued:
        """Adds a request to the crawl, handled under `label`, with its Payload.

        Adds one request to a crawl from inside a handler's attempt, a
        handler context's `enqueue`, and answers what the Frontier did with
        it: added, with its crawl request's ID and its URL as parsed, or not
        added, with its reason (`duplicate`, `out_of_scope`,
        `unsupported_scheme`, `invalid_url`, `max_depth`, `max_requests`,
        `path_budget` or a URL cap's name). A relative URL resolves against
        the document's base URL: its `<base href>`, resolved against the URL
        the document was reached at after its redirects, or that URL itself.
        A request is `duplicate` when one of its identity was already
        admitted: its method, its URL's key (the fragment, `utm_*`, `gclid`,
        `fbclid`, empty pairs and `;jsessionid=` dropped, the parameters
        sorted) and its body's hash, or the `key` the program declares in
        their place; it is still fetched at its own URL. The request sits one
        level deeper than the one whose attempt added it. An attempt whose
        lease no longer holds fails with `attempt_ended`.

        The request goes under `label`, and its Payload comes after the
        Label only when the Label has one (ADR 0082). `headers` are sent on
        that request's fetch across every tier; forbidden headers (`Host`,
        `Cookie`, `Authorization`, `Proxy-*` and `X-HTTP-Method-Override`
        aliases) fail with `header_forbidden`, and headers do not enter
        request deduplication.

        Experimental: outside semver until it is promoted (ADR 0030).

        Raises:
            LabelUnknownError: `label` is another crawl's.
            PayloadInvalidError: `payload` is not JSON, or its Label's model
                refuses it, each issue named by its path; nothing is sent.
        """
        warn_entry(
            "crawl_request.enqueue", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS
        )
        params = self._attempt.prepare_enqueue(
            url,
            label,
            payload,
            method=method,
            body=body,
            headers=headers,
            priority=priority,
            forefront=forefront,
            key=key,
        )
        return await self._operations.crawl_request_enqueue(params)

    @overload
    async def enqueue_links(
        self,
        locator: AsyncLocator,
        label: Label[None],
        *,
        include: Sequence[LinkPattern] | None = None,
        exclude: Sequence[LinkPattern] | None = None,
        limit: int | None = None,
        priority: int | None = None,
    ) -> EnqueuedLinks: ...
    @overload
    async def enqueue_links(
        self,
        locator: AsyncLocator,
        label: Label[M],
        payload: M | Callable[[MatchedLink], M | Awaitable[M | None] | None],
        *,
        include: Sequence[LinkPattern] | None = None,
        exclude: Sequence[LinkPattern] | None = None,
        limit: int | None = None,
        priority: int | None = None,
    ) -> EnqueuedLinks: ...
    @overload
    async def enqueue_links(
        self,
        locator: AsyncLocator,
        label: Label[JSONObject],
        payload: JSONObject
        | Callable[[MatchedLink], JSONObject | Awaitable[JSONObject | None] | None],
        *,
        include: Sequence[LinkPattern] | None = None,
        exclude: Sequence[LinkPattern] | None = None,
        limit: int | None = None,
        priority: int | None = None,
    ) -> EnqueuedLinks: ...
    async def enqueue_links(
        self,
        locator: AsyncLocator,
        label: Label[Any],
        payload: object = None,
        *,
        include: Sequence[LinkPattern] | None = None,
        exclude: Sequence[LinkPattern] | None = None,
        limit: int | None = None,
        priority: int | None = None,
    ) -> EnqueuedLinks:
        """Adds each link `locator` matches to the crawl, under `label`.

        Adds every link a locator matches on the page a handler's attempt was
        given, a handler context's `enqueueLinks`, each a `GET` of its `href`
        resolved against the document's base URL (its `<base href>`, resolved
        against the URL the document was reached at after its redirects, or
        that URL itself), its query percent-encoded in the document's
        encoding as a browser encodes it, and answers each matched element in
        document order: added, with its crawl request's ID and URL; not
        added, with its reason, as `crawl_request.enqueue` answers; `no_link`
        for an element without an `href`; or `skipped_by_payload` for one
        whose entry in `payloads` is `null`. Every link takes `payload`, or
        its own entry of `payloads`, the program's Payload function's answers
        for the elements `crawl_request.links` read; a Payload that does not
        fit its Label fails the call with `payload_invalid` and adds none.
        `limit` adds at most that many links: once they are added, each later
        element whose link the Frontier would judge is not added, with
        `link_limit`. `include` and `exclude` only narrow the crawl's scope; a
        pattern the engine cannot match fails with `pattern_unsupported`. A
        page no fetch tier serves fails with `closed`, and an attempt whose
        lease no longer holds with `attempt_ended`.

        The links go under `label`, each with the Payload that follows it when
        the Label has one (ADR 0093): one Payload for every link, or a Payload
        function, plain or `async`, which reads each matched element first
        (`crawl_request.links`) and answers its link's Payload, or `None` to
        leave it out. `include` lists URL patterns, globs as
        `crawl.scope.include`'s, of which a link must match one, `exclude`
        those it must match none of, and `priority` places them in the
        Frontier as `enqueue`'s does.

        Experimental: outside semver until it is promoted (ADR 0030).

        Raises:
            LabelUnknownError: `label` is another crawl's; nothing is sent.
            PayloadInvalidError: `payload`, or a Payload its function answers,
                is not JSON, or its Label's model refuses it, each issue named
                by its path; no link is added.
        """
        warn_entry(
            "crawl_request.enqueue_links",
            EXPERIMENTAL_OPERATIONS,
            DEPRECATED_OPERATIONS,
        )
        options = self._attempt.prepare_links_options(
            include=include,
            exclude=exclude,
            limit=limit,
            priority=priority,
        )
        answers: list[object] | None = None
        if callable(payload):
            read = await self._operations.crawl_request_links(
                self._attempt.prepare_links_read(locator, label)
            )
            answers = []
            for link in read.links:
                answer = payload(link)
                answers.append(await answer if inspect.isawaitable(answer) else answer)
        params = self._attempt.prepare_enqueue_links(
            locator,
            label,
            payload,
            options=options,
            answers=answers,
        )
        return await self._operations.crawl_request_enqueue_links(params)

    @overload
    async def enqueue_links_by_clicking_elements(
        self,
        locator: AsyncLocator,
        label: Label[None],
        *,
        include: Sequence[LinkPattern] | None = None,
        exclude: Sequence[LinkPattern] | None = None,
        limit: int | None = None,
        priority: int | None = None,
    ) -> EnqueuedLinksByClickingElements: ...
    @overload
    async def enqueue_links_by_clicking_elements(
        self,
        locator: AsyncLocator,
        label: Label[M],
        payload: M,
        *,
        include: Sequence[LinkPattern] | None = None,
        exclude: Sequence[LinkPattern] | None = None,
        limit: int | None = None,
        priority: int | None = None,
    ) -> EnqueuedLinksByClickingElements: ...
    @overload
    async def enqueue_links_by_clicking_elements(
        self,
        locator: AsyncLocator,
        label: Label[JSONObject],
        payload: JSONObject,
        *,
        include: Sequence[LinkPattern] | None = None,
        exclude: Sequence[LinkPattern] | None = None,
        limit: int | None = None,
        priority: int | None = None,
    ) -> EnqueuedLinksByClickingElements: ...
    async def enqueue_links_by_clicking_elements(
        self,
        locator: AsyncLocator,
        label: Label[Any],
        payload: object = None,
        *,
        include: Sequence[LinkPattern] | None = None,
        exclude: Sequence[LinkPattern] | None = None,
        limit: int | None = None,
        priority: int | None = None,
    ) -> EnqueuedLinksByClickingElements:
        """Finds script-only links by clicking each element `locator` matches.

        Finds links that exist only in scripts by clicking each element a
        locator matches on the attempt's browser page in document order
        through the guard (a handler context's
        `enqueueLinksByClickingElements`). Main-frame navigations and popup
        first requests started by each click are recorded and aborted before
        leaving the browser, History API URL changes
        (`pushState`/`replaceState`) are recorded, and any request with a
        method other than `GET`, `HEAD` or `OPTIONS` is aborted unsent and
        reported as `unsafe_request_aborted` with its method and URL. Each
        recorded URL is admitted as an enqueue under `label`, `payload`,
        `include`, `exclude`, `limit` and `priority`; a guard refusal stops
        that click and is reported in `refused`. On a non-browser tier it
        escalates under `fetch.tier: auto` and fails with `browser_required`
        under a forced tier. Because clicks change the page's state, call it
        last in a handler.

        Experimental: outside semver until it is promoted (ADR 0030).

        Raises:
            LabelUnknownError: `label` is another crawl's; nothing is sent.
            PayloadInvalidError: `payload` is not JSON, or its Label's model
                refuses it, each issue named by its path; no link is added.
        """
        warn_entry(
            "crawl_request.enqueue_links_by_clicking_elements",
            EXPERIMENTAL_OPERATIONS,
            DEPRECATED_OPERATIONS,
        )
        options = self._attempt.prepare_links_options(
            include=include,
            exclude=exclude,
            limit=limit,
            priority=priority,
        )
        params = self._attempt.enqueue_links_by_clicking_elements_params(
            locator, label, payload, options
        )
        return await self._operations.crawl_request_enqueue_links_by_clicking_elements(
            params
        )

    async def push(self, dataset: Dataset[R], records: R | list[R]) -> None:
        """Pushes one Record, or a list of them, to `dataset` (ADR 0103).

        Pushes one Record or several, in one message, into a Dataset the
        crawl declares from inside a handler's attempt, a handler context's
        `push`, and answers once they are staged: they commit once with the
        attempt's other outputs when the handler returns, and are discarded
        with them when the attempt ends any other way. Each Record is checked
        first. A push of no Record fails with `invalid_params`. A Dataset the
        crawl does not declare fails with `dataset_unknown`, and none of the
        Records is staged. A Record that is no JSON object, has a top-level
        field whose name starts with `#` (reserved for the engine), fails its
        Dataset's JSON Schema or lacks one of its key's fields is not staged:
        its rejection is staged instead, entering the Dataset's rejection
        table (`run.rejected_records`) if the attempt commits, while the
        Records that hold are staged and the attempt keeps what it staged
        before; the call then fails with `record_invalid`, naming each such
        Record by its position in the list and each of its issues by its
        path. An attempt that already ended fails with `attempt_ended`.

        Each Record is checked in the program first: one that is not JSON,
        or that its Dataset's model would not parse back, is never sent,
        and the call fails with `record_invalid` once the others are
        staged, naming each refused Record by its position in the push, the
        engine's refusals included. Caught, the attempt keeps what it
        staged; escaped, it fails the request, which is not retried. An
        empty list sends nothing, so it never fails with `invalid_params`.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_entry("crawl_request.push", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
        push = self._attempt.prepare_push(dataset, records)
        if push.params is not None:
            try:
                await self._operations.crawl_request_push(push.params)
            except RecordInvalidError as engine:
                push.reconcile_engine_error(engine)
        push.raise_if_refused()

    async def kept_response(
        self,
        url: UrlMatcher,
        *,
        timeout: timedelta | NotGiven | None = not_given,
    ) -> AsyncResponse:
        """Returns the first kept response matching `url` (ADRs 0110 and 0121).

        Returns the first kept response of the crawl request's own page whose
        URL matches `url`, in arrival order, waiting under `timeout.wait` for
        one to arrive from the start of the request's navigation (redirects and
        service workers included) until its attempt ends (ADRs 0110 and 0121).
        The response's body is read with `response.body`, raising
        `body_unavailable` naming `fetch.kept_responses.max_size` when it passed
        the cap. On a Label that sets no `fetch.kept_responses.urls`, fails at
        once with `responses_not_kept`. On `http` or `browser_fetch`, escalates
        under `fetch.tier: auto` and fails with `browser_required` under a
        forced tier. Past `timeout`, raises `deadline_exceeded` naming
        `timeout.wait` and the matcher, with a fix naming
        `fetch.kept_responses.urls`. Fails with `attempt_ended` once the attempt
        ends.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_entry(
            "crawl_request.kept_response",
            EXPERIMENTAL_OPERATIONS,
            DEPRECATED_OPERATIONS,
        )
        params = self._attempt.prepare_kept_response(url, timeout)
        answer = await self._host.call(
            "crawl_request.kept_response", params, timeout_setting="timeout.wait"
        )
        return AsyncResponse(self._page_host, result_of(PageResponse, answer))

    async def kept_responses(
        self,
        url: UrlMatcher | None = None,
    ) -> list[AsyncResponse]:
        """Lists the kept responses kept so far (ADRs 0110 and 0121).

        Lists the kept responses of the crawl request's own page kept so far,
        optionally filtered by `url`, in arrival order and without waiting
        (ADRs 0110 and 0121). Each response's body is read with `response.body`,
        raising `body_unavailable` naming `fetch.kept_responses.max_size` when
        it passed the cap. On a Label that sets no `fetch.kept_responses.urls`,
        fails at once with `responses_not_kept`. On `http` or `browser_fetch`,
        escalates under `fetch.tier: auto` and fails with `browser_required`
        under a forced tier. Fails with `attempt_ended` once the attempt ends.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_entry(
            "crawl_request.kept_responses",
            EXPERIMENTAL_OPERATIONS,
            DEPRECATED_OPERATIONS,
        )
        params = self._attempt.prepare_kept_responses(url)
        listed = await self._operations.crawl_request_kept_responses(params)
        return [AsyncResponse(self._page_host, r) for r in listed.responses]


@final
class CrawlContext(CrawlContextBase[P]):
    """What a `Crawl` handler's attempt at one work item holds (ADR 0093).

    `P` is the type of its Label's Payload. Its handler runs on a worker
    thread of the Connection's pool, and each call waits there for its
    answer. Once the attempt ends, or its Run is closed, each call fails.
    """

    def __init__(
        self,
        request: CrawlRequest[P],
        attempt: HandlerAttempt,
        run: AttemptRun,
        operations: FoxhoundOperations,
        page: Page,
        page_host: HandleHost[PageId],
        host: HandleHost[RunId],
        response: Response,
        tier: FetchTier,
    ) -> None:
        """Takes the attempt's request, lease, Run, calls, page, response and tier."""
        super().__init__(request, attempt, tier)
        self._run = run
        self._operations = operations
        self._page = page
        self._page_host = page_host
        self._host = host
        self._response = response

    @property
    def run(self) -> AttemptRun:
        """The crawl's Run bound to this attempt, not the program's own Run value.

        Its Key-value store's writes are staged with the attempt (ADR 0093).
        """
        return self._run

    @property
    def page(self) -> Page:
        """Already navigated.

        The handler runs once the request's navigation has happened, so a
        route set on this page applies from its next navigation. To keep a
        resource kind from loading on every request, set
        `browser.block_resources`, which acts before each navigation (ADR
        0117). The work item's page: a Collie `Page`, on every fetch tier
        (ADR 0093).

        When the Label's `crawl.content_types` accepts a non-document type
        (such as `application/pdf`), the page holds no document: document
        calls (locators, `content()`, `evaluate`, screenshots, AI verbs)
        fail at once with `ResponseNotDocumentError` naming the type and
        pointing at `ctx.response`, never escalating, while
        `ctx.response.body()` holds the bytes and no download starts
        (ADR 0119). A handler's own `goto` or `reload` is not checked by
        `crawl.content_types`: navigating to a non-document response returns
        its response with its body, starts no download, and leaves the page
        holding no document until another navigation loads HTML or XHTML.
        """
        return self._page

    @property
    def response(self) -> Response:
        """The main document's final `Response` (ADRs 0093, 0118, 0119)."""
        return self._response

    @overload
    def enqueue(
        self,
        url: str,
        label: Label[None],
        *,
        method: str | None = None,
        body: bytes | None = None,
        headers: Mapping[str, str] | None = None,
        priority: int | None = None,
        forefront: bool | None = None,
        key: str | None = None,
    ) -> Enqueued: ...
    @overload
    def enqueue(
        self,
        url: str,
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
    def enqueue(
        self,
        url: str,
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
    def enqueue(
        self,
        url: str,
        label: Label[Any],
        payload: object = None,
        *,
        method: str | None = None,
        body: bytes | None = None,
        headers: Mapping[str, str] | None = None,
        priority: int | None = None,
        forefront: bool | None = None,
        key: str | None = None,
    ) -> Enqueued:
        """Adds a request to the crawl, handled under `label`, with its Payload.

        Adds one request to a crawl from inside a handler's attempt, a
        handler context's `enqueue`, and answers what the Frontier did with
        it: added, with its crawl request's ID and its URL as parsed, or not
        added, with its reason (`duplicate`, `out_of_scope`,
        `unsupported_scheme`, `invalid_url`, `max_depth`, `max_requests`,
        `path_budget` or a URL cap's name). A relative URL resolves against
        the document's base URL: its `<base href>`, resolved against the URL
        the document was reached at after its redirects, or that URL itself.
        A request is `duplicate` when one of its identity was already
        admitted: its method, its URL's key (the fragment, `utm_*`, `gclid`,
        `fbclid`, empty pairs and `;jsessionid=` dropped, the parameters
        sorted) and its body's hash, or the `key` the program declares in
        their place; it is still fetched at its own URL. The request sits one
        level deeper than the one whose attempt added it. An attempt whose
        lease no longer holds fails with `attempt_ended`.

        The request goes under `label`, and its Payload comes after the
        Label only when the Label has one (ADR 0082). `headers` are sent on
        that request's fetch across every tier; forbidden headers (`Host`,
        `Cookie`, `Authorization`, `Proxy-*` and `X-HTTP-Method-Override`
        aliases) fail with `header_forbidden`, and headers do not enter
        request deduplication.

        Experimental: outside semver until it is promoted (ADR 0030).

        Raises:
            LabelUnknownError: `label` is another crawl's.
            PayloadInvalidError: `payload` is not JSON, or its Label's model
                refuses it, each issue named by its path; nothing is sent.
        """
        warn_entry(
            "crawl_request.enqueue", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS
        )
        params = self._attempt.prepare_enqueue(
            url,
            label,
            payload,
            method=method,
            body=body,
            headers=headers,
            priority=priority,
            forefront=forefront,
            key=key,
        )
        return self._operations.crawl_request_enqueue(params)

    @overload
    def enqueue_links(
        self,
        locator: Locator,
        label: Label[None],
        *,
        include: Sequence[LinkPattern] | None = None,
        exclude: Sequence[LinkPattern] | None = None,
        limit: int | None = None,
        priority: int | None = None,
    ) -> EnqueuedLinks: ...
    @overload
    def enqueue_links(
        self,
        locator: Locator,
        label: Label[M],
        payload: M | Callable[[MatchedLink], M | None],
        *,
        include: Sequence[LinkPattern] | None = None,
        exclude: Sequence[LinkPattern] | None = None,
        limit: int | None = None,
        priority: int | None = None,
    ) -> EnqueuedLinks: ...
    @overload
    def enqueue_links(
        self,
        locator: Locator,
        label: Label[JSONObject],
        payload: JSONObject | Callable[[MatchedLink], JSONObject | None],
        *,
        include: Sequence[LinkPattern] | None = None,
        exclude: Sequence[LinkPattern] | None = None,
        limit: int | None = None,
        priority: int | None = None,
    ) -> EnqueuedLinks: ...
    def enqueue_links(
        self,
        locator: Locator,
        label: Label[Any],
        payload: object = None,
        *,
        include: Sequence[LinkPattern] | None = None,
        exclude: Sequence[LinkPattern] | None = None,
        limit: int | None = None,
        priority: int | None = None,
    ) -> EnqueuedLinks:
        """Adds each link `locator` matches to the crawl, under `label`.

        Adds every link a locator matches on the page a handler's attempt was
        given, a handler context's `enqueueLinks`, each a `GET` of its `href`
        resolved against the document's base URL (its `<base href>`, resolved
        against the URL the document was reached at after its redirects, or
        that URL itself), its query percent-encoded in the document's
        encoding as a browser encodes it, and answers each matched element in
        document order: added, with its crawl request's ID and URL; not
        added, with its reason, as `crawl_request.enqueue` answers; `no_link`
        for an element without an `href`; or `skipped_by_payload` for one
        whose entry in `payloads` is `null`. Every link takes `payload`, or
        its own entry of `payloads`, the program's Payload function's answers
        for the elements `crawl_request.links` read; a Payload that does not
        fit its Label fails the call with `payload_invalid` and adds none.
        `limit` adds at most that many links: once they are added, each later
        element whose link the Frontier would judge is not added, with
        `link_limit`. `include` and `exclude` only narrow the crawl's scope; a
        pattern the engine cannot match fails with `pattern_unsupported`. A
        page no fetch tier serves fails with `closed`, and an attempt whose
        lease no longer holds with `attempt_ended`.

        The links go under `label`, each with the Payload that follows it when
        the Label has one (ADR 0093): one Payload for every link, or a Payload
        function, which reads each matched element first (`crawl_request.links`)
        and answers its link's Payload, or `None` to leave it out. `include`
        lists URL patterns, globs as `crawl.scope.include`'s, of which a link
        must match one, `exclude` those it must match none of, and `priority`
        places them in the Frontier as `enqueue`'s does.

        Experimental: outside semver until it is promoted (ADR 0030).

        Raises:
            LabelUnknownError: `label` is another crawl's; nothing is sent.
            PayloadInvalidError: `payload`, or a Payload its function answers,
                is not JSON, or its Label's model refuses it, each issue named
                by its path; no link is added.
        """
        warn_entry(
            "crawl_request.enqueue_links",
            EXPERIMENTAL_OPERATIONS,
            DEPRECATED_OPERATIONS,
        )
        options = self._attempt.prepare_links_options(
            include=include,
            exclude=exclude,
            limit=limit,
            priority=priority,
        )
        answers: list[object] | None = None
        if callable(payload):
            read = self._operations.crawl_request_links(
                self._attempt.prepare_links_read(locator, label)
            )
            answers = [payload(link) for link in read.links]
        params = self._attempt.prepare_enqueue_links(
            locator,
            label,
            payload,
            options=options,
            answers=answers,
        )
        return self._operations.crawl_request_enqueue_links(params)

    @overload
    def enqueue_links_by_clicking_elements(
        self,
        locator: Locator,
        label: Label[None],
        *,
        include: Sequence[LinkPattern] | None = None,
        exclude: Sequence[LinkPattern] | None = None,
        limit: int | None = None,
        priority: int | None = None,
    ) -> EnqueuedLinksByClickingElements: ...
    @overload
    def enqueue_links_by_clicking_elements(
        self,
        locator: Locator,
        label: Label[M],
        payload: M,
        *,
        include: Sequence[LinkPattern] | None = None,
        exclude: Sequence[LinkPattern] | None = None,
        limit: int | None = None,
        priority: int | None = None,
    ) -> EnqueuedLinksByClickingElements: ...
    @overload
    def enqueue_links_by_clicking_elements(
        self,
        locator: Locator,
        label: Label[JSONObject],
        payload: JSONObject,
        *,
        include: Sequence[LinkPattern] | None = None,
        exclude: Sequence[LinkPattern] | None = None,
        limit: int | None = None,
        priority: int | None = None,
    ) -> EnqueuedLinksByClickingElements: ...
    def enqueue_links_by_clicking_elements(
        self,
        locator: Locator,
        label: Label[Any],
        payload: object = None,
        *,
        include: Sequence[LinkPattern] | None = None,
        exclude: Sequence[LinkPattern] | None = None,
        limit: int | None = None,
        priority: int | None = None,
    ) -> EnqueuedLinksByClickingElements:
        """Finds script-only links by clicking each element `locator` matches.

        Finds links that exist only in scripts by clicking each element a
        locator matches on the attempt's browser page in document order
        through the guard (a handler context's
        `enqueueLinksByClickingElements`). Main-frame navigations and popup
        first requests started by each click are recorded and aborted before
        leaving the browser, History API URL changes
        (`pushState`/`replaceState`) are recorded, and any request with a
        method other than `GET`, `HEAD` or `OPTIONS` is aborted unsent and
        reported as `unsafe_request_aborted` with its method and URL. Each
        recorded URL is admitted as an enqueue under `label`, `payload`,
        `include`, `exclude`, `limit` and `priority`; a guard refusal stops
        that click and is reported in `refused`. On a non-browser tier it
        escalates under `fetch.tier: auto` and fails with `browser_required`
        under a forced tier. Because clicks change the page's state, call it
        last in a handler.

        Experimental: outside semver until it is promoted (ADR 0030).

        Raises:
            LabelUnknownError: `label` is another crawl's; nothing is sent.
            PayloadInvalidError: `payload` is not JSON, or its Label's model
                refuses it, each issue named by its path; no link is added.
        """
        warn_entry(
            "crawl_request.enqueue_links_by_clicking_elements",
            EXPERIMENTAL_OPERATIONS,
            DEPRECATED_OPERATIONS,
        )
        options = self._attempt.prepare_links_options(
            include=include,
            exclude=exclude,
            limit=limit,
            priority=priority,
        )
        params = self._attempt.enqueue_links_by_clicking_elements_params(
            locator, label, payload, options
        )
        return self._operations.crawl_request_enqueue_links_by_clicking_elements(params)

    def push(self, dataset: Dataset[R], records: R | list[R]) -> None:
        """Pushes one Record, or a list of them, to `dataset` (ADR 0103).

        Pushes one Record or several, in one message, into a Dataset the
        crawl declares from inside a handler's attempt, a handler context's
        `push`, and answers once they are staged: they commit once with the
        attempt's other outputs when the handler returns, and are discarded
        with them when the attempt ends any other way. Each Record is checked
        first. A push of no Record fails with `invalid_params`. A Dataset the
        crawl does not declare fails with `dataset_unknown`, and none of the
        Records is staged. A Record that is no JSON object, has a top-level
        field whose name starts with `#` (reserved for the engine), fails its
        Dataset's JSON Schema or lacks one of its key's fields is not staged:
        its rejection is staged instead, entering the Dataset's rejection
        table (`run.rejected_records`) if the attempt commits, while the
        Records that hold are staged and the attempt keeps what it staged
        before; the call then fails with `record_invalid`, naming each such
        Record by its position in the list and each of its issues by its
        path. An attempt that already ended fails with `attempt_ended`.

        Each Record is checked in the program first: one that is not JSON,
        or that its Dataset's model would not parse back, is never sent,
        and the call fails with `record_invalid` once the others are
        staged, naming each refused Record by its position in the push, the
        engine's refusals included. Caught, the attempt keeps what it
        staged; escaped, it fails the request, which is not retried. An
        empty list sends nothing, so it never fails with `invalid_params`.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_entry("crawl_request.push", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
        push = self._attempt.prepare_push(dataset, records)
        if push.params is not None:
            try:
                self._operations.crawl_request_push(push.params)
            except RecordInvalidError as engine:
                push.reconcile_engine_error(engine)
        push.raise_if_refused()

    def kept_response(
        self,
        url: UrlMatcher,
        *,
        timeout: timedelta | NotGiven | None = not_given,
    ) -> Response:
        """Returns the first kept response matching `url` (ADRs 0110 and 0121).

        Returns the first kept response of the crawl request's own page whose
        URL matches `url`, in arrival order, waiting under `timeout.wait` for
        one to arrive from the start of the request's navigation (redirects and
        service workers included) until its attempt ends (ADRs 0110 and 0121).
        The response's body is read with `response.body`, raising
        `body_unavailable` naming `fetch.kept_responses.max_size` when it passed
        the cap. On a Label that sets no `fetch.kept_responses.urls`, fails at
        once with `responses_not_kept`. On `http` or `browser_fetch`, escalates
        under `fetch.tier: auto` and fails with `browser_required` under a
        forced tier. Past `timeout`, raises `deadline_exceeded` naming
        `timeout.wait` and the matcher, with a fix naming
        `fetch.kept_responses.urls`. Fails with `attempt_ended` once the attempt
        ends.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_entry(
            "crawl_request.kept_response",
            EXPERIMENTAL_OPERATIONS,
            DEPRECATED_OPERATIONS,
        )
        params = self._attempt.prepare_kept_response(url, timeout)
        answer = self._host.call(
            "crawl_request.kept_response", params, timeout_setting="timeout.wait"
        )
        return Response(self._page_host, result_of(PageResponse, answer))

    def kept_responses(
        self,
        url: UrlMatcher | None = None,
    ) -> list[Response]:
        """Lists the kept responses kept so far (ADRs 0110 and 0121).

        Lists the kept responses of the crawl request's own page kept so far,
        optionally filtered by `url`, in arrival order and without waiting
        (ADRs 0110 and 0121). Each response's body is read with `response.body`,
        raising `body_unavailable` naming `fetch.kept_responses.max_size` when
        it passed the cap. On a Label that sets no `fetch.kept_responses.urls`,
        fails at once with `responses_not_kept`. On `http` or `browser_fetch`,
        escalates under `fetch.tier: auto` and fails with `browser_required`
        under a forced tier. Fails with `attempt_ended` once the attempt ends.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_entry(
            "crawl_request.kept_responses",
            EXPERIMENTAL_OPERATIONS,
            DEPRECATED_OPERATIONS,
        )
        params = self._attempt.prepare_kept_responses(url)
        listed = self._operations.crawl_request_kept_responses(params)
        return [Response(self._page_host, r) for r in listed.responses]


@final
class AsyncCrawl(CrawlDeclarationBase):
    """A crawl's declaration whose handlers are `async def` functions (ADR 0093).

    `AsyncFoxhound` starts it, and each handler runs as a task of the Run's
    task group. It holds no connection and does no I/O.
    """

    def handle(
        self, label: Label[P]
    ) -> Callable[
        [Callable[[AsyncCrawlContext[P]], Awaitable[None]]],
        Callable[[AsyncCrawlContext[P]], Awaitable[None]],
    ]:
        """Attaches the decorated `async def` function to `label`, returned unchanged.

        The engine leases each of the Label's work items to it.

        Raises:
            LabelUnknownError: `label` is another crawl's.
            LabelDuplicateError: `label` already has a handler.
        """
        return self._handle_decorator(label)

    @overload
    def before_request(
        self,
        fn: Callable[
            [AsyncBeforeRequestContext[object]], Awaitable[RequestChange | None]
        ],
    ) -> Callable[
        [AsyncBeforeRequestContext[object]], Awaitable[RequestChange | None]
    ]: ...
    @overload
    def before_request(
        self,
        *,
        labels: Sequence[Label[P]],
        name: str | None = None,
    ) -> Callable[
        [Callable[[AsyncBeforeRequestContext[P]], Awaitable[RequestChange | None]]],
        Callable[[AsyncBeforeRequestContext[P]], Awaitable[RequestChange | None]],
    ]: ...
    @overload
    def before_request(
        self,
        *,
        labels: Sequence[Label[Any]] | None = None,
        name: str | None = None,
    ) -> Callable[
        [
            Callable[
                [AsyncBeforeRequestContext[object]], Awaitable[RequestChange | None]
            ]
        ],
        Callable[[AsyncBeforeRequestContext[object]], Awaitable[RequestChange | None]],
    ]: ...
    def before_request(
        self,
        fn: Callable[[AsyncBeforeRequestContext[Any]], Awaitable[RequestChange | None]]
        | None = None,
        *,
        labels: Sequence[Label[Any]] | None = None,
        name: str | None = None,
    ) -> Any:
        """Declares an async `before_request` Hook, returning it unchanged.

        Pass an explicit `name=...` so `hook_failed` details, the Run trace,
        and `run_hook` identify the Hook stably across refactors. Every Hook in
        code is a round trip per Crawl request counted in
        `crawl.handler.concurrency` (16 by default), bounded by `timeout.hook`
        (10 s, settable per Label), and makes the Run non-detachable; a Script
        Hook in settings is the way down (ADR 0080). There is no `request_ended`
        Hook or failed-request handler in code: read endings from committed
        state with `run.outcomes(...)` and `run.failed_requests()` (ADRs 0102,
        0104).
        """
        return self._hook_decorator("before_request", fn, labels=labels, name=name)

    @overload
    def after_response(
        self,
        fn: Callable[
            [AsyncAfterResponseContext[object]], Awaitable[ResponseChange | None]
        ],
    ) -> Callable[
        [AsyncAfterResponseContext[object]], Awaitable[ResponseChange | None]
    ]: ...
    @overload
    def after_response(
        self,
        *,
        labels: Sequence[Label[P]],
        name: str | None = None,
    ) -> Callable[
        [Callable[[AsyncAfterResponseContext[P]], Awaitable[ResponseChange | None]]],
        Callable[[AsyncAfterResponseContext[P]], Awaitable[ResponseChange | None]],
    ]: ...
    @overload
    def after_response(
        self,
        *,
        labels: Sequence[Label[Any]] | None = None,
        name: str | None = None,
    ) -> Callable[
        [
            Callable[
                [AsyncAfterResponseContext[object]], Awaitable[ResponseChange | None]
            ]
        ],
        Callable[[AsyncAfterResponseContext[object]], Awaitable[ResponseChange | None]],
    ]: ...
    def after_response(
        self,
        fn: Callable[[AsyncAfterResponseContext[Any]], Awaitable[ResponseChange | None]]
        | None = None,
        *,
        labels: Sequence[Label[Any]] | None = None,
        name: str | None = None,
    ) -> Any:
        """Declares an async `after_response` Hook, returning it unchanged.

        Pass an explicit `name=...` so `hook_failed` details, the Run trace,
        and `run_hook` identify the Hook stably across refactors.
        """
        return self._hook_decorator("after_response", fn, labels=labels, name=name)

    @overload
    def before_navigation(
        self,
        fn: Callable[[AsyncPageHookContext[object]], Awaitable[None]],
    ) -> Callable[[AsyncPageHookContext[object]], Awaitable[None]]: ...
    @overload
    def before_navigation(
        self,
        *,
        labels: Sequence[Label[P]],
        name: str | None = None,
    ) -> Callable[
        [Callable[[AsyncPageHookContext[P]], Awaitable[None]]],
        Callable[[AsyncPageHookContext[P]], Awaitable[None]],
    ]: ...
    @overload
    def before_navigation(
        self,
        *,
        labels: Sequence[Label[Any]] | None = None,
        name: str | None = None,
    ) -> Callable[
        [Callable[[AsyncPageHookContext[object]], Awaitable[None]]],
        Callable[[AsyncPageHookContext[object]], Awaitable[None]],
    ]: ...
    def before_navigation(
        self,
        fn: Callable[[AsyncPageHookContext[Any]], Awaitable[None]] | None = None,
        *,
        labels: Sequence[Label[Any]] | None = None,
        name: str | None = None,
    ) -> Any:
        """Declares an async `before_navigation` Hook, returning it unchanged.

        Pass an explicit `name=...` so `hook_failed` details, the Run trace,
        and `run_hook` identify the Hook stably across refactors.
        """
        return self._hook_decorator("before_navigation", fn, labels=labels, name=name)

    @overload
    def after_navigation(
        self,
        fn: Callable[[AsyncPageHookContext[object]], Awaitable[None]],
    ) -> Callable[[AsyncPageHookContext[object]], Awaitable[None]]: ...
    @overload
    def after_navigation(
        self,
        *,
        labels: Sequence[Label[P]],
        name: str | None = None,
    ) -> Callable[
        [Callable[[AsyncPageHookContext[P]], Awaitable[None]]],
        Callable[[AsyncPageHookContext[P]], Awaitable[None]],
    ]: ...
    @overload
    def after_navigation(
        self,
        *,
        labels: Sequence[Label[Any]] | None = None,
        name: str | None = None,
    ) -> Callable[
        [Callable[[AsyncPageHookContext[object]], Awaitable[None]]],
        Callable[[AsyncPageHookContext[object]], Awaitable[None]],
    ]: ...
    def after_navigation(
        self,
        fn: Callable[[AsyncPageHookContext[Any]], Awaitable[None]] | None = None,
        *,
        labels: Sequence[Label[Any]] | None = None,
        name: str | None = None,
    ) -> Any:
        """Declares an async `after_navigation` Hook, returning it unchanged.

        Pass an explicit `name=...` so `hook_failed` details, the Run trace,
        and `run_hook` identify the Hook stably across refactors.
        """
        return self._hook_decorator("after_navigation", fn, labels=labels, name=name)

    @overload
    def page_ready(
        self,
        fn: Callable[[AsyncPageHookContext[object]], Awaitable[None]],
    ) -> Callable[[AsyncPageHookContext[object]], Awaitable[None]]: ...
    @overload
    def page_ready(
        self,
        *,
        labels: Sequence[Label[P]],
        name: str | None = None,
    ) -> Callable[
        [Callable[[AsyncPageHookContext[P]], Awaitable[None]]],
        Callable[[AsyncPageHookContext[P]], Awaitable[None]],
    ]: ...
    @overload
    def page_ready(
        self,
        *,
        labels: Sequence[Label[Any]] | None = None,
        name: str | None = None,
    ) -> Callable[
        [Callable[[AsyncPageHookContext[object]], Awaitable[None]]],
        Callable[[AsyncPageHookContext[object]], Awaitable[None]],
    ]: ...
    def page_ready(
        self,
        fn: Callable[[AsyncPageHookContext[Any]], Awaitable[None]] | None = None,
        *,
        labels: Sequence[Label[Any]] | None = None,
        name: str | None = None,
    ) -> Any:
        """Declares an async `page_ready` Hook and returns it unchanged (ADR 0104).

        Pass an explicit `name=...` so `hook_failed` details, the Run trace,
        and `run_hook` identify the Hook stably across refactors.
        """
        return self._hook_decorator("page_ready", fn, labels=labels, name=name)

    @overload
    def before_record_commit(
        self,
        fn: Callable[[AsyncBeforeRecordCommitContext[object]], Awaitable[object]],
    ) -> Callable[[AsyncBeforeRecordCommitContext[object]], Awaitable[object]]: ...
    @overload
    def before_record_commit(
        self,
        *,
        datasets: Sequence[Dataset[R]],
        labels: Sequence[Label[Any]] | None = None,
        name: str | None = None,
    ) -> Callable[
        [Callable[[AsyncBeforeRecordCommitContext[R]], Awaitable[R | None]]],
        Callable[[AsyncBeforeRecordCommitContext[R]], Awaitable[R | None]],
    ]: ...
    @overload
    def before_record_commit(
        self,
        *,
        datasets: Sequence[Dataset[Any]] | None = None,
        labels: Sequence[Label[Any]] | None = None,
        name: str | None = None,
    ) -> Callable[
        [Callable[[AsyncBeforeRecordCommitContext[object]], Awaitable[object]]],
        Callable[[AsyncBeforeRecordCommitContext[object]], Awaitable[object]],
    ]: ...
    def before_record_commit(
        self,
        fn: Callable[[AsyncBeforeRecordCommitContext[Any]], Awaitable[Any]]
        | None = None,
        *,
        datasets: Sequence[Dataset[Any]] | None = None,
        labels: Sequence[Label[Any]] | None = None,
        name: str | None = None,
    ) -> Any:
        """Declares an async `before_record_commit` Hook, returning it unchanged.

        Pass an explicit `name=...` so `hook_failed` details, the Run trace,
        and `run_hook` identify the Hook stably across refactors.
        """
        return self._hook_decorator(
            "before_record_commit", fn, labels=labels, datasets=datasets, name=name
        )


@final
class Crawl(CrawlDeclarationBase):
    """A crawl's declaration whose handlers are plain functions (ADR 0093).

    `Foxhound` starts it, and each handler runs on the Connection's thread
    pool. It holds no connection and does no I/O.
    """

    def handle(
        self, label: Label[P]
    ) -> Callable[
        [Callable[[CrawlContext[P]], None]], Callable[[CrawlContext[P]], None]
    ]:
        """Attaches the decorated function to `label` and returns it unchanged.

        The engine leases each of the Label's work items to it.

        Raises:
            LabelUnknownError: `label` is another crawl's.
            LabelDuplicateError: `label` already has a handler.
        """
        return self._handle_decorator(label)

    @overload
    def before_request(
        self,
        fn: Callable[[BeforeRequestContext[object]], RequestChange | None],
    ) -> Callable[[BeforeRequestContext[object]], RequestChange | None]: ...
    @overload
    def before_request(
        self,
        *,
        labels: Sequence[Label[P]],
        name: str | None = None,
    ) -> Callable[
        [Callable[[BeforeRequestContext[P]], RequestChange | None]],
        Callable[[BeforeRequestContext[P]], RequestChange | None],
    ]: ...
    @overload
    def before_request(
        self,
        *,
        labels: Sequence[Label[Any]] | None = None,
        name: str | None = None,
    ) -> Callable[
        [Callable[[BeforeRequestContext[object]], RequestChange | None]],
        Callable[[BeforeRequestContext[object]], RequestChange | None],
    ]: ...
    def before_request(
        self,
        fn: Callable[[BeforeRequestContext[Any]], RequestChange | None] | None = None,
        *,
        labels: Sequence[Label[Any]] | None = None,
        name: str | None = None,
    ) -> Any:
        """Declares a sync `before_request` Hook, returning it unchanged.

        Pass an explicit `name=...` so `hook_failed` details, the Run trace,
        and `run_hook` identify the Hook stably across refactors. Every Hook in
        code is a round trip per Crawl request counted in
        `crawl.handler.concurrency` (16 by default), bounded by `timeout.hook`
        (10 s, settable per Label), and makes the Run non-detachable; a Script
        Hook in settings is the way down (ADR 0080). There is no `request_ended`
        Hook or failed-request handler in code: read endings from committed
        state with `run.outcomes(...)` and `run.failed_requests()` (ADRs 0102,
        0104).
        """
        return self._hook_decorator("before_request", fn, labels=labels, name=name)

    @overload
    def after_response(
        self,
        fn: Callable[[AfterResponseContext[object]], ResponseChange | None],
    ) -> Callable[[AfterResponseContext[object]], ResponseChange | None]: ...
    @overload
    def after_response(
        self,
        *,
        labels: Sequence[Label[P]],
        name: str | None = None,
    ) -> Callable[
        [Callable[[AfterResponseContext[P]], ResponseChange | None]],
        Callable[[AfterResponseContext[P]], ResponseChange | None],
    ]: ...
    @overload
    def after_response(
        self,
        *,
        labels: Sequence[Label[Any]] | None = None,
        name: str | None = None,
    ) -> Callable[
        [Callable[[AfterResponseContext[object]], ResponseChange | None]],
        Callable[[AfterResponseContext[object]], ResponseChange | None],
    ]: ...
    def after_response(
        self,
        fn: Callable[[AfterResponseContext[Any]], ResponseChange | None] | None = None,
        *,
        labels: Sequence[Label[Any]] | None = None,
        name: str | None = None,
    ) -> Any:
        """Declares a sync `after_response` Hook, returning it unchanged.

        Pass an explicit `name=...` so `hook_failed` details, the Run trace,
        and `run_hook` identify the Hook stably across refactors.
        """
        return self._hook_decorator("after_response", fn, labels=labels, name=name)

    @overload
    def before_navigation(
        self,
        fn: Callable[[PageHookContext[object]], None],
    ) -> Callable[[PageHookContext[object]], None]: ...
    @overload
    def before_navigation(
        self,
        *,
        labels: Sequence[Label[P]],
        name: str | None = None,
    ) -> Callable[
        [Callable[[PageHookContext[P]], None]],
        Callable[[PageHookContext[P]], None],
    ]: ...
    @overload
    def before_navigation(
        self,
        *,
        labels: Sequence[Label[Any]] | None = None,
        name: str | None = None,
    ) -> Callable[
        [Callable[[PageHookContext[object]], None]],
        Callable[[PageHookContext[object]], None],
    ]: ...
    def before_navigation(
        self,
        fn: Callable[[PageHookContext[Any]], None] | None = None,
        *,
        labels: Sequence[Label[Any]] | None = None,
        name: str | None = None,
    ) -> Any:
        """Declares a sync `before_navigation` Hook, returning it unchanged.

        Pass an explicit `name=...` so `hook_failed` details, the Run trace,
        and `run_hook` identify the Hook stably across refactors.
        """
        return self._hook_decorator("before_navigation", fn, labels=labels, name=name)

    @overload
    def after_navigation(
        self,
        fn: Callable[[PageHookContext[object]], None],
    ) -> Callable[[PageHookContext[object]], None]: ...
    @overload
    def after_navigation(
        self,
        *,
        labels: Sequence[Label[P]],
        name: str | None = None,
    ) -> Callable[
        [Callable[[PageHookContext[P]], None]],
        Callable[[PageHookContext[P]], None],
    ]: ...
    @overload
    def after_navigation(
        self,
        *,
        labels: Sequence[Label[Any]] | None = None,
        name: str | None = None,
    ) -> Callable[
        [Callable[[PageHookContext[object]], None]],
        Callable[[PageHookContext[object]], None],
    ]: ...
    def after_navigation(
        self,
        fn: Callable[[PageHookContext[Any]], None] | None = None,
        *,
        labels: Sequence[Label[Any]] | None = None,
        name: str | None = None,
    ) -> Any:
        """Declares a sync `after_navigation` Hook, returning it unchanged.

        Pass an explicit `name=...` so `hook_failed` details, the Run trace,
        and `run_hook` identify the Hook stably across refactors.
        """
        return self._hook_decorator("after_navigation", fn, labels=labels, name=name)

    @overload
    def page_ready(
        self,
        fn: Callable[[PageHookContext[object]], None],
    ) -> Callable[[PageHookContext[object]], None]: ...
    @overload
    def page_ready(
        self,
        *,
        labels: Sequence[Label[P]],
        name: str | None = None,
    ) -> Callable[
        [Callable[[PageHookContext[P]], None]],
        Callable[[PageHookContext[P]], None],
    ]: ...
    @overload
    def page_ready(
        self,
        *,
        labels: Sequence[Label[Any]] | None = None,
        name: str | None = None,
    ) -> Callable[
        [Callable[[PageHookContext[object]], None]],
        Callable[[PageHookContext[object]], None],
    ]: ...
    def page_ready(
        self,
        fn: Callable[[PageHookContext[Any]], None] | None = None,
        *,
        labels: Sequence[Label[Any]] | None = None,
        name: str | None = None,
    ) -> Any:
        """Declares a sync `page_ready` Hook and returns it unchanged (ADR 0104).

        Pass an explicit `name=...` so `hook_failed` details, the Run trace,
        and `run_hook` identify the Hook stably across refactors.
        """
        return self._hook_decorator("page_ready", fn, labels=labels, name=name)

    @overload
    def before_record_commit(
        self,
        fn: Callable[[BeforeRecordCommitContext[object]], object],
    ) -> Callable[[BeforeRecordCommitContext[object]], object]: ...
    @overload
    def before_record_commit(
        self,
        *,
        datasets: Sequence[Dataset[R]],
        labels: Sequence[Label[Any]] | None = None,
        name: str | None = None,
    ) -> Callable[
        [Callable[[BeforeRecordCommitContext[R]], R | None]],
        Callable[[BeforeRecordCommitContext[R]], R | None],
    ]: ...
    @overload
    def before_record_commit(
        self,
        *,
        datasets: Sequence[Dataset[Any]] | None = None,
        labels: Sequence[Label[Any]] | None = None,
        name: str | None = None,
    ) -> Callable[
        [Callable[[BeforeRecordCommitContext[object]], object]],
        Callable[[BeforeRecordCommitContext[object]], object],
    ]: ...
    def before_record_commit(
        self,
        fn: Callable[[BeforeRecordCommitContext[Any]], Any] | None = None,
        *,
        datasets: Sequence[Dataset[Any]] | None = None,
        labels: Sequence[Label[Any]] | None = None,
        name: str | None = None,
    ) -> Any:
        """Declares a sync `before_record_commit` Hook, returning it unchanged.

        Pass an explicit `name=...` so `hook_failed` details, the Run trace,
        and `run_hook` identify the Hook stably across refactors.
        """
        return self._hook_decorator(
            "before_record_commit", fn, labels=labels, datasets=datasets, name=name
        )

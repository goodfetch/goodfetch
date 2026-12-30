"""Unified Python Foxhound attempt and Hook dispatch module (#5134).

Models a single crawl attempt lifecycle (`Attempt`), matching Rust Foxhound's
`Attempt` design, and owns:

- Shared wire decoding (`decode_crawl_request`, `page_response_or_empty`).
- Single-point ending resolution for handlers (`_resolve_handler_ending`) and
  Hooks (`_resolve_hook_ending`).
- One execution-mode-parameterized dispatch core (`_ExecutionMode`,
  `_AsyncMode` for AnyIO loops vs `_SyncMode` for worker threads with a bound
  `CallGroup`) driving both handler dispatch and the five-stage Hook matrix.
- Consolidated attempt-bound handle hosts (`_AttemptHostBase`,
  `AttemptAsyncHost`, `AttemptSyncHost`) propagating `PageAttempt` leases onto
  `session.new_page`, plus weak-key `ThreadedAttemptHost` registration so
  `AsyncCrawlRun` instances never leak through reference cycles.
"""

from __future__ import annotations

import base64
import functools
import traceback
import weakref
from abc import ABC, abstractmethod
from dataclasses import dataclass, field
from typing import (
    TYPE_CHECKING,
    Any,
    Generic,
    Protocol,
    TypeVar,
    cast,
    final,
)

import anyio
import anyio.to_thread
from goodfetch_collie_client.generated.errors import ClosedError, HookFailedError
from goodfetch_collie_client.generated.handles import (
    AsyncPage,
    AsyncSession,
    Page,
    Session,
)
from goodfetch_collie_client.generated.models import (
    KeyValueStoreAttempt,
    NewSessionPageParams,
    PageAttempt,
    PageId,
    PageResponse,
    SessionId,
)
from goodfetch_collie_client.goodfetch_error import GoodfetchError
from goodfetch_collie_client.handle import NotGiven, not_given
from goodfetch_collie_client.portal import CallGroup, call_sync, open_sequence
from goodfetch_collie_client.response import AsyncResponse, Response
from pydantic import BaseModel

from goodfetch_foxhound._internal import crawl_run_internals
from goodfetch_foxhound.crawl import (
    AfterResponseContext,
    AsyncAfterResponseContext,
    AsyncAttemptRun,
    AsyncBeforeRecordCommitContext,
    AsyncBeforeRequestContext,
    AsyncCrawlContext,
    AsyncPageHookContext,
    AttemptEnding,
    AttemptRun,
    BeforeRecordCommitContext,
    BeforeRequestContext,
    Crawl,
    CrawlContext,
    CrawlRequest,
    DatasetRecord,
    HandlerAttempt,
    HookEndedError,
    HookEnding,
    PageHookContext,
    encode_hook_result,
    handler_of,
    hook_of,
    payload_of,
    read_hook_record,
    retry_requested_error,
    snapshot_hook_record,
)
from goodfetch_foxhound.generated.errors import (
    AttemptEndedError,
    HandlerFailedError,
)
from goodfetch_foxhound.generated.models import (
    CrawlHookHandleParams,
    CrawlRequestHandleParams,
    Enqueued,
    HookPageRef,
    RejectedRecord,
    SeedAttempt,
)
from goodfetch_foxhound.generated.operations import (
    AsyncFoxhoundOperations,
    FoxhoundOperations,
)

if TYPE_CHECKING:
    from collections.abc import AsyncIterable, Awaitable, Callable, Iterable, Mapping
    from datetime import timedelta

    from goodfetch_collie_client.connection import ClientConnection
    from goodfetch_collie_client.generated.models import RunId
    from goodfetch_collie_client.handle import (
        AsyncHandleHost,
        AsyncListener,
        AsyncOpens,
        HandleHost,
        Listener,
        Opens,
        Subscription,
    )
    from goodfetch_collie_client.key_value_store import (
        AsyncKeyValueStore,
        KeyValueStore,
    )
    from goodfetch_collie_client.portal import PrivateLoop
    from goodfetch_collie_client.sequence import AsyncSequence, Sequence
    from goodfetch_collie_client.waiters import AsyncExpectContext, ExpectContext
    from pydantic import JsonValue

    from goodfetch_foxhound.crawl import AsyncCrawl, Dataset
    from goodfetch_foxhound.crawl_run import AsyncCrawlRun
    from goodfetch_foxhound.generated.models import (
        AttemptError,
        RequestSeed,
        SitemapSeed,
        SyndicationSeed,
    )
    from goodfetch_foxhound.generated.models import (
        CrawlRequest as WireCrawlRequest,
    )
    from goodfetch_foxhound.generated.open_values import (
        CrawlHookStage,
        FetchTier,
    )

R = TypeVar("R")
_HostId = TypeVar("_HostId")
_ChildHostId = TypeVar("_ChildHostId")
_EventModel = TypeVar("_EventModel", bound=BaseModel)
_ExpectValue = TypeVar("_ExpectValue")


@dataclass(eq=False)
class Attempt:
    """One attempt at a work item: what cancels it, and when it is answered."""

    scope: anyio.CancelScope = field(default_factory=anyio.CancelScope)
    """What closing its Run cancels its handler through."""
    answered: anyio.Event = field(default_factory=anyio.Event)
    """Set once its answer is written, or once it ended unanswered."""
    held_by: set[Attempt] | None = None
    """The attempts of its Run, which hold it until it is answered."""
    calls: CallGroup | None = None
    """Its sync handler's calls, which run outside `scope`; none for an async one."""

    def cancel(self) -> None:
        """Cancels its handler, and each call its sync handler has in flight."""
        self.scope.cancel()
        if self.calls is not None:
            self.calls.cancel()

    def end(self) -> None:
        """Marks it answered, and lets its Run forget it."""
        if self.held_by is not None:
            self.held_by.discard(self)
        self.answered.set()


def decode_crawl_request(
    crawl: AsyncCrawl | Crawl,
    wire_request: WireCrawlRequest,
    attempt_number: int,
) -> CrawlRequest[Any]:
    """Decodes a wire crawl request, its base64 body, and its typed Label Payload."""
    raw_body = (
        None if wire_request.body is None else base64.b64decode(wire_request.body.root)
    )
    return CrawlRequest(
        id=wire_request.id,
        url=wire_request.url,
        label=wire_request.label,
        method=wire_request.method.root,
        payload=payload_of(crawl, wire_request.label, wire_request.payload),
        headers=dict(wire_request.headers or {}),
        depth=wire_request.depth or 0,
        attempt=attempt_number,
        body=raw_body,
    )


def page_response_or_empty(response: PageResponse | None, url: str) -> PageResponse:
    """Returns `response`, or a zero-status fallback `PageResponse` for `url`."""
    if response is not None:
        return response
    return PageResponse(
        url=url,
        status=0,
        status_text="",
        headers={},
        request_id="",
        from_service_worker=False,
    )


def _with_page_attempt(params: BaseModel, attempt: PageAttempt) -> BaseModel:
    """Attaches the bound handler attempt to `session.new_page` params when absent."""
    if isinstance(params, NewSessionPageParams) and params.attempt is None:
        return params.model_copy(update={"attempt": attempt})
    return params


class _AttemptHostBase(ABC, Generic[_HostId]):
    """Shared attempt-binding base for async and sync handle hosts."""

    def __init__(self, attempt: PageAttempt) -> None:
        self._attempt = attempt

    @property
    @abstractmethod
    def _host(self) -> AsyncHandleHost[_HostId] | HandleHost[_HostId]: ...

    @property
    def id(self) -> _HostId:
        return self._host.id

    @property
    def connection(self) -> ClientConnection:
        return self._host.connection

    def _bind_params(self, params: BaseModel) -> BaseModel:
        return _with_page_attempt(params, self._attempt)


class AttemptAsyncHost(_AttemptHostBase[_HostId]):
    """Async handle host bound to one attempt's `(crawl_request_id, lease_epoch)`."""

    def __init__(self, inner: AsyncHandleHost[_HostId], attempt: PageAttempt) -> None:
        super().__init__(attempt)
        self._inner = inner

    @property
    def _host(self) -> AsyncHandleHost[_HostId]:
        return self._inner

    async def call(
        self,
        operation: str,
        params: BaseModel,
        *,
        timeout_setting: str | None = None,
        on_dispatch: Callable[[], None] | None = None,
    ) -> object:
        return await self._inner.call(
            operation,
            self._bind_params(params),
            timeout_setting=timeout_setting,
            on_dispatch=on_dispatch,
        )

    def expect_call(
        self,
        operation: str,
        params: BaseModel,
        transform: Callable[[object], _ExpectValue],
        *,
        timeout_setting: str | None = None,
    ) -> AsyncExpectContext[_ExpectValue]:
        return self._inner.expect_call(
            operation,
            self._bind_params(params),
            transform,
            timeout_setting=timeout_setting,
        )

    async def wait_event(
        self,
        operation: str,
        params: BaseModel,
        event: str,
        payload: type[_EventModel],
        *,
        predicate: Callable[[Any], Awaitable[bool] | bool] | None = None,
        timeout: timedelta | NotGiven | None = not_given,
        opens: AsyncOpens[Any, Any] | None = None,
    ) -> object:
        return await self._inner.wait_event(
            operation,
            params,
            event,
            payload,
            predicate=predicate,
            timeout=timeout,
            opens=opens,
        )

    def expect_event(
        self,
        operation: str,
        params: BaseModel,
        event: str,
        payload: type[_EventModel],
        *,
        predicate: Callable[[Any], Awaitable[bool] | bool] | None = None,
        timeout: timedelta | NotGiven | None = not_given,
        opens: AsyncOpens[Any, Any] | None = None,
    ) -> AsyncExpectContext[object]:
        return self._inner.expect_event(
            operation,
            params,
            event,
            payload,
            predicate=predicate,
            timeout=timeout,
            opens=opens,
        )

    async def raw(self, operation: str, params: Mapping[str, object]) -> JsonValue:
        return await self._inner.raw(operation, params)

    def child(self, id: _ChildHostId) -> AsyncHandleHost[_ChildHostId]:
        return AttemptAsyncHost(self._inner.child(id), self._attempt)

    async def close(self, operation: str, params: BaseModel) -> None:
        await self._inner.close(operation, params)

    def listen(
        self,
        operation: str,
        params: BaseModel,
        event: str,
        payload: type[_EventModel],
        listener: AsyncListener[Any],
        opens: AsyncOpens[Any, Any] | None = None,
    ) -> Subscription:
        return self._inner.listen(operation, params, event, payload, listener, opens)

    def listen_published(
        self,
        operation: str,
        params: BaseModel,
        event: str,
        param: str,
        payload: type[_EventModel],
        listener: AsyncListener[_EventModel],
    ) -> Subscription:
        return self._inner.listen_published(
            operation, params, event, param, payload, listener
        )


class AttemptSyncHost(_AttemptHostBase[_HostId]):
    """Sync handle host bound to one attempt's `(crawl_request_id, lease_epoch)`."""

    def __init__(self, inner: HandleHost[_HostId], attempt: PageAttempt) -> None:
        super().__init__(attempt)
        self._inner = inner

    @property
    def _host(self) -> HandleHost[_HostId]:
        return self._inner

    @property
    def loop(self) -> PrivateLoop:
        return self._inner.loop

    def call(
        self,
        operation: str,
        params: BaseModel,
        *,
        timeout_setting: str | None = None,
        on_dispatch: Callable[[], None] | None = None,
    ) -> object:
        return self._inner.call(
            operation,
            self._bind_params(params),
            timeout_setting=timeout_setting,
            on_dispatch=on_dispatch,
        )

    def expect_call(
        self,
        operation: str,
        params: BaseModel,
        transform: Callable[[object], _ExpectValue],
        *,
        timeout_setting: str | None = None,
    ) -> ExpectContext[_ExpectValue]:
        return self._inner.expect_call(
            operation,
            self._bind_params(params),
            transform,
            timeout_setting=timeout_setting,
        )

    def wait_event(
        self,
        operation: str,
        params: BaseModel,
        event: str,
        payload: type[_EventModel],
        *,
        predicate: Callable[[Any], bool] | None = None,
        timeout: timedelta | NotGiven | None = not_given,
        opens: Opens[Any, Any] | None = None,
    ) -> object:
        return self._inner.wait_event(
            operation,
            params,
            event,
            payload,
            predicate=predicate,
            timeout=timeout,
            opens=opens,
        )

    def expect_event(
        self,
        operation: str,
        params: BaseModel,
        event: str,
        payload: type[_EventModel],
        *,
        predicate: Callable[[Any], bool] | None = None,
        timeout: timedelta | NotGiven | None = not_given,
        opens: Opens[Any, Any] | None = None,
    ) -> ExpectContext[object]:
        return self._inner.expect_event(
            operation,
            params,
            event,
            payload,
            predicate=predicate,
            timeout=timeout,
            opens=opens,
        )

    def raw(self, operation: str, params: Mapping[str, object]) -> JsonValue:
        return self._inner.raw(operation, params)

    def child(self, id: _ChildHostId) -> HandleHost[_ChildHostId]:
        return AttemptSyncHost(self._inner.child(id), self._attempt)

    def close(self, operation: str, params: BaseModel) -> None:
        self._inner.close(operation, params)

    def listen(
        self,
        operation: str,
        params: BaseModel,
        event: str,
        payload: type[_EventModel],
        listener: Listener[Any],
        opens: Opens[Any, Any] | None = None,
    ) -> Subscription:
        return self._inner.listen(operation, params, event, payload, listener, opens)

    def listen_published(
        self,
        operation: str,
        params: BaseModel,
        event: str,
        param: str,
        payload: type[_EventModel],
        listener: Listener[_EventModel],
    ) -> Subscription:
        return self._inner.listen_published(
            operation, params, event, param, payload, listener
        )


@final
class _AttemptReads:
    """What an `AsyncAttemptRun` reads and seeds its Run through."""

    def __init__(self, run: AsyncCrawlRun, attempt: SeedAttempt) -> None:
        self._run = run
        self._attempt = attempt

    @property
    def crawl(self) -> AsyncCrawl | Crawl | None:
        """The crawl whose Labels the handler can use."""
        return crawl_run_internals(self._run).crawl

    def records(
        self, dataset: Dataset[R], after: int | None, *, fresh: bool = False
    ) -> AsyncSequence[DatasetRecord[R]]:
        """The Records of `dataset` committed when it is sent, past `after`."""
        return crawl_run_internals(self._run).committed_records(
            self._run, dataset, after, fresh=fresh
        )

    def rejected_records(
        self, dataset: Dataset[Any], after: int | None
    ) -> AsyncSequence[RejectedRecord]:
        """The rejected Records of `dataset` committed when it is sent, past `after`."""
        return crawl_run_internals(self._run).rejected(
            self._run, dataset, after, committed=True
        )

    async def add_seed(
        self, candidate: RequestSeed | SitemapSeed | SyndicationSeed
    ) -> Enqueued:
        """Adds one seed staged with this attempt."""
        return await crawl_run_internals(self._run).add_seed(
            self._run, candidate, attempt=self._attempt
        )

    def add_seeds(
        self,
        seeds: Iterable[RequestSeed | SitemapSeed | SyndicationSeed]
        | AsyncIterable[RequestSeed | SitemapSeed | SyndicationSeed],
    ) -> AsyncSequence[Enqueued]:
        """Streams seeds staged with this attempt."""
        return crawl_run_internals(self._run).add_seeds(
            self._run, seeds, attempt=self._attempt
        )


@final
class _ThreadedReads:
    """What an `AttemptRun` reads and seeds its Run through, on the loop."""

    def __init__(self, loop: PrivateLoop, reads: _AttemptReads) -> None:
        self._loop = loop
        self._reads = reads

    @property
    def crawl(self) -> AsyncCrawl | Crawl | None:
        """Validate single seeds on the handler's thread before entering the loop."""
        return self._reads.crawl

    def records(
        self, dataset: Dataset[R], after: int | None, *, fresh: bool = False
    ) -> Sequence[DatasetRecord[R]]:
        """The Records of `dataset` committed when it is sent, past `after`."""
        reads = self._reads
        return open_sequence(
            self._loop,
            "run.records",
            lambda: reads.records(dataset, after, fresh=fresh),
        )

    def rejected_records(
        self, dataset: Dataset[Any], after: int | None
    ) -> Sequence[RejectedRecord]:
        """The rejected Records of `dataset` committed when it is sent, past `after`."""
        return open_sequence(
            self._loop,
            "run.rejected_records",
            functools.partial(self._reads.rejected_records, dataset, after),
        )

    def add_seed(
        self, candidate: RequestSeed | SitemapSeed | SyndicationSeed
    ) -> Enqueued:
        """Adds one seed staged with this attempt, on the loop."""
        return call_sync(
            self._loop,
            "run.add_seed",
            functools.partial(self._reads.add_seed, candidate),
        )

    def add_seeds(
        self, seeds: Iterable[RequestSeed | SitemapSeed | SyndicationSeed]
    ) -> Sequence[Enqueued]:
        """Streams seeds staged with this attempt, on the loop."""
        return open_sequence(
            self._loop,
            "run.add_seeds",
            functools.partial(self._reads.add_seeds, seeds),
        )


@dataclass(frozen=True)
class ThreadedAttemptHost:
    """What a sync crawl's handlers reach its Run through, from the private loop.

    Holds the `CrawlRun`'s host, never the `CrawlRun` itself, which holds the
    `AsyncCrawlRun` that keys it weakly in `_threaded`.
    """

    loop: PrivateLoop
    """The Connection's private loop, which its handlers' reads run on."""
    host: HandleHost[RunId]
    """The sync host its handlers call through."""
    key_value_store: Callable[[KeyValueStoreAttempt], KeyValueStore]
    """Opens the Run's Key-value store bound to one of its handlers' attempts."""

    def page_of(
        self, page_id: PageId, session_id: SessionId, attempt: PageAttempt
    ) -> tuple[HandleHost[PageId], Page]:
        """The page of ID `page_id` the engine lends a handler, in its serving Session.

        Its Session handle is bound directly to `attempt`'s
        `(crawl_request_id, lease_epoch)` so every `session.new_page` carries
        that attempt even if retained after handler return, called from another
        thread, or preceded by a program `run.new_page()` (ADR 0092; #2288).
        """
        attempt_host: HandleHost[SessionId] = AttemptSyncHost(
            self.host.child(session_id), attempt
        )
        page_host = attempt_host.child(page_id)
        return page_host, Page(page_host, Session(attempt_host))


_threaded: weakref.WeakKeyDictionary[AsyncCrawlRun, ThreadedAttemptHost] = (
    weakref.WeakKeyDictionary()
)
"""What the handlers of each Run a `CrawlRun` drives reach it through."""


def register_threaded_attempt_host(
    run: AsyncCrawlRun, host: ThreadedAttemptHost
) -> None:
    """Associates a sync `CrawlRun`'s host adapter weakly with its `AsyncCrawlRun`."""
    _threaded[run] = host


class _ExecutionMode(Protocol):
    """Execution adapter parameterizing handler and Hook dispatch (async vs sync)."""

    def build_handler_context(
        self,
        crawl_request: CrawlRequest[Any],
        lease: HandlerAttempt,
        page_id: PageId,
        session_id: SessionId,
        page_response: PageResponse,
        seed_attempt: SeedAttempt,
        page_attempt: PageAttempt,
        kv_attempt: KeyValueStoreAttempt,
        tier: FetchTier,
    ) -> object: ...

    def build_before_request_context(
        self,
        crawl_request: CrawlRequest[Any],
        seed_attempt: SeedAttempt,
        kv_attempt: KeyValueStoreAttempt,
        tier: FetchTier | None,
        previous_error: AttemptError | None,
        ending: HookEnding,
    ) -> object: ...

    def build_after_response_context(
        self,
        crawl_request: CrawlRequest[Any],
        seed_attempt: SeedAttempt,
        kv_attempt: KeyValueStoreAttempt,
        page_ref: HookPageRef,
        page_attempt: PageAttempt,
        tier: FetchTier | None,
        page_response: PageResponse,
        ending: HookEnding,
    ) -> object: ...

    def build_page_hook_context(
        self,
        crawl_request: CrawlRequest[Any],
        seed_attempt: SeedAttempt,
        kv_attempt: KeyValueStoreAttempt,
        page_ref: HookPageRef,
        page_attempt: PageAttempt,
        tier: FetchTier | None,
        stage: CrawlHookStage,
    ) -> object: ...

    def build_before_record_commit_context(
        self,
        crawl_request: CrawlRequest[Any],
        seed_attempt: SeedAttempt,
        kv_attempt: KeyValueStoreAttempt,
        dataset_name: str,
        initial_record: object,
        ending: HookEnding,
    ) -> object: ...

    async def invoke(
        self,
        fn: Callable[..., object],
        context: object,
        attempt: Attempt,
    ) -> object: ...


class _AsyncMode:
    """Direct AnyIO event-loop execution mode for `AsyncCrawl` attempts."""

    def __init__(
        self,
        run: AsyncCrawlRun,
        run_host: AsyncHandleHost[RunId],
        key_value_store: Callable[[KeyValueStoreAttempt], AsyncKeyValueStore],
    ) -> None:
        self._run = run
        self._host = run_host
        self._key_value_store = key_value_store

    def _attempt_run(
        self, seed_attempt: SeedAttempt, kv_attempt: KeyValueStoreAttempt
    ) -> AsyncAttemptRun:
        store = self._key_value_store(kv_attempt)
        return AsyncAttemptRun(
            self._run.id, store, _AttemptReads(self._run, seed_attempt)
        )

    def _page_of(
        self, page_id: PageId, session_id: SessionId, attempt: PageAttempt
    ) -> tuple[AsyncHandleHost[PageId], AsyncPage]:
        attempt_host: AsyncHandleHost[SessionId] = AttemptAsyncHost(
            self._host.child(session_id), attempt
        )
        page_host = attempt_host.child(page_id)
        return page_host, AsyncPage(page_host, AsyncSession(attempt_host))

    def build_handler_context(
        self,
        crawl_request: CrawlRequest[Any],
        lease: HandlerAttempt,
        page_id: PageId,
        session_id: SessionId,
        page_response: PageResponse,
        seed_attempt: SeedAttempt,
        page_attempt: PageAttempt,
        kv_attempt: KeyValueStoreAttempt,
        tier: FetchTier,
    ) -> AsyncCrawlContext[Any]:
        page_host, page = self._page_of(page_id, session_id, page_attempt)
        return AsyncCrawlContext(
            crawl_request,
            lease,
            self._attempt_run(seed_attempt, kv_attempt),
            AsyncFoxhoundOperations(self._host),
            page,
            page_host,
            self._host,
            AsyncResponse(page_host, page_response),
            tier,
        )

    def build_before_request_context(
        self,
        crawl_request: CrawlRequest[Any],
        seed_attempt: SeedAttempt,
        kv_attempt: KeyValueStoreAttempt,
        tier: FetchTier | None,
        previous_error: AttemptError | None,
        ending: HookEnding,
    ) -> AsyncBeforeRequestContext[Any]:
        return AsyncBeforeRequestContext(
            crawl_request,
            self._attempt_run(seed_attempt, kv_attempt),
            tier,
            previous_error,
            ending,
        )

    def build_after_response_context(
        self,
        crawl_request: CrawlRequest[Any],
        seed_attempt: SeedAttempt,
        kv_attempt: KeyValueStoreAttempt,
        page_ref: HookPageRef,
        page_attempt: PageAttempt,
        tier: FetchTier | None,
        page_response: PageResponse,
        ending: HookEnding,
    ) -> AsyncAfterResponseContext[Any]:
        page_host, _ = self._page_of(
            page_ref.page_id, page_ref.session_id, page_attempt
        )
        return AsyncAfterResponseContext(
            crawl_request,
            self._attempt_run(seed_attempt, kv_attempt),
            tier,
            AsyncResponse(page_host, page_response),
            ending,
        )

    def build_page_hook_context(
        self,
        crawl_request: CrawlRequest[Any],
        seed_attempt: SeedAttempt,
        kv_attempt: KeyValueStoreAttempt,
        page_ref: HookPageRef,
        page_attempt: PageAttempt,
        tier: FetchTier | None,
        stage: CrawlHookStage,
    ) -> AsyncPageHookContext[Any]:
        _, page = self._page_of(page_ref.page_id, page_ref.session_id, page_attempt)
        return AsyncPageHookContext(
            crawl_request,
            self._attempt_run(seed_attempt, kv_attempt),
            tier,
            stage,
            page,
        )

    def build_before_record_commit_context(
        self,
        crawl_request: CrawlRequest[Any],
        seed_attempt: SeedAttempt,
        kv_attempt: KeyValueStoreAttempt,
        dataset_name: str,
        initial_record: object,
        ending: HookEnding,
    ) -> AsyncBeforeRecordCommitContext[Any]:
        return AsyncBeforeRecordCommitContext(
            crawl_request,
            self._attempt_run(seed_attempt, kv_attempt),
            dataset_name,
            initial_record,
            ending,
        )

    async def invoke(
        self,
        fn: Callable[..., object],
        context: object,
        attempt: Attempt,
    ) -> object:
        del attempt
        return await cast("Callable[[object], Awaitable[object]]", fn)(context)


class _SyncMode:
    """Worker-thread execution mode with private-loop `CallGroup` for sync `Crawl`."""

    def __init__(
        self,
        run: AsyncCrawlRun,
        threaded: ThreadedAttemptHost,
        stopped: Callable[[], ClosedError],
    ) -> None:
        self._run = run
        self._threaded = threaded
        self._stopped = stopped

    def _attempt_run(
        self, seed_attempt: SeedAttempt, kv_attempt: KeyValueStoreAttempt
    ) -> AttemptRun:
        return AttemptRun(
            self._run.id,
            self._threaded.key_value_store(kv_attempt),
            _ThreadedReads(self._threaded.loop, _AttemptReads(self._run, seed_attempt)),
        )

    def build_handler_context(
        self,
        crawl_request: CrawlRequest[Any],
        lease: HandlerAttempt,
        page_id: PageId,
        session_id: SessionId,
        page_response: PageResponse,
        seed_attempt: SeedAttempt,
        page_attempt: PageAttempt,
        kv_attempt: KeyValueStoreAttempt,
        tier: FetchTier,
    ) -> CrawlContext[Any]:
        page_host, page = self._threaded.page_of(page_id, session_id, page_attempt)
        return CrawlContext(
            crawl_request,
            lease,
            self._attempt_run(seed_attempt, kv_attempt),
            FoxhoundOperations(self._threaded.host),
            page,
            page_host,
            self._threaded.host,
            Response(page_host, page_response),
            tier,
        )

    def build_before_request_context(
        self,
        crawl_request: CrawlRequest[Any],
        seed_attempt: SeedAttempt,
        kv_attempt: KeyValueStoreAttempt,
        tier: FetchTier | None,
        previous_error: AttemptError | None,
        ending: HookEnding,
    ) -> BeforeRequestContext[Any]:
        return BeforeRequestContext(
            crawl_request,
            self._attempt_run(seed_attempt, kv_attempt),
            tier,
            previous_error,
            ending,
        )

    def build_after_response_context(
        self,
        crawl_request: CrawlRequest[Any],
        seed_attempt: SeedAttempt,
        kv_attempt: KeyValueStoreAttempt,
        page_ref: HookPageRef,
        page_attempt: PageAttempt,
        tier: FetchTier | None,
        page_response: PageResponse,
        ending: HookEnding,
    ) -> AfterResponseContext[Any]:
        page_host, _ = self._threaded.page_of(
            page_ref.page_id, page_ref.session_id, page_attempt
        )
        return AfterResponseContext(
            crawl_request,
            self._attempt_run(seed_attempt, kv_attempt),
            tier,
            Response(page_host, page_response),
            ending,
        )

    def build_page_hook_context(
        self,
        crawl_request: CrawlRequest[Any],
        seed_attempt: SeedAttempt,
        kv_attempt: KeyValueStoreAttempt,
        page_ref: HookPageRef,
        page_attempt: PageAttempt,
        tier: FetchTier | None,
        stage: CrawlHookStage,
    ) -> PageHookContext[Any]:
        _, page = self._threaded.page_of(
            page_ref.page_id, page_ref.session_id, page_attempt
        )
        return PageHookContext(
            crawl_request,
            self._attempt_run(seed_attempt, kv_attempt),
            tier,
            stage,
            page,
        )

    def build_before_record_commit_context(
        self,
        crawl_request: CrawlRequest[Any],
        seed_attempt: SeedAttempt,
        kv_attempt: KeyValueStoreAttempt,
        dataset_name: str,
        initial_record: object,
        ending: HookEnding,
    ) -> BeforeRecordCommitContext[Any]:
        return BeforeRecordCommitContext(
            crawl_request,
            self._attempt_run(seed_attempt, kv_attempt),
            dataset_name,
            initial_record,
            ending,
        )

    async def invoke(
        self,
        fn: Callable[..., object],
        context: object,
        attempt: Attempt,
    ) -> object:
        # The thread's calls run on the loop outside the attempt's scope,
        # which waits for the thread, so closing the Run cancels them apart.
        attempt.calls = CallGroup(self._stopped)
        with attempt.calls.bound():
            return await anyio.to_thread.run_sync(
                cast("Callable[[object], object]", fn), context
            )


def _execution_mode(
    run: AsyncCrawlRun,
    crawl: AsyncCrawl | Crawl,
    *,
    run_host: AsyncHandleHost[RunId],
    async_key_value_store: Callable[[KeyValueStoreAttempt], AsyncKeyValueStore],
    stopped: Callable[[], ClosedError],
) -> _ExecutionMode:
    if not isinstance(crawl, Crawl):
        return _AsyncMode(run, run_host, async_key_value_store)
    threaded = _threaded.get(run)
    if threaded is None:
        message = "invariant: a sync crawl's Run has its `CrawlRun`"
        raise RuntimeError(message)
    return _SyncMode(run, threaded, stopped)


async def _dispatch_handler(
    mode: _ExecutionMode,
    run_id: str,
    crawl: AsyncCrawl | Crawl,
    handler: Callable[..., object],
    request: CrawlRequestHandleParams,
    attempt: Attempt,
    ending: AttemptEnding,
) -> None:
    """Builds the handler context once and runs it under `mode`."""
    crawl_request = decode_crawl_request(crawl, request.crawl_request, request.attempt)
    lease = HandlerAttempt(
        run_id=run_id,
        crawl_request_id=request.crawl_request.id,
        lease_epoch=request.lease_epoch,
        crawl=crawl,
        page_id=request.page_id,
        attempt_number=request.attempt,
        ending=ending,
    )
    page_response = page_response_or_empty(request.response, request.crawl_request.url)
    seed_attempt = SeedAttempt(
        crawl_request_id=lease.crawl_request_id, lease_epoch=lease.lease_epoch
    )
    page_attempt = PageAttempt(
        crawl_request_id=lease.crawl_request_id, lease_epoch=lease.lease_epoch
    )
    context = mode.build_handler_context(
        crawl_request,
        lease,
        request.page_id,
        request.session.id,
        page_response,
        seed_attempt,
        page_attempt,
        lease.key_value_store_attempt(),
        request.tier,
    )
    await mode.invoke(handler, context, attempt)


async def _dispatch_hook(
    mode: _ExecutionMode,
    crawl: AsyncCrawl | Crawl,
    hook: Callable[..., object],
    request: CrawlHookHandleParams,
    attempt: Attempt,
    ending: HookEnding,
) -> tuple[object, str | None]:
    """Builds the five-stage Hook context once and runs it under `mode`."""
    wire_req = request.crawl_request
    crawl_request = decode_crawl_request(crawl, wire_req, request.attempt)
    seed_attempt = SeedAttempt(
        crawl_request_id=wire_req.id, lease_epoch=request.lease_epoch
    )
    page_attempt = PageAttempt(
        crawl_request_id=wire_req.id, lease_epoch=request.lease_epoch
    )
    kv_attempt = KeyValueStoreAttempt(
        crawl_request_id=wire_req.id, lease_epoch=request.lease_epoch
    )
    stage = request.stage
    initial_record_json: str | None = None
    if stage == "before_request":
        ctx: object = mode.build_before_request_context(
            crawl_request,
            seed_attempt,
            kv_attempt,
            request.tier,
            request.previous_error,
            ending,
        )
    elif stage == "after_response":
        page_ref = _require_hook_page(request)
        page_response = page_response_or_empty(request.response, wire_req.url)
        ctx = mode.build_after_response_context(
            crawl_request,
            seed_attempt,
            kv_attempt,
            page_ref,
            page_attempt,
            request.tier,
            page_response,
            ending,
        )
    elif stage in ("before_navigation", "after_navigation", "page_ready"):
        page_ref = _require_hook_page(request)
        ctx = mode.build_page_hook_context(
            crawl_request,
            seed_attempt,
            kv_attempt,
            page_ref,
            page_attempt,
            request.tier,
            stage,
        )
    elif stage == "before_record_commit":
        dataset_name = "" if request.record is None else request.record.dataset
        initial_record = (
            None
            if request.record is None
            else read_hook_record(crawl, dataset_name, request.record.data)
        )
        initial_record_json = snapshot_hook_record(initial_record)
        ctx = mode.build_before_record_commit_context(
            crawl_request,
            seed_attempt,
            kv_attempt,
            dataset_name,
            initial_record,
            ending,
        )
    else:
        raise _unsupported_hook_stage(stage, request.hook, wire_req.label)
    returned = await mode.invoke(hook, ctx, attempt)
    return returned, initial_record_json


def _ended_finish_reason(error: AttemptEndedError) -> str:
    ended_reason = (
        error.details.get("reason") if isinstance(error.details, dict) else None
    )
    return ended_reason if isinstance(ended_reason, str) else "ended"


def _resolve_handler_ending(
    label: str,
    ending: AttemptEnding,
    outcome: BaseException | None,
) -> dict[str, object]:
    """Resolves a handler attempt's ending, return, or exception in one place."""
    if ending.kind == "skipped":
        return {"skipped": {"message": ending.message}}
    if ending.kind == "retry":
        raise retry_requested_error(ending.message) from None
    if outcome is None:
        return {}
    if isinstance(outcome, AttemptEndedError | GoodfetchError):
        raise outcome
    if isinstance(outcome, Exception):
        raise handler_failed(label, outcome) from outcome
    raise outcome


def _resolve_hook_ending(
    stage: str,
    hook_name: str,
    label: str,
    ending: HookEnding,
    returned: object,
    initial_record_json: str | None,
    outcome: Exception | None,
) -> dict[str, object]:
    """Resolves a Hook invocation's ending, return value, or failure in one place."""
    if ending.wire is not None:
        return {"ending": ending.wire}
    if isinstance(outcome, HookEndedError):
        return {}
    if isinstance(outcome, GoodfetchError) and outcome.code in (
        "call_cancelled",
        "closed",
    ):
        raise outcome
    if outcome is not None:
        raise _hook_failed(stage, hook_name, label, outcome) from outcome
    return encode_hook_result(stage, returned, initial_record_json)


async def handle_crawl_request(
    run: AsyncCrawlRun,
    *,
    crawl: AsyncCrawl | Crawl | None,
    request: CrawlRequestHandleParams,
    attempt: Attempt,
    attempts: set[Attempt],
    stopping: bool,
    run_host: AsyncHandleHost[RunId],
    async_key_value_store: Callable[[KeyValueStoreAttempt], AsyncKeyValueStore],
    stopped: Callable[[], ClosedError],
) -> dict[str, object]:
    """Runs the handler of `request`'s Label on `attempt`.

    Raises:
        HandlerFailedError: The Label has no handler, or the handler raised an
            exception of its own.
        ClosedError: The Run is closed, which stopped the attempt.
    """
    label = request.crawl_request.label
    handler = None if crawl is None else handler_of(crawl, label)
    if crawl is None or handler is None:
        message = f"the Crawl attaches no handler to the Label {label}"
        raise HandlerFailedError(
            message,
            fix="Attach one with `@crawl.handle(label)` before starting the crawl.",
            details={"label": label},
        )
    if stopping:
        raise stopped()
    attempts.add(attempt)
    attempt.held_by = attempts
    ending = AttemptEnding()
    finish_reason = "run_closed"
    outcome: BaseException | None = None
    with attempt.scope:
        try:
            mode = _execution_mode(
                run,
                crawl,
                run_host=run_host,
                async_key_value_store=async_key_value_store,
                stopped=stopped,
            )
            await _dispatch_handler(
                mode, run.id, crawl, handler, request, attempt, ending
            )
            if not attempt.scope.cancel_called:
                finish_reason = "returned"
        except AttemptEndedError as ended_error:
            outcome = ended_error
            if not attempt.scope.cancel_called:
                finish_reason = _ended_finish_reason(ended_error)
        except Exception as error:
            outcome = error
            if not attempt.scope.cancel_called:
                finish_reason = "handler_failed"
        finally:
            ending.finish(finish_reason)
        if not attempt.scope.cancel_called:
            return _resolve_handler_ending(label, ending, outcome)
    # Only closing the Run cancels the attempt's scope.
    ending.finish("run_closed")
    raise stopped()


async def handle_crawl_hook(
    run: AsyncCrawlRun,
    *,
    crawl: AsyncCrawl | Crawl | None,
    request: CrawlHookHandleParams,
    attempt: Attempt,
    attempts: set[Attempt],
    stopping: bool,
    run_host: AsyncHandleHost[RunId],
    async_key_value_store: Callable[[KeyValueStoreAttempt], AsyncKeyValueStore],
    stopped: Callable[[], ClosedError],
) -> dict[str, object]:
    """Runs the declared Hook in code named by `request.hook` (ADR 0104)."""
    label = request.crawl_request.label
    hook = None if crawl is None else hook_of(crawl, request.hook)
    if crawl is None or hook is None:
        raise HookFailedError(
            f"the Crawl declares no Hook named `{request.hook}` "
            f"at stage `{request.stage}`",
            fix="Declare the Hook on the Crawl before starting the crawl.",
            details={
                "stage": str(request.stage),
                "hook": request.hook,
                "label": label,
                "exception_type": "LookupError",
                "exception_message": (
                    f"the Crawl declares no Hook named `{request.hook}`"
                ),
                "exception_stack": "",
                "wrapped_code": None,
            },
        )
    if stopping:
        raise stopped()
    attempts.add(attempt)
    attempt.held_by = attempts
    ending = HookEnding()
    returned: object = None
    initial_record_json: str | None = None
    outcome: Exception | None = None
    with attempt.scope:
        try:
            mode = _execution_mode(
                run,
                crawl,
                run_host=run_host,
                async_key_value_store=async_key_value_store,
                stopped=stopped,
            )
            returned, initial_record_json = await _dispatch_hook(
                mode, crawl, hook, request, attempt, ending
            )
        except Exception as error:
            outcome = error
        finally:
            ending.close(request.crawl_request.id)
        if not attempt.scope.cancel_called:
            return _resolve_hook_ending(
                str(request.stage),
                request.hook,
                label,
                ending,
                returned,
                initial_record_json,
                outcome,
            )
    raise stopped()


def _unsupported_hook_stage(stage: str, hook: str, label: str) -> HookFailedError:
    """Returns the non-retryable `hook_failed`/`invalid_params` for an unknown stage."""
    message = f"unsupported Hook stage `{stage}`"
    error = HookFailedError(
        message,
        details={
            "stage": stage,
            "hook": hook,
            "label": label,
            "exception_type": "HookFailedError",
            "exception_message": message,
            "exception_stack": "",
            "wrapped_code": "invalid_params",
        },
    )
    error.retryable = False
    return error


def _require_hook_page(request: CrawlHookHandleParams) -> HookPageRef:
    """Returns `request.page`, or fails with `hook_failed`/`invalid_params`."""
    page = request.page
    if page is None:
        stage = str(request.stage)
        message = f"a `{stage}` Hook call carried no `page`"
        error = HookFailedError(
            message,
            details={
                "stage": stage,
                "hook": request.hook,
                "label": request.crawl_request.label,
                "exception_type": "HookFailedError",
                "exception_message": message,
                "exception_stack": "",
                "wrapped_code": "invalid_params",
            },
        )
        error.retryable = False
        raise error
    return page


def _hook_failed(
    stage: str, hook: str, label: str, error: Exception
) -> HookFailedError:
    """The `hook_failed` of a Hook that raised `error` (ADRs 0079 and 0104)."""
    kind = type(error).__name__
    message = str(error)
    if isinstance(error, GoodfetchError) and error.code == "hook_failed":
        inner = (
            error.details.get("wrapped_code")
            if isinstance(error.details, dict)
            else None
        )
        wrapped_code: str | None = inner if isinstance(inner, str) else None
    elif isinstance(error, GoodfetchError):
        wrapped_code = error.code
    else:
        wrapped_code = None
    failed = HookFailedError(
        f"the `{stage}` Hook `{hook}` failed with {kind}: {message}",
        details={
            "stage": stage,
            "hook": hook,
            "label": label,
            "exception_type": kind,
            "exception_message": message,
            "exception_stack": "".join(traceback.format_tb(error.__traceback__)),
            "wrapped_code": wrapped_code,
        },
    )
    if isinstance(error, GoodfetchError):
        failed.retryable = error.retryable
    return failed


def handler_failed(label: str, error: Exception) -> HandlerFailedError:
    """The `handler_failed` of a handler that raised `error`, its own (ADR 0109).

    The message names the exception's type and message, and the details
    carry them with the frames of its traceback.
    """
    kind = type(error).__name__
    message = str(error)
    return HandlerFailedError(
        f"the handler of the Label {label} failed with {kind}: {message}",
        details={
            "exception_type": kind,
            "exception_message": message,
            "exception_stack": "".join(traceback.format_tb(error.__traceback__)),
        },
    )

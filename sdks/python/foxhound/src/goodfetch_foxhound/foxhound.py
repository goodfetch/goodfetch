"""Foxhound's Connection types (ADRs 0078, 0081, 0090 and 0095).

`AsyncFoxhound.connect()` and the sync `Foxhound.connect()` find Foxhound's
executable, start it as an Attached engine with exactly the program's
environment map, finish `hello`, naming Foxhound, and set the Connection's
Limits before they return, so a Collie engine refuses it there with
`not_in_product`. Everything else is the Collie client package's common
Connection, whose members `AsyncCollie` and `Collie` carry under the same
names; its Runs, results and error classes are that package's own, so a
helper written for Collie takes them (ADR 0095). Foxhound contains Collie
(ADR 0084), so its Connection raises the classes of Collie's Error codes and
of its own. Collie's `collie.py` and TypeScript's `foxhound.ts` are its
twins.
"""

from __future__ import annotations

import functools
from pathlib import Path
from typing import TYPE_CHECKING, Unpack, overload

from goodfetch_collie_client._internal import (
    register_async_model_crawl_run_opener,
    register_sync_model_crawl_run_opener,
)
from goodfetch_collie_client._lifecycle import Opening, open_sync
from goodfetch_collie_client._sdk_handlers import (
    declared_handlers,
    serve_async_handlers,
    serve_sync_handlers,
)
from goodfetch_collie_client.connection import ClientConnection, closed_error
from goodfetch_collie_client.connection_type import AsyncConnection, Connection
from goodfetch_collie_client.generated.errors import (
    ERROR_CLASSES as COLLIE_ERROR_CLASSES,
)
from goodfetch_collie_client.generated.operations import (
    OPERATION_CLASSES as COLLIE_OPERATION_CLASSES,
)
from goodfetch_collie_client.handle import NotGiven, not_given
from goodfetch_collie_client.listeners import MAX_LISTENER_QUEUE
from goodfetch_collie_client.markers import warn_entry
from goodfetch_collie_client.portal import LoopStopped, PrivateLoop
from goodfetch_collie_client.product_connection import (
    ProductPackage,
    open_engine,
    open_over,
)
from goodfetch_collie_client.secrets import sync_secret_resolver

from goodfetch_foxhound._handler_server import (
    declared_foxhound_handlers as _declared_foxhound_handlers,
)
from goodfetch_foxhound._handler_server import (
    merge_declared_handlers as _merge_declared_handlers,
)
from goodfetch_foxhound._handler_server import (
    merge_served_handlers as _merge_served_handlers,
)
from goodfetch_foxhound._handler_server import (
    serve_async_foxhound_handlers as _serve_async_foxhound_handlers,
)
from goodfetch_foxhound._handler_server import (
    serve_sync_foxhound_handlers as _serve_sync_foxhound_handlers,
)
from goodfetch_foxhound._internal import FoxhoundInternals, register_foxhound
from goodfetch_foxhound._run_inputs import capture_caller_site
from goodfetch_foxhound.batch import (
    AsyncBatchRun,
    AsyncBatchView,
    BatchRun,
    BatchView,
)
from goodfetch_foxhound.batch import (
    async_start_batch as _async_start_batch,
)
from goodfetch_foxhound.crawl_run import CrawlRuns
from goodfetch_foxhound.crawl_run_view import AsyncCrawlRunView, CrawlRunView
from goodfetch_foxhound.generated.connection import (
    FOXHOUND_ENGINE_PATH_VARIABLE,
    FOXHOUND_EXECUTABLE,
)
from goodfetch_foxhound.generated.errors import (
    ERROR_CLASSES as FOXHOUND_ERROR_CLASSES,
)
from goodfetch_foxhound.generated.operations import (
    DEPRECATED_OPERATIONS as FOXHOUND_DEPRECATED_OPERATIONS,
)
from goodfetch_foxhound.generated.operations import (
    EXPERIMENTAL_OPERATIONS as FOXHOUND_EXPERIMENTAL_OPERATIONS,
)
from goodfetch_foxhound.generated.operations import (
    OPERATION_CLASSES as FOXHOUND_OPERATION_CLASSES,
)
from goodfetch_foxhound.generated.operations import AsyncFoxhoundOperations
from goodfetch_foxhound.map import async_map as _async_map
from goodfetch_foxhound.read import async_read as _async_read

if TYPE_CHECKING:
    import os
    from collections.abc import Awaitable, Callable, Generator, Iterable, Mapping
    from datetime import timedelta

    from anyio.abc import ByteStream
    from goodfetch_collie_client.engine_choice import EngineChoice
    from goodfetch_collie_client.generated.models import (
        FormatsRequest,
        PageField,
        Recording,
    )
    from goodfetch_collie_client.generated.plugins import (
        AsyncSdkHandlerOptions,
        SdkHandlerOptions,
    )
    from goodfetch_collie_client.limits import Limits
    from goodfetch_collie_client.secrets import AsyncSecretResolver, SecretResolver

    from goodfetch_foxhound.crawl import AsyncCrawl, Crawl
    from goodfetch_foxhound.crawl_run import AsyncCrawlRun, CodeFreeCrawl, CrawlRun
    from goodfetch_foxhound.generated.models import (
        BatchInput,
        CrawlExtraction,
        CrawlMapResult,
        CrawlReadResult,
        MapLimits,
        MapPriority,
        MapSources,
        RequestSeed,
        RunCompareQualityParams,
        RunCompareQualityResult,
        SitemapSeed,
        SyndicationSeed,
    )
    from goodfetch_foxhound.generated.settings import CrawlSettings, FoxhoundSettings
    from goodfetch_foxhound.handlers import (
        AsyncFetchBackendHandler,
        AsyncSinkHandler,
        FetchBackendHandler,
        SinkHandler,
    )

__all__ = [
    "AsyncFoxhound",
    "Connecting",
    "Foxhound",
    "async_connect_over",
    "connect_over",
]

_FOXHOUND = ProductPackage(
    needs="foxhound",
    name="Foxhound",
    package="goodfetch-foxhound",
    executable=FOXHOUND_EXECUTABLE,
    engine_path_variable=FOXHOUND_ENGINE_PATH_VARIABLE,
    error_classes={**COLLIE_ERROR_CLASSES, **FOXHOUND_ERROR_CLASSES},
    bin_folder=Path(__file__).parent / "bin",
    operation_classes={**COLLIE_OPERATION_CLASSES, **FOXHOUND_OPERATION_CLASSES},
)
"""What makes this package Foxhound's.

The Product its `hello` names, its executable and the one variable it reads:
Collie's variable is another Product's and is never read here.
"""


def product_package() -> ProductPackage:
    """Returns Foxhound's internal `ProductPackage` for worker processes."""
    return _FOXHOUND


async def _async_compare_quality(
    connection: ClientConnection,
    params: RunCompareQualityParams,
) -> RunCompareQualityResult:
    connection.ensure_owner("run.compare_quality")
    operations = AsyncFoxhoundOperations(connection)
    return await operations.run_compare_quality(params)


class AsyncFoxhound(AsyncConnection):
    """A Connection to a Foxhound engine: the entry point of the async API.

    Each one is independent, and many may be open in one process. Opened by
    `connect()`, never constructed directly; `async with` closes it. A
    helper typed for `AsyncConnection` takes it as it takes an `AsyncCollie`.
    """

    def __init__(
        self,
        connection: ClientConnection,
        *,
        fetch_backends: Mapping[str, AsyncFetchBackendHandler] | None = None,
        sinks: Mapping[str, AsyncSinkHandler] | None = None,
    ) -> None:
        """Wraps an open Connection, and serves its crawls' handlers.

        `fetch_backends` and `sinks` are the program's own, each by name,
        which `connect()` registered (ADR 0104).
        """
        super().__init__(connection)
        self._crawls = CrawlRuns(connection)
        self._fetch_backends = dict(fetch_backends or {})
        self._sinks = dict(sinks or {})
        register_foxhound(
            self, FoxhoundInternals(connection=connection, crawls=self._crawls)
        )

        async def _open_model_crawl_run(run_id: str) -> AsyncCrawlRunView:
            connection.ensure_owner("open_crawl_run")
            connection.ensure_open("open_crawl_run")
            return AsyncCrawlRunView(connection, run_id, acting_for_model=True)

        register_async_model_crawl_run_opener(self, _open_model_crawl_run)

    @staticmethod
    def connect(
        *,
        env: Mapping[str, str] | None = None,
        engine: EngineChoice = "auto",
        limits: Limits | None = None,
        timeout: timedelta | NotGiven | None = not_given,
        max_listener_queue: int = MAX_LISTENER_QUEUE,
        settings: FoxhoundSettings | None = None,
        project: str | os.PathLike[str] | NotGiven | None = not_given,
        fetch_backends: Mapping[str, AsyncFetchBackendHandler] | None = None,
        sinks: Mapping[str, AsyncSinkHandler] | None = None,
        resolve_secret: AsyncSecretResolver | None = None,
        **sdk_handlers: Unpack[AsyncSdkHandlerOptions],
    ) -> Connecting:
        """Reaches Foxhound's engine and finishes `hello`, naming Foxhound.

        Await it, or open it with `async with`, which closes it. It takes
        `AsyncCollie.connect()`'s arguments (`resolve_secret` and Plugin-kind
        SDK handlers included) and raises as it does, reading
        `GOODFETCH_FOXHOUND_ENGINE_PATH` where Collie reads its own variable
        and starting the executable `goodfetch-foxhound`'s platform wheel
        holds. A Collie engine, which lacks Foxhound, refuses `hello` with
        `not_in_product`, raised here as `NotInProductError` before any
        other call: its details name the Product needed, the engine's
        Product and version and the install command of the channel this
        Client came from, which its `fix` names. `settings` are the
        Connection's own, Collie's and Foxhound's, sent in `hello`, which
        every Run it starts inherits (ADR 0083), and `project` the project
        file read, as `AsyncCollie.connect()` reads it. A key the engine
        reads only from its configuration, such as `storage.low_free`, is no
        key of `settings`, and the engine refuses it with
        `setting_not_applicable`, whose `fix` names the files that set it.
        `fetch_backends` and `sinks` register the program's own Fetch
        backends and Sinks, coroutine functions, each under the name
        settings choose it by (ADR 0104). Importing the package or
        connecting installs no signal handler (ADR 0078).
        """
        serve_handlers = _merge_served_handlers(
            serve_async_handlers(sdk_handlers, error_classes=_FOXHOUND.error_classes),
            _serve_async_foxhound_handlers(fetch_backends, sinks),
        )
        return Connecting(
            functools.partial(
                open_engine,
                _FOXHOUND,
                env=env,
                engine=engine,
                limits=limits,
                connect_timeout=timeout,
                max_listener_queue=max_listener_queue,
                settings=settings,
                project=project,
                handlers=_merge_declared_handlers(
                    declared_handlers(sdk_handlers),
                    _declared_foxhound_handlers(fetch_backends, sinks),
                ),
                serve_handlers=serve_handlers,
                resolve_secret=resolve_secret,
            ),
            fetch_backends=fetch_backends,
            sinks=sinks,
        )

    @overload
    async def start_crawl(
        self,
        crawl: AsyncCrawl,
        *,
        seeds: Iterable[RequestSeed | SitemapSeed | SyndicationSeed],
        run_id: str | None = None,
        checkpoint: str | os.PathLike[str] | None = None,
        tags: Iterable[str] | None = None,
        limits: Limits | None = None,
        timeout: timedelta | NotGiven | None = not_given,
        settings: CrawlSettings | None = None,
        recording: Recording | None = None,
        workers: int = 1,
        resend: bool = True,
        dispatch_timeout: timedelta | None = None,
        on_dispatch: Callable[[], None] | None = None,
    ) -> AsyncCrawlRun: ...
    @overload
    async def start_crawl(
        self,
        crawl: CodeFreeCrawl,
        *,
        seeds: Iterable[RequestSeed | SitemapSeed | SyndicationSeed],
        run_id: str | None = None,
        checkpoint: str | os.PathLike[str] | None = None,
        tags: Iterable[str] | None = None,
        limits: Limits | None = None,
        timeout: timedelta | NotGiven | None = not_given,
        settings: CrawlSettings | None = None,
        recording: Recording | None = None,
        detached: bool = False,
        resend: bool = True,
        dispatch_timeout: timedelta | None = None,
        on_dispatch: Callable[[], None] | None = None,
    ) -> AsyncCrawlRun: ...
    async def start_crawl(
        self,
        crawl: AsyncCrawl | CodeFreeCrawl,
        *,
        seeds: Iterable[RequestSeed | SitemapSeed | SyndicationSeed],
        run_id: str | None = None,
        checkpoint: str | os.PathLike[str] | None = None,
        tags: Iterable[str] | None = None,
        limits: Limits | None = None,
        timeout: timedelta | NotGiven | None = not_given,
        settings: CrawlSettings | None = None,
        recording: Recording | None = None,
        detached: bool = False,
        workers: int = 1,
        resend: bool = True,
        dispatch_timeout: timedelta | None = None,
        on_dispatch: Callable[[], None] | None = None,
    ) -> AsyncCrawlRun:
        """Starts `crawl` from `seeds`, at least one, and serves its handlers.

        Starts a crawl from its seeds, and answers once its Run is started.
        The engine then leases each work item to the program's handler as a
        `crawl_request.handle` request, and the crawl's Run finishes once
        every work item is done, or, with `crawl.keep_alive`, once
        `run.finish` lets it and every work item is done. A Run ID works as
        `run.start`'s.

        With nothing set, a crawl obeys `robots.txt`, keeps one request in
        flight per domain (`politeness.domain.concurrency: 1`) and waits at
        least one second between starts (`politeness.domain.delay: 1000`);
        pressing harder is set explicitly and recorded in the Run report's
        `weakened` and a warning (ADR 0086).

        In a service, close the Run on `SIGINT` and `SIGTERM`: the SDK
        installs no signal handler, and a signal that ends the process at
        once leaves in-flight attempts counted as `handler_lost` against
        `crawl.retry.max` on resume, whereas `close()` returns them
        uncounted (ADRs 0078, 0093).

        Args:
            crawl: The crawl to run, or a code-free crawl declaration or
                extraction.
            seeds: Initial requests or sitemap seeds, at least one.
            run_id: Names the Run for good: a start with an existing Run ID
                resumes the Run if it was interrupted, or returns it as it
                ended (`started_as` says which); the engine generates one
                when it is left out (ADR 0102).
            checkpoint: A Checkpoint path on the engine's machine to resume
                from while declaring this crawl's Hooks in code again
                (ADRs 0002 and 0104). Requires `run_id`.
            tags: Opaque Run tags (at most 16, each at most 64 characters).
            limits: The Run's own Limits (ADR 0080).
            timeout: How long the Run may last, overriding `timeout.run` for
                this Run; `None` for no timeout (ADR 0080).
            settings: The Run's own settings, Collie's and Foxhound's.
            recording: The Response recording the crawl replays or records (ADR 0105).
            detached: On a Daemon, lets a code-free crawl outlive its program.
            workers: Total handler processes serving the crawl (default 1, ADR 0024).
            resend: When False, suppresses automatic transport resend on
                reconnect (ADR 0081).
            dispatch_timeout: Optional client-side wait/dispatch timeout for
                `crawl.start`.
            on_dispatch: Invoked once `crawl.start` is written to the wire.

        Each work item goes to the handler of its Label, as a task beside
        this Connection's (ADR 0093). A seed is a `seed` request, or a
        `sitemap` seed of a sitemap's entries. Before anything is sent, a
        Label without a handler fails with `label_unhandled`, and a seed, or
        a sitemap seed's rule, whose Label's name `crawl` does not declare
        with `label_unknown`, since a seed carries its Label's name only.
        `limits` are the Run's own (ADR 0080), Foxhound's Paid fetches
        included, and `settings` are the Run's own, Collie's and Foxhound's,
        such as `{"crawl": {"handler": {"concurrency": 4}}}` (ADRs 0083 and
        0093).

        A code-free crawl, one with no handler in the program, starts from a
        reviewed `CrawlDeclaration`, whose Labels follow links and extract
        Records into its Datasets, or from a code-free `CrawlExtraction`
        (ADR 0093); each seed names its Label by name, and the program reads
        a declared Dataset by its name. With `detached`, on a Daemon, its
        Run outlives the program that started it (ADR 0102), and an engine
        that is no Daemon refuses it with `detach_unsupported`; a crawl the
        program serves takes no `detached`, since it waits on its handlers.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_entry(
            "crawl.start",
            FOXHOUND_EXPERIMENTAL_OPERATIONS,
            FOXHOUND_DEPRECATED_OPERATIONS,
        )
        return await self._crawls.start(
            crawl,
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

    async def read(
        self,
        url: str,
        *,
        formats: FormatsRequest | None = None,
        fields: Mapping[str, PageField] | None = None,
        run_id: str | None = None,
        tags: Iterable[str] | None = None,
        limits: Limits | None = None,
        timeout: timedelta | NotGiven | None = not_given,
        settings: CrawlSettings | None = None,
        recording: Recording | None = None,
    ) -> CrawlReadResult:
        """Reads one URL directly (`crawl.read`, spec #4753, #4816).

        Reads one URL directly as a single-seed code-free crawl without
        following links, committing its Record to the Run's `pages` Dataset
        and answering its metadata, requested formats, extracted fields and
        outcome in one round trip. Refuses `dataset.records: false`, reserved
        `#`-prefixed top-level fields and invalid XPath expressions before
        visiting the URL.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        return await _async_read(
            self._connection,
            url,
            formats=formats,
            fields=fields,
            run_id=run_id,
            tags=tags,
            limits=limits,
            timeout=timeout,
            settings=settings,
            recording=recording,
        )

    async def map(
        self,
        url: str,
        *,
        sources: MapSources | None = None,
        map_limits: MapLimits | None = None,
        priority: MapPriority | None = None,
        after: str | None = None,
        limit: int | None = None,
        max_bytes: int | None = None,
        timeout: timedelta | NotGiven | None = not_given,
        settings: CrawlSettings | None = None,
    ) -> CrawlMapResult:
        """Maps allowed sitemaps and seed HTML without visiting candidates.

        Maps allowed sitemaps and seed HTML without visiting candidates,
        returning classified candidates, source statuses, and bounded omissions.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        return await _async_map(
            self._connection,
            url,
            sources=sources,
            map_limits=map_limits,
            priority=priority,
            after=after,
            limit=limit,
            max_bytes=max_bytes,
            timeout=timeout,
            settings=settings,
        )

    async def open_crawl_run(self, run_id: str) -> AsyncCrawlRunView:
        """Opens a read-only view of a crawl Run by its ID, with no round trip.

        Takes no writer lock and never resumes the Run; closing it frees only
        the view (ADRs 0102 and 0103).

        Raises:
            ClosedError: The Connection is closed.
        """
        self._connection.ensure_owner("open_crawl_run")
        self._connection.ensure_open("open_crawl_run")
        return AsyncCrawlRunView(self._connection, run_id)

    async def start_batch(
        self,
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
        """Starts an indexed batch Run (`batch.start`, spec #4753, #4819, #4820).

        Starts an indexed batch Run with an immutable input position per input,
        returning outcomes in delivery order or pinned position-ordered
        snapshots.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        return await _async_start_batch(
            self._connection,
            inputs,
            run_id=run_id,
            checkpoint=checkpoint,
            tags=tags,
            extraction=extraction,
            limits=limits,
            timeout=timeout,
            settings=settings,
            recording=recording,
            detached=detached,
        )

    async def open_batch(self, run_id: str) -> AsyncBatchView:
        """Opens a read-only view of an indexed batch Run by its ID.

        Takes no round trip and no writer lock; reads committed deliveries and
        pinned snapshots without starting or resuming execution (ADR 0103).

        Raises:
            ClosedError: The Connection is closed.
        """
        self._connection.ensure_owner("open_batch")
        self._connection.ensure_open("open_batch")
        return AsyncBatchView(self._connection, run_id)

    async def compare_quality(
        self,
        params: RunCompareQualityParams,
    ) -> RunCompareQualityResult:
        """Compares crawl field coverage, volume, and errors across history.

        Compares field presence coverage, Record volume, blocked responses,
        unavailable responses, and page failures across a bounded history
        window of crawl Runs.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        return await _async_compare_quality(self._connection, params)


class Connecting:
    """An `AsyncFoxhound` being opened: await it, or open it with `async with`."""

    def __init__(
        self,
        opening: Callable[[], Awaitable[ClientConnection]],
        *,
        fetch_backends: Mapping[str, AsyncFetchBackendHandler] | None = None,
        sinks: Mapping[str, AsyncSinkHandler] | None = None,
    ) -> None:
        """Takes what opens the Connection, run once it is awaited or entered.

        `fetch_backends` and `sinks` are the handlers the Connection registers.
        """

        async def connect() -> AsyncFoxhound:
            return AsyncFoxhound(
                await opening(), fetch_backends=fetch_backends, sinks=sinks
            )

        self._opening = Opening(connect)

    def __await__(self) -> Generator[object, None, AsyncFoxhound]:
        """Opens the Connection."""
        return self._opening.__await__()

    async def __aenter__(self) -> AsyncFoxhound:
        """Opens the Connection for an `async with` block."""
        return await self._opening.enter()

    async def __aexit__(self, *_: object) -> None:
        """Closes the Connection the block opened."""
        await self._opening.close()


class Foxhound(Connection):
    """A Connection to a Foxhound engine: the entry point of the sync API.

    It runs on a private daemon thread of its own, never on the caller's
    event loop, as the sync `Collie` does, and any number of threads may
    share it and its Runs (ADR 0081). Opened by `connect()`, never
    constructed directly; `with` closes it. A helper typed for `Connection`
    takes it as it takes a `Collie`.
    """

    def __init__(
        self,
        loop: PrivateLoop,
        connection: ClientConnection,
        *,
        fetch_backends: Mapping[str, FetchBackendHandler] | None = None,
        sinks: Mapping[str, SinkHandler] | None = None,
    ) -> None:
        """Takes the private loop and the open Connection it drives there.

        `fetch_backends` and `sinks` are the program's own, each by name,
        which `connect()` registered (ADR 0104).
        """
        super().__init__(loop, connection)
        self._crawls = CrawlRuns(connection)
        register_foxhound(
            self,
            FoxhoundInternals(connection=connection, crawls=self._crawls, loop=loop),
        )

        def _open_model_crawl_run(run_id: str) -> CrawlRunView:
            async def opening() -> AsyncCrawlRunView:
                connection.ensure_open("open_crawl_run")
                return AsyncCrawlRunView(connection, run_id, acting_for_model=True)

            try:
                view = loop.call(opening)
            except LoopStopped:
                raise closed_error("open_crawl_run") from None
            return CrawlRunView(loop, view)

        register_sync_model_crawl_run_opener(self, _open_model_crawl_run)
        self._fetch_backends = dict(fetch_backends or {})
        self._sinks = dict(sinks or {})

    @staticmethod
    def connect(
        *,
        env: Mapping[str, str] | None = None,
        engine: EngineChoice = "auto",
        limits: Limits | None = None,
        timeout: timedelta | NotGiven | None = not_given,
        max_listener_queue: int = MAX_LISTENER_QUEUE,
        settings: FoxhoundSettings | None = None,
        project: str | os.PathLike[str] | NotGiven | None = not_given,
        fetch_backends: Mapping[str, FetchBackendHandler] | None = None,
        sinks: Mapping[str, SinkHandler] | None = None,
        resolve_secret: SecretResolver | None = None,
        **sdk_handlers: Unpack[SdkHandlerOptions],
    ) -> Foxhound:
        """Reaches Foxhound's engine and finishes `hello`, naming Foxhound.

        Open it with `with`, which closes it. It takes and raises what
        `AsyncFoxhound.connect()` does, `not_in_product` from a Collie
        engine included, leaving neither Attached engine nor thread behind;
        its `fetch_backends`, `sinks`, `resolve_secret` and Plugin-kind SDK
        handlers are plain functions.
        """
        serve_handlers = _merge_served_handlers(
            serve_sync_handlers(sdk_handlers, error_classes=_FOXHOUND.error_classes),
            _serve_sync_foxhound_handlers(fetch_backends, sinks),
        )
        return _open_sync(
            functools.partial(
                open_engine,
                _FOXHOUND,
                env=env,
                engine=engine,
                limits=limits,
                connect_timeout=timeout,
                max_listener_queue=max_listener_queue,
                settings=settings,
                project=project,
                handlers=_merge_declared_handlers(
                    declared_handlers(sdk_handlers),
                    _declared_foxhound_handlers(fetch_backends, sinks),
                ),
                serve_handlers=serve_handlers,
                resolve_secret=(
                    None
                    if resolve_secret is None
                    else sync_secret_resolver(resolve_secret)
                ),
            ),
            fetch_backends=fetch_backends,
            sinks=sinks,
        )

    @overload
    def start_crawl(
        self,
        crawl: Crawl,
        *,
        seeds: Iterable[RequestSeed | SitemapSeed | SyndicationSeed],
        run_id: str | None = None,
        checkpoint: str | os.PathLike[str] | None = None,
        tags: Iterable[str] | None = None,
        limits: Limits | None = None,
        timeout: timedelta | NotGiven | None = not_given,
        settings: CrawlSettings | None = None,
        recording: Recording | None = None,
        workers: int = 1,
        resend: bool = True,
        dispatch_timeout: timedelta | None = None,
        on_dispatch: Callable[[], None] | None = None,
    ) -> CrawlRun: ...
    @overload
    def start_crawl(
        self,
        crawl: CodeFreeCrawl,
        *,
        seeds: Iterable[RequestSeed | SitemapSeed | SyndicationSeed],
        run_id: str | None = None,
        checkpoint: str | os.PathLike[str] | None = None,
        tags: Iterable[str] | None = None,
        limits: Limits | None = None,
        timeout: timedelta | NotGiven | None = not_given,
        settings: CrawlSettings | None = None,
        recording: Recording | None = None,
        detached: bool = False,
        resend: bool = True,
        dispatch_timeout: timedelta | None = None,
        on_dispatch: Callable[[], None] | None = None,
    ) -> CrawlRun: ...
    def start_crawl(
        self,
        crawl: Crawl | CodeFreeCrawl,
        *,
        seeds: Iterable[RequestSeed | SitemapSeed | SyndicationSeed],
        run_id: str | None = None,
        checkpoint: str | os.PathLike[str] | None = None,
        tags: Iterable[str] | None = None,
        limits: Limits | None = None,
        timeout: timedelta | NotGiven | None = not_given,
        settings: CrawlSettings | None = None,
        recording: Recording | None = None,
        detached: bool = False,
        workers: int = 1,
        resend: bool = True,
        dispatch_timeout: timedelta | None = None,
        on_dispatch: Callable[[], None] | None = None,
    ) -> CrawlRun:
        """Starts `crawl` from `seeds`, at least one, and serves its handlers.

        Starts a crawl from its seeds, and answers once its Run is started.
        The engine then leases each work item to the program's handler as a
        `crawl_request.handle` request, and the crawl's Run finishes once
        every work item is done, or, with `crawl.keep_alive`, once
        `run.finish` lets it and every work item is done. A Run ID works as
        `run.start`'s.

        With nothing set, a crawl obeys `robots.txt`, keeps one request in
        flight per domain (`politeness.domain.concurrency: 1`) and waits at
        least one second between starts (`politeness.domain.delay: 1000`);
        pressing harder is set explicitly and recorded in the Run report's
        `weakened` and a warning (ADR 0086).

        In a service, close the Run on `SIGINT` and `SIGTERM`: the SDK
        installs no signal handler, and a signal that ends the process at
        once leaves in-flight attempts counted as `handler_lost` against
        `crawl.retry.max` on resume, whereas `close()` returns them
        uncounted (ADRs 0078, 0093).

        Args:
            crawl: The crawl to run, or a code-free crawl declaration or
                extraction.
            seeds: Initial requests or sitemap seeds, at least one.
            run_id: Names the Run for good: a start with an existing Run ID
                resumes the Run if it was interrupted, or returns it as it
                ended (`started_as` says which); the engine generates one
                when it is left out (ADR 0102).
            checkpoint: A Checkpoint path on the engine's machine to resume
                from while declaring this crawl's Hooks in code again
                (ADRs 0002 and 0104). Requires `run_id`.
            tags: Opaque Run tags (at most 16, each at most 64 characters).
            limits: The Run's own Limits (ADR 0080).
            timeout: How long the Run may last, overriding `timeout.run` for
                this Run; `None` for no timeout (ADR 0080).
            settings: The Run's own settings, Collie's and Foxhound's.
            recording: The Response recording the crawl replays or records (ADR 0105).
            detached: On a Daemon, lets a code-free crawl outlive its program.
            workers: Total handler processes serving the crawl (default 1, ADR 0024).
            resend: When False, suppresses automatic transport resend on
                reconnect (ADR 0081).
            dispatch_timeout: Optional client-side wait/dispatch timeout for
                `crawl.start`.
            on_dispatch: Invoked once `crawl.start` is written to the wire.

        As `AsyncFoxhound.start_crawl`, except that each work item's handler,
        a plain function, runs on the Connection's thread pool, so a handler
        that blocks holds no other handler back. Closing the Run cancels the
        call each handler has in flight, which raises `closed`, and waits
        for every handler to return (ADR 0093).

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_entry(
            "crawl.start",
            FOXHOUND_EXPERIMENTAL_OPERATIONS,
            FOXHOUND_DEPRECATED_OPERATIONS,
        )
        starting = functools.partial(
            self._crawls.start_threaded,
            self._loop,
            crawl,
            seeds=list(seeds),
            run_id=run_id,
            checkpoint=checkpoint,
            tags=None if tags is None else list(tags),
            limits=limits,
            timeout=timeout,
            settings=settings,
            recording=recording,
            detached=detached,
            workers=workers,
            resend=resend,
            dispatch_timeout=dispatch_timeout,
            on_dispatch=on_dispatch,
            caller_site=None if settings is None else capture_caller_site(),
        )
        try:
            return self._loop.call(starting)
        except LoopStopped:
            raise closed_error("crawl.start") from None

    def read(
        self,
        url: str,
        *,
        formats: FormatsRequest | None = None,
        fields: Mapping[str, PageField] | None = None,
        run_id: str | None = None,
        tags: Iterable[str] | None = None,
        limits: Limits | None = None,
        timeout: timedelta | NotGiven | None = not_given,
        settings: CrawlSettings | None = None,
        recording: Recording | None = None,
    ) -> CrawlReadResult:
        """Reads one URL directly (`crawl.read`, spec #4753, #4816).

        Reads one URL directly as a single-seed code-free crawl without
        following links, committing its Record to the Run's `pages` Dataset
        and answering its metadata, requested formats, extracted fields and
        outcome in one round trip. Refuses `dataset.records: false`, reserved
        `#`-prefixed top-level fields and invalid XPath expressions before
        visiting the URL.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        reading = functools.partial(
            _async_read,
            self._connection,
            url,
            formats=formats,
            fields=None if fields is None else dict(fields),
            run_id=run_id,
            tags=None if tags is None else list(tags),
            limits=limits,
            timeout=timeout,
            settings=settings,
            recording=recording,
            caller_site=None if settings is None else capture_caller_site(),
        )
        try:
            return self._loop.call(reading)
        except LoopStopped:
            raise closed_error("crawl.read") from None

    def map(
        self,
        url: str,
        *,
        sources: MapSources | None = None,
        map_limits: MapLimits | None = None,
        priority: MapPriority | None = None,
        after: str | None = None,
        limit: int | None = None,
        max_bytes: int | None = None,
        timeout: timedelta | NotGiven | None = not_given,
        settings: CrawlSettings | None = None,
    ) -> CrawlMapResult:
        """Maps allowed sitemaps and seed HTML without visiting candidates.

        Maps allowed sitemaps and seed HTML without visiting candidates,
        returning classified candidates, source statuses, and bounded omissions.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        mapping = functools.partial(
            _async_map,
            self._connection,
            url,
            sources=sources,
            map_limits=map_limits,
            priority=priority,
            after=after,
            limit=limit,
            max_bytes=max_bytes,
            timeout=timeout,
            settings=settings,
        )
        try:
            return self._loop.call(mapping)
        except LoopStopped:
            raise closed_error("crawl.map") from None

    def open_crawl_run(self, run_id: str) -> CrawlRunView:
        """Opens a read-only view of a crawl Run by its ID, with no round trip.

        Takes no writer lock and never resumes the Run; closing it frees only
        the view (ADRs 0102 and 0103).
        """

        async def opening() -> AsyncCrawlRunView:
            self._connection.ensure_open("open_crawl_run")
            return AsyncCrawlRunView(self._connection, run_id)

        try:
            view = self._loop.call(opening)
        except LoopStopped:
            raise closed_error("open_crawl_run") from None
        return CrawlRunView(self._loop, view)

    def start_batch(
        self,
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
    ) -> BatchRun:
        """Starts an indexed batch Run (`batch.start`, spec #4753, #4819, #4820).

        Starts an indexed batch Run with an immutable input position per input,
        returning outcomes in delivery order or pinned position-ordered
        snapshots.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        starting = functools.partial(
            _async_start_batch,
            self._connection,
            list(inputs),
            run_id=run_id,
            checkpoint=checkpoint,
            tags=None if tags is None else list(tags),
            extraction=extraction,
            limits=limits,
            timeout=timeout,
            settings=settings,
            recording=recording,
            detached=detached,
            caller_site=None if settings is None else capture_caller_site(),
        )
        try:
            run = self._loop.call(starting)
        except LoopStopped:
            raise closed_error("batch.start") from None
        return BatchRun(self._loop, run)

    def compare_quality(
        self,
        params: RunCompareQualityParams,
    ) -> RunCompareQualityResult:
        """Compares crawl field coverage, volume, and errors across history.

        Compares field presence coverage, Record volume, blocked responses,
        unavailable responses, and page failures across a bounded history
        window of crawl Runs.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        comparing = functools.partial(_async_compare_quality, self._connection, params)
        try:
            return self._loop.call(comparing)
        except LoopStopped:
            raise closed_error("run.compare_quality") from None

    def open_batch(self, run_id: str) -> BatchView:
        """Opens a read-only view of an indexed batch Run by its ID.

        Takes no round trip and no writer lock; reads committed deliveries and
        pinned snapshots without starting or resuming execution (ADR 0103).
        """

        async def opening() -> AsyncBatchView:
            self._connection.ensure_open("open_batch")
            return AsyncBatchView(self._connection, run_id)

        try:
            view = self._loop.call(opening)
        except LoopStopped:
            raise closed_error("open_batch") from None
        return BatchView(self._loop, view)


def async_connect_over(
    transport: ByteStream,
    *,
    max_listener_queue: int = MAX_LISTENER_QUEUE,
    settings: FoxhoundSettings | None = None,
    fetch_backends: Mapping[str, AsyncFetchBackendHandler] | None = None,
    sinks: Mapping[str, AsyncSinkHandler] | None = None,
    resolve_secret: AsyncSecretResolver | None = None,
    **sdk_handlers: Unpack[AsyncSdkHandlerOptions],
) -> Connecting:
    """Opens an `AsyncFoxhound` over `transport`, with no process behind it.

    `max_listener_queue`, `settings`, `fetch_backends`, `sinks`,
    `resolve_secret` and the Plugin-kind SDK handlers are `connect()`'s.
    """
    serve_handlers = _merge_served_handlers(
        serve_async_handlers(sdk_handlers, error_classes=_FOXHOUND.error_classes),
        _serve_async_foxhound_handlers(fetch_backends, sinks),
    )
    return Connecting(
        functools.partial(
            open_over,
            _FOXHOUND,
            transport,
            max_listener_queue=max_listener_queue,
            settings=settings,
            handlers=_merge_declared_handlers(
                declared_handlers(sdk_handlers),
                _declared_foxhound_handlers(fetch_backends, sinks),
            ),
            serve_handlers=serve_handlers,
            resolve_secret=resolve_secret,
        ),
        fetch_backends=fetch_backends,
        sinks=sinks,
    )


def connect_over(
    transport: ByteStream,
    *,
    max_listener_queue: int = MAX_LISTENER_QUEUE,
    settings: FoxhoundSettings | None = None,
    fetch_backends: Mapping[str, FetchBackendHandler] | None = None,
    sinks: Mapping[str, SinkHandler] | None = None,
    resolve_secret: SecretResolver | None = None,
    **sdk_handlers: Unpack[SdkHandlerOptions],
) -> Foxhound:
    """Opens a sync `Foxhound` over `transport`, with no process behind it.

    Its private loop drives `transport`, so a transport bound to another
    event loop does not fit. `max_listener_queue`, `settings`,
    `fetch_backends`, `sinks`, `resolve_secret` and the Plugin-kind SDK
    handlers are `connect()`'s.
    """
    serve_handlers = _merge_served_handlers(
        serve_sync_handlers(sdk_handlers, error_classes=_FOXHOUND.error_classes),
        _serve_sync_foxhound_handlers(fetch_backends, sinks),
    )
    return _open_sync(
        functools.partial(
            open_over,
            _FOXHOUND,
            transport,
            max_listener_queue=max_listener_queue,
            settings=settings,
            handlers=_merge_declared_handlers(
                declared_handlers(sdk_handlers),
                _declared_foxhound_handlers(fetch_backends, sinks),
            ),
            serve_handlers=serve_handlers,
            resolve_secret=(
                None if resolve_secret is None else sync_secret_resolver(resolve_secret)
            ),
        ),
        fetch_backends=fetch_backends,
        sinks=sinks,
    )


def _open_sync(
    opening: Callable[[], Awaitable[ClientConnection]],
    *,
    fetch_backends: Mapping[str, FetchBackendHandler] | None = None,
    sinks: Mapping[str, SinkHandler] | None = None,
) -> Foxhound:
    """Opens a Connection on a private loop, stopped again when the opening fails."""
    return open_sync(
        opening, functools.partial(Foxhound, fetch_backends=fetch_backends, sinks=sinks)
    )

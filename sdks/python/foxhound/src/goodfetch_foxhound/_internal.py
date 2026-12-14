"""Package-internal helpers for `goodfetch_foxhound` (never part of public API)."""

from __future__ import annotations

from dataclasses import dataclass
from typing import TYPE_CHECKING, Any, Protocol, TypeVar
from weakref import WeakKeyDictionary

if TYPE_CHECKING:
    from collections.abc import AsyncIterable, Awaitable, Callable, Iterable

    from goodfetch_collie_client.portal import PrivateLoop
    from goodfetch_collie_client.sequence import AsyncSequence

    from goodfetch_foxhound.crawl import (
        AsyncCrawl,
        Crawl,
        Dataset,
        DatasetRecord,
    )
    from goodfetch_foxhound.crawl_run import AsyncCrawlRun, CrawlRuns
    from goodfetch_foxhound.generated.models import (
        CrawlHookHandleParams,
        CrawlRequestHandleParams,
        Enqueued,
        RejectedRecord,
        RequestSeed,
        SeedAttempt,
        SitemapSeed,
        SyndicationSeed,
    )
    from goodfetch_foxhound.workers import WorkerPool

    R = TypeVar("R")


class EmptyReplayCapable(Protocol):
    """Underlying client connection supporting default empty replay in tests."""

    def enable_empty_replay_by_default(self) -> None:
        """Enables empty replay when no recording is configured."""
        ...


class CommittedRecordsFn(Protocol):
    """Unbound callback reading committed Dataset records for an attempt."""

    def __call__(
        self, run: AsyncCrawlRun, /, dataset: Dataset[R], after: int | None
    ) -> AsyncSequence[DatasetRecord[R]]:
        """Returns the committed records of `dataset` after `after`."""
        ...


class AddSeedFn(Protocol):
    """Unbound callback staging or adding a single seed on a crawl Run."""

    def __call__(
        self,
        run: AsyncCrawlRun,
        /,
        candidate: RequestSeed | SitemapSeed | SyndicationSeed,
        *,
        attempt: SeedAttempt | None,
    ) -> Awaitable[Enqueued]:
        """Adds `candidate` to the crawl Run."""
        ...


class AddSeedsFn(Protocol):
    """Unbound callback streaming seeds to a crawl Run."""

    def __call__(
        self,
        run: AsyncCrawlRun,
        /,
        seeds: Iterable[RequestSeed | SitemapSeed | SyndicationSeed]
        | AsyncIterable[RequestSeed | SitemapSeed | SyndicationSeed],
        *,
        attempt: SeedAttempt | None,
    ) -> AsyncSequence[Enqueued]:
        """Streams `seeds` to the crawl Run."""
        ...


class RejectedFn(Protocol):
    """Unbound callback reading rejected Dataset records on a crawl Run."""

    def __call__(
        self,
        run: AsyncCrawlRun,
        /,
        dataset: Dataset[Any],
        after: int | None,
        *,
        committed: bool,
    ) -> AsyncSequence[RejectedRecord]:
        """Reads rejected records for `dataset`."""
        ...


@dataclass(frozen=True, slots=True)
class FoxhoundInternals:
    """Package-internal state owned by `AsyncFoxhound` or `Foxhound`."""

    connection: EmptyReplayCapable
    crawls: CrawlRuns
    loop: PrivateLoop | None = None


@dataclass(frozen=True, slots=True)
class CrawlRunInternals:
    """Stateless package-internal bridge for `AsyncCrawlRun` collaborators.

    Stores unbound functions (taking `run` explicitly) rather than bound methods
    of `self` so entries in `_crawl_runs` never create strong reference cycles
    back to their weak keys.
    """

    crawl: AsyncCrawl | Crawl | None
    add_seed: AddSeedFn
    add_seeds: AddSeedsFn
    committed_records: CommittedRecordsFn
    rejected: RejectedFn
    set_workers: Callable[[AsyncCrawlRun, WorkerPool], None]
    handle: Callable[
        [AsyncCrawlRun, CrawlRequestHandleParams, Any], Awaitable[dict[str, object]]
    ]
    handle_hook: Callable[
        [AsyncCrawlRun, CrawlHookHandleParams, Any], Awaitable[dict[str, object]]
    ]


_foxhounds: WeakKeyDictionary[object, FoxhoundInternals] = WeakKeyDictionary()
_crawl_runs: WeakKeyDictionary[object, CrawlRunInternals] = WeakKeyDictionary()


def register_foxhound(owner: object, internals: FoxhoundInternals) -> None:
    """Associates a Foxhound wrapper instance with its package-internal state."""
    _foxhounds[owner] = internals


def foxhound_internals(owner: object) -> FoxhoundInternals:
    """Returns the package-internal state registered for `owner`."""
    return _foxhounds[owner]


def register_crawl_run(run: object, internals: CrawlRunInternals) -> None:
    """Associates an `AsyncCrawlRun` with its package-internal collaborator bridge."""
    _crawl_runs[run] = internals


def crawl_run_internals(run: object) -> CrawlRunInternals:
    """Returns the package-internal collaborator bridge registered for `run`."""
    return _crawl_runs[run]

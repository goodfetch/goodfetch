"""Multi-Run review and start for Foxhound crawl Runs (ADR 0081, #4832)."""

from __future__ import annotations

import copy
from dataclasses import dataclass, field, replace
from typing import TYPE_CHECKING, TypedDict

from goodfetch_collie_client.handle import NotGiven, not_given
from goodfetch_collie_client.markers import warn_deprecated_settings, warn_entry
from goodfetch_collie_client.selection import (
    BaseSelection,
    DispatchDecision,
    PlannedEntry,
    SelectionCancel,
    SelectionReviewSnapshot,
    StartRunOutcome,
    dispatch_async_selection,
    dispatch_sync_selection,
    empty_credentials,
    empty_effect_approvals,
    invalid_selection_params,
)

from goodfetch_foxhound._internal import foxhound_internals
from goodfetch_foxhound.crawl import AsyncCrawl, Crawl
from goodfetch_foxhound.generated.models import CrawlDeclaration, CrawlExtraction
from goodfetch_foxhound.generated.operations import (
    DEPRECATED_OPERATIONS as FOXHOUND_DEPRECATED_OPERATIONS,
)
from goodfetch_foxhound.generated.operations import (
    EXPERIMENTAL_OPERATIONS as FOXHOUND_EXPERIMENTAL_OPERATIONS,
)
from goodfetch_foxhound.generated.settings import (
    DEPRECATED_SETTINGS as FOXHOUND_DEPRECATED_SETTINGS,
)

if TYPE_CHECKING:
    import os
    from collections.abc import Awaitable, Callable, Iterable, Mapping
    from datetime import timedelta

    from goodfetch_collie_client.generated.models import Recording
    from goodfetch_collie_client.limits import Limits

    from goodfetch_foxhound.crawl_run import AsyncCrawlRun, CodeFreeCrawl, CrawlRun
    from goodfetch_foxhound.foxhound import AsyncFoxhound, Foxhound
    from goodfetch_foxhound.generated.models import (
        RequestSeed,
        SitemapSeed,
        SyndicationSeed,
    )
    from goodfetch_foxhound.generated.settings import CrawlSettings

__all__ = [
    "AsyncCrawlSelection",
    "CrawlSelection",
    "CrawlSelectionReview",
    "PlannedCrawl",
    "SelectedCrawlSpec",
    "StartCrawlOutcome",
    "StartCrawlSelectionOptions",
]


@dataclass(frozen=True, slots=True)
class SelectedCrawlSpec:
    """Isolated configuration for one independent crawl Run inside a selection."""

    crawl: AsyncCrawl | Crawl | CodeFreeCrawl
    seeds: tuple[RequestSeed | SitemapSeed | SyndicationSeed, ...]
    detached: bool = False
    checkpoint: str | os.PathLike[str] | None = None
    label: str | None = None
    tags: tuple[str, ...] | None = None
    limits: Limits | None = None
    timeout: timedelta | NotGiven | None = not_given
    settings: CrawlSettings | None = None
    recording: Recording | None = None
    workers: int = 1
    session_name: str | None = None
    credentials: Mapping[str, str] = field(default_factory=empty_credentials)
    effect_approvals: frozenset[str] = field(default_factory=empty_effect_approvals)

    @classmethod
    def create(
        cls,
        crawl: AsyncCrawl | Crawl | CodeFreeCrawl,
        seeds: Iterable[RequestSeed | SitemapSeed | SyndicationSeed],
        *,
        detached: bool = False,
        checkpoint: str | os.PathLike[str] | None = None,
        label: str | None = None,
        tags: Iterable[str] | None = None,
        limits: Limits | None = None,
        timeout: timedelta | NotGiven | None = not_given,
        settings: CrawlSettings | None = None,
        recording: Recording | None = None,
        workers: int = 1,
        session_name: str | None = None,
        credentials: Mapping[str, str] | None = None,
        effect_approvals: Iterable[str] | None = None,
    ) -> SelectedCrawlSpec:
        """Builds an isolated crawl entry for a crawl selection."""
        return cls(
            crawl=crawl,
            seeds=tuple(seeds),
            detached=detached,
            checkpoint=checkpoint,
            label=label,
            tags=None if tags is None else tuple(tags),
            limits=limits,
            timeout=timeout,
            settings=settings,
            recording=recording,
            workers=workers,
            session_name=session_name,
            credentials={} if credentials is None else dict(credentials),
            effect_approvals=frozenset()
            if effect_approvals is None
            else frozenset(effect_approvals),
        )

    def with_effect_approvals(self, approvals: frozenset[str]) -> SelectedCrawlSpec:
        """Returns a copy with replaced Effect approvals."""
        return replace(self, effect_approvals=approvals)

    def with_credentials(self, credentials: dict[str, str]) -> SelectedCrawlSpec:
        """Returns a copy with replaced isolated credentials."""
        return replace(self, credentials=credentials)

    def with_session_name(self, session_name: str | None) -> SelectedCrawlSpec:
        """Returns a copy with replaced isolated Session name."""
        return replace(self, session_name=session_name)


def _isolate_crawl_spec(spec: SelectedCrawlSpec) -> SelectedCrawlSpec:
    isolated_crawl = (
        copy.deepcopy(spec.crawl)
        if isinstance(spec.crawl, CrawlDeclaration | CrawlExtraction)
        else spec.crawl
    )
    return SelectedCrawlSpec(
        crawl=isolated_crawl,
        seeds=tuple(copy.deepcopy(seed) for seed in spec.seeds),
        detached=spec.detached,
        checkpoint=spec.checkpoint,
        label=spec.label,
        tags=None if spec.tags is None else tuple(spec.tags),
        limits=copy.deepcopy(spec.limits),
        timeout=spec.timeout,
        settings=copy.deepcopy(spec.settings),
        recording=copy.deepcopy(spec.recording),
        workers=spec.workers,
        session_name=spec.session_name,
        credentials=dict(spec.credentials),
        effect_approvals=frozenset(spec.effect_approvals),
    )


PlannedCrawl = PlannedEntry[SelectedCrawlSpec]
CrawlSelectionReview = SelectionReviewSnapshot[SelectedCrawlSpec]
StartCrawlOutcome = StartRunOutcome


@dataclass(frozen=True, slots=True)
class StartCrawlSelectionOptions:
    """Options governing dispatch of a reviewed crawl selection."""

    max_concurrency: int = 1
    cancel: SelectionCancel | None = None
    cancelled: Callable[[], bool] | None = None
    dispatch_timeout: timedelta | None = None
    authorize: (
        Callable[[PlannedCrawl], DispatchDecision | Awaitable[DispatchDecision]] | None
    ) = None


class _CommonCrawlStartKwargs(TypedDict):
    seeds: tuple[RequestSeed | SitemapSeed | SyndicationSeed, ...]
    run_id: str
    checkpoint: str | os.PathLike[str] | None
    tags: tuple[str, ...] | None
    limits: Limits | None
    timeout: timedelta | NotGiven | None
    settings: CrawlSettings | None
    recording: Recording | None
    resend: bool
    dispatch_timeout: timedelta | None
    on_dispatch: Callable[[], None]


def _start_call_spec(
    entry: PlannedCrawl,
    opts: StartCrawlSelectionOptions,
    on_dispatch: Callable[[], None],
) -> _CommonCrawlStartKwargs:
    spec = entry.spec
    return {
        "seeds": spec.seeds,
        "run_id": entry.run_id,
        "checkpoint": spec.checkpoint,
        "tags": spec.tags,
        "limits": spec.limits,
        "timeout": spec.timeout,
        "settings": spec.settings,
        "recording": spec.recording,
        "resend": False,
        "dispatch_timeout": opts.dispatch_timeout,
        "on_dispatch": on_dispatch,
    }


class AsyncCrawlSelection(BaseSelection[SelectedCrawlSpec]):
    """Async editable selection of independent Foxhound crawl Runs (ADR 0081)."""

    def __init__(self) -> None:
        """Creates an empty async crawl selection."""
        super().__init__(_isolate_crawl_spec)

    async def start(
        self,
        review: CrawlSelectionReview,
        foxhound: AsyncFoxhound,
        options: StartCrawlSelectionOptions | None = None,
    ) -> list[StartRunOutcome[AsyncCrawlRun]]:
        """Starts every selected crawl Run in `review` with `resend=False`."""
        self.verify_review(review)
        opts = StartCrawlSelectionOptions() if options is None else options

        async def send_one(
            entry: PlannedCrawl, on_dispatch: Callable[[], None]
        ) -> AsyncCrawlRun:
            spec = entry.spec
            common = _start_call_spec(entry, opts, on_dispatch)
            if isinstance(spec.crawl, CrawlDeclaration | CrawlExtraction):
                return await foxhound.start_crawl(
                    spec.crawl, detached=spec.detached, **common
                )
            if not isinstance(spec.crawl, AsyncCrawl):
                raise invalid_selection_params(
                    "selection.start",
                    "`AsyncCrawlSelection.start` requires an `AsyncCrawl`"
                    " or code-free crawl",
                    "Pass an `AsyncCrawl` or use `CrawlSelection` for a sync `Crawl`.",
                )
            return await foxhound.start_crawl(
                spec.crawl, workers=spec.workers, **common
            )

        return await dispatch_async_selection(
            review.planned,
            max_concurrency=opts.max_concurrency,
            cancel=opts.cancel,
            cancelled=opts.cancelled,
            authorize=opts.authorize,
            send=send_one,
        )


class CrawlSelection(BaseSelection[SelectedCrawlSpec]):
    """Sync editable selection of independent Foxhound crawl Runs (ADR 0081)."""

    def __init__(self) -> None:
        """Creates an empty sync crawl selection."""
        super().__init__(_isolate_crawl_spec)

    def start(
        self,
        review: CrawlSelectionReview,
        foxhound: Foxhound,
        options: StartCrawlSelectionOptions | None = None,
    ) -> list[StartRunOutcome[CrawlRun]]:
        """Starts every selected crawl Run in `review` with `resend=False`."""
        self.verify_review(review)
        opts = StartCrawlSelectionOptions() if options is None else options
        internals = foxhound_internals(foxhound)
        loop = internals.loop
        if loop is None:
            message = "invariant: sync Foxhound registers its PrivateLoop"
            raise RuntimeError(message)
        crawls = internals.crawls

        async def send_one(
            entry: PlannedCrawl, on_dispatch: Callable[[], None]
        ) -> CrawlRun:
            spec = entry.spec
            common = _start_call_spec(entry, opts, on_dispatch)
            if isinstance(spec.crawl, CrawlDeclaration | CrawlExtraction):
                warn_entry(
                    "crawl.start",
                    FOXHOUND_EXPERIMENTAL_OPERATIONS,
                    FOXHOUND_DEPRECATED_OPERATIONS,
                )
                warn_deprecated_settings(spec.settings, FOXHOUND_DEPRECATED_SETTINGS)
                return await crawls.start_threaded(
                    loop,
                    spec.crawl,
                    detached=spec.detached,
                    **common,
                )
            if not isinstance(spec.crawl, Crawl):
                raise invalid_selection_params(
                    "selection.start",
                    "`CrawlSelection.start` requires a sync `Crawl` or code-free crawl",
                    "Pass a sync `Crawl` or use `AsyncCrawlSelection`"
                    " for an `AsyncCrawl`.",
                )
            warn_entry(
                "crawl.start",
                FOXHOUND_EXPERIMENTAL_OPERATIONS,
                FOXHOUND_DEPRECATED_OPERATIONS,
            )
            warn_deprecated_settings(spec.settings, FOXHOUND_DEPRECATED_SETTINGS)
            return await crawls.start_threaded(
                loop,
                spec.crawl,
                detached=False,
                workers=spec.workers,
                **common,
            )

        return dispatch_sync_selection(
            loop,
            review.planned,
            max_concurrency=opts.max_concurrency,
            cancel=opts.cancel,
            cancelled=opts.cancelled,
            authorize=opts.authorize,
            send=send_one,
            sync_caller="CrawlSelection.start",
            async_caller="AsyncCrawlSelection",
            closed_operation="crawl.start",
        )

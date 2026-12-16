"""Foxhound AsyncCrawlSelection and CrawlSelection unit tests (#4832)."""

from __future__ import annotations

from typing import TYPE_CHECKING

import anyio
import pytest
from goodfetch_collie_client.generated.errors import CallCancelledError, ProgramError
from goodfetch_collie_client.generated.models import (
    Asked,
    FormatsRequest,
    MarkdownFormat,
)
from goodfetch_collie_client.selection import SelectionCancel, UnsentReason
from goodfetch_foxhound.generated.models import (
    CrawlExtraction,
    RequestSeed,
)
from goodfetch_foxhound.selection import (
    AsyncCrawlSelection,
    CrawlSelection,
    SelectedCrawlSpec,
    StartCrawlSelectionOptions,
)

if TYPE_CHECKING:
    from goodfetch_collie_client.selection import StartRunOutcome
    from goodfetch_foxhound.crawl_run import AsyncCrawlRun


@pytest.mark.anyio
async def test_async_crawl_selection_review_stale_and_detached_resend_false() -> None:
    """AsyncCrawlSelection enforces revision freshness, detached, and resend=False."""
    calls: list[dict[str, object]] = []

    class _FakeFoxhound:
        async def start_crawl(self, crawl: object, **kwargs: object) -> str:
            del crawl
            assert kwargs.get("resend") is False
            assert kwargs.get("detached") is True
            on_dispatch = kwargs.get("on_dispatch")
            if callable(on_dispatch):
                on_dispatch()
            calls.append(dict(kwargs))
            return f"crawl:{kwargs['run_id']}"

    selection = AsyncCrawlSelection()
    p0 = selection.add(
        SelectedCrawlSpec.create(
            CrawlExtraction(
                formats=FormatsRequest(markdown=MarkdownFormat(Asked(True)))
            ),
            seeds=[RequestSeed(url="https://example.test/a", label="page")],
            detached=True,
            tags=["nightly"],
            session_name="crawl-a",
            credentials={"token": "tok-a"},
            effect_approvals=["sink-write"],
        )
    )
    stale = selection.review()
    selection.set_session_name(p0, "crawl-a-v2")

    with pytest.raises(ProgramError) as exc_info:
        await selection.start(stale, _FakeFoxhound())  # type: ignore[arg-type]
    assert exc_info.value.code == "invalid_params"
    assert calls == []

    review = selection.review()
    outcomes = await selection.start(review, _FakeFoxhound())  # type: ignore[arg-type]
    assert len(outcomes) == 1
    assert outcomes[0].kind == "started"
    assert outcomes[0].run_id == review.planned[0].run_id
    assert len(calls) == 1


def test_sync_crawl_selection_parity() -> None:
    """Sync CrawlSelection mirrors async revision, detached, and resend=False rules."""
    calls: list[dict[str, object]] = []

    class _FakeSyncFoxhound:
        def start_crawl(self, crawl: object, **kwargs: object) -> str:
            del crawl
            assert kwargs.get("resend") is False
            assert kwargs.get("detached") is True
            on_dispatch = kwargs.get("on_dispatch")
            if callable(on_dispatch):
                on_dispatch()
            calls.append(dict(kwargs))
            return f"crawl:{kwargs['run_id']}"

    selection = CrawlSelection()
    selection.add(
        SelectedCrawlSpec.create(
            CrawlExtraction(
                formats=FormatsRequest(markdown=MarkdownFormat(Asked(True)))
            ),
            seeds=[RequestSeed(url="https://example.test/b", label="page")],
            detached=True,
        )
    )
    review = selection.review()
    outcomes = selection.start(review, _FakeSyncFoxhound())  # type: ignore[arg-type]
    assert len(outcomes) == 1
    assert outcomes[0].kind == "started"
    assert len(calls) == 1


@pytest.mark.anyio
async def test_async_crawl_selection_cancel_aborts_in_flight_and_waiting() -> None:
    """SelectionCancel cancels in-flight and concurrency-waiting crawl starts."""
    dispatched_event = anyio.Event()
    started_ids: list[str] = []

    class _BlockingFoxhound:
        async def start_crawl(self, crawl: object, **kwargs: object) -> str:
            del crawl
            run_id = str(kwargs["run_id"])
            on_dispatch = kwargs.get("on_dispatch")
            if len(started_ids) == 0:
                if callable(on_dispatch):
                    on_dispatch()
                started_ids.append(run_id)
                dispatched_event.set()
                await anyio.sleep_forever()
            started_ids.append(run_id)
            return f"crawl:{run_id}"

    selection = AsyncCrawlSelection()
    spec = SelectedCrawlSpec.create(
        CrawlExtraction(formats=FormatsRequest(markdown=MarkdownFormat(Asked(True)))),
        seeds=[RequestSeed(url="https://example.test/c", label="page")],
        detached=True,
    )
    selection.add(spec)
    selection.add(spec)
    review = selection.review()
    cancel = SelectionCancel()
    outcomes: list[StartRunOutcome[AsyncCrawlRun]] = []

    async def run_start() -> None:
        outcomes.extend(
            await selection.start(
                review,
                _BlockingFoxhound(),  # type: ignore[arg-type]
                StartCrawlSelectionOptions(max_concurrency=1, cancel=cancel),
            )
        )

    async def trigger_cancel() -> None:
        await dispatched_event.wait()
        cancel.cancel()

    async with anyio.create_task_group() as group:
        group.start_soon(run_start)
        group.start_soon(trigger_cancel)

    assert [o.kind for o in outcomes] == ["uncertain", "unsent"]
    assert isinstance(outcomes[0].error, CallCancelledError)
    assert outcomes[1].reason == UnsentReason.cancelled()
    assert len(started_ids) == 1

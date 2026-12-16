"""Foxhound AsyncCrawlSelection and CrawlSelection unit tests (#4832)."""

from __future__ import annotations

import pytest
from goodfetch_collie_client.generated.errors import ProgramError
from goodfetch_foxhound.generated.models import (
    CrawlExtraction,
    FormatsRequest,
    RequestSeed,
)
from goodfetch_foxhound.selection import (
    AsyncCrawlSelection,
    CrawlSelection,
    SelectedCrawlSpec,
)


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
            CrawlExtraction(formats=FormatsRequest(markdown=True)),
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
            CrawlExtraction(formats=FormatsRequest(markdown=True)),
            seeds=[RequestSeed(url="https://example.test/b", label="page")],
            detached=True,
        )
    )
    review = selection.review()
    outcomes = selection.start(review, _FakeSyncFoxhound())  # type: ignore[arg-type]
    assert len(outcomes) == 1
    assert outcomes[0].kind == "started"
    assert len(calls) == 1

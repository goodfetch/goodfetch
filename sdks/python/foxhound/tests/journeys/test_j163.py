"""J-163 on the `sdk-python` surface (ADRs 0063, 0069, 0102 and 0117; issue 1510).

"Re-run only a crawl's failed requests": runs a crawl over the Proving ground's
`incidents/2` shelf with `crawl.retry.max = 0` so page 2 fails on its initial
503, lists failed requests with `failed_requests()`, calls `retry_failed()` once
the incident clears, checks that the ended Run returns to `running` and finishes
with every Record once, and confirms a second `retry_failed()` returns 0.
"""

from __future__ import annotations

import datetime
from pathlib import Path
from typing import TYPE_CHECKING, Any, cast

import anyio
import anyio.to_thread
import pytest
from goodfetch_collie_client.generated.models import Lifecycle, PageField
from goodfetch_foxhound import (
    AsyncCrawl,
    AsyncCrawlContext,
    AsyncFoxhound,
    seed,
)
from goodfetch_test_support import JourneyRun, journey
from pydantic import BaseModel

if TYPE_CHECKING:
    from goodfetch_foxhound import AsyncCrawlRun
    from goodfetch_foxhound.generated.models import CrawlRequestOutcome
    from goodfetch_foxhound.generated.settings import CrawlSettings
    from goodfetch_test_support import ProvingGround

RUN_ID = "retry-failed-shelf"
TASK = "incidents/2"


class ShelfItem(BaseModel):
    """One item on an HTTP-incident shelf page."""

    id: str
    price: str


def _settings_for(proving_ground: ProvingGround, retry_max: int) -> CrawlSettings:
    resolve = {host: [address] for host, address in proving_ground.resolve.items()}
    return {
        "fetch": {"tier": "http"},
        "politeness": {
            "domain": {"delay": datetime.timedelta(0)},
            "backoff": {"enabled": False},
        },
        "crawl": {
            "handler": {"concurrency": 1},
            "retry": {"max": retry_max},
        },
        "network": {"resolve": resolve},
        "egress": {"private_ranges": list(resolve)},
    }


def _string_list(values: dict[str, Any], field: str) -> list[str]:
    raw: object = values.get(field)
    if not isinstance(raw, list):
        return []
    entries = cast("list[object]", raw)
    return [entry for entry in entries if isinstance(entry, str)]


@pytest.mark.covers(
    "story:11-1079",
    "operation:run.failed_requests",
    "operation:run.retry_failed",
    "operation:run.outcomes",
)
@journey("J-163", "sdk-python")
async def test_j163(run: JourneyRun) -> None:
    """J-163 on `sdk-python`."""
    proving_ground = run.proving_ground
    assert proving_ground is not None, "J-163 has a Proving ground"

    crawl = AsyncCrawl()
    shelf = crawl.label("shelf")
    items = crawl.dataset("items", schema=ShelfItem, key=["id"])

    gating_retry = False
    retry_entered = anyio.Event()
    release_retry = anyio.Event()

    @crawl.handle(shelf)
    async def handle_shelf(context: AsyncCrawlContext[None]) -> None:
        nonlocal gating_retry
        if gating_retry:
            gating_retry = False
            retry_entered.set()
            await release_retry.wait()
        read = await context.page.read(
            {
                "ids": PageField.model_validate(
                    {
                        "list": {
                            "locator": {"kind": "css", "selector": "article .id"},
                        }
                    }
                ),
                "prices": PageField.model_validate(
                    {
                        "list": {
                            "locator": {"kind": "css", "selector": "article .price"},
                        }
                    }
                ),
            }
        )
        ids = _string_list(read.values, "ids")
        prices = _string_list(read.values, "prices")
        if not ids:
            msg = "shelf page returned no items (HTTP incident)"
            raise RuntimeError(msg)
        assert len(ids) == len(prices)
        for item_id, price in zip(ids, prices, strict=True):
            await context.push(items, ShelfItem(id=item_id, price=price))
        await context.enqueue_links(context.page.locator("a[rel='next']"), shelf)

    foxhound: AsyncFoxhound | None = None
    crawl_run: AsyncCrawlRun | None = None
    initial_lifecycle: Lifecycle | None = None
    initial_succeeded_ids: set[str] = set()
    last_before_position = 0
    failed_before: list[CrawlRequestOutcome] = []
    first_readmitted = -1
    running_lifecycle: Lifecycle | None = None
    second_readmitted = -1
    after_retry_outcomes: list[CrawlRequestOutcome] = []
    after_retry_lifecycle: Lifecycle | None = None
    failed_after: list[CrawlRequestOutcome] = []
    records: list[ShelfItem] = []

    try:

        async def initial_crawl() -> None:
            nonlocal foxhound, crawl_run, initial_lifecycle
            nonlocal initial_succeeded_ids, last_before_position
            home = run.env.get("GOODFETCH_HOME")
            assert home is not None, "GOODFETCH_HOME must be set"
            config_path = Path(home) / "0.0" / "configuration.toml"
            ca = proving_ground.ca
            with config_path.open("a", encoding="utf-8") as handle:
                handle.write(f"\ntls.trusted_cas.\"2.incidents.test\" = ['{ca}']\n")
            start = await anyio.to_thread.run_sync(proving_ground.start_url, TASK)
            foxhound = await AsyncFoxhound.connect(env=run.env)
            crawl_run = await foxhound.start_crawl(
                crawl,
                run_id=RUN_ID,
                seeds=[seed(start, shelf)],
                settings=_settings_for(proving_ground, 0),
            )
            report = await crawl_run.finish()
            initial_lifecycle = report.lifecycle
            initial_outcomes = [outcome async for outcome in crawl_run.outcomes()]
            initial_succeeded_ids = {
                o.root.request.id
                for o in initial_outcomes
                if o.root.kind == "succeeded"
            }
            if initial_outcomes:
                last_before_position = initial_outcomes[-1].root.position

        await run.step(
            "Run a crawl over the HTTP-incident shelf with retries disabled so the "
            "incident page fails and the Run ends with failed requests",
            initial_crawl,
        )

        async def list_failed() -> None:
            nonlocal failed_before
            assert crawl_run is not None
            failed_before = await crawl_run.failed_requests()

        await run.step(
            "List the Run's failed requests with `failedRequests()`",
            list_failed,
        )

        async def retry_and_finish() -> None:
            nonlocal first_readmitted, running_lifecycle, after_retry_lifecycle
            nonlocal after_retry_outcomes, records
            nonlocal gating_retry, retry_entered, release_retry
            assert crawl_run is not None
            retry_entered = anyio.Event()
            release_retry = anyio.Event()
            gating_retry = True
            first_readmitted = await crawl_run.retry_failed(
                settings=_settings_for(proving_ground, 1)
            )
            try:
                await retry_entered.wait()
                async for progress in crawl_run.progress():
                    running_lifecycle = progress.lifecycle
                    break
            finally:
                release_retry.set()
            report = await crawl_run.finish()
            after_retry_lifecycle = report.lifecycle
            after_retry_outcomes = [
                outcome
                async for outcome in crawl_run.outcomes(after=last_before_position)
            ]
            records = [record.value async for record in crawl_run.records(items)]

        await run.step(
            "Call `retryFailed()` once the incident has cleared and read the "
            "re-admitted count, the new outcomes and the Dataset's Records as the "
            "Run returns to `running` and finishes",
            retry_and_finish,
        )

        async def retry_second() -> None:
            nonlocal second_readmitted, failed_after
            assert crawl_run is not None
            second_readmitted = await crawl_run.retry_failed(
                settings=_settings_for(proving_ground, 1)
            )
            failed_after = await crawl_run.failed_requests()

        await run.step(
            "Call `retryFailed()` a second time once no failed requests remain",
            retry_second,
        )

        async def check_first_retry() -> None:
            failed_ids = {o.root.request.id for o in failed_before}
            retried_succeeded = {
                o.root.request.id
                for o in after_retry_outcomes
                if o.root.position > last_before_position and o.root.kind == "succeeded"
            }
            after_retry_ids = {o.root.request.id for o in after_retry_outcomes}
            record_ids = {item.id for item in records}
            assert initial_lifecycle == Lifecycle.finished
            assert len(initial_succeeded_ids) > 0
            assert len(failed_before) > 0
            assert first_readmitted == len(failed_before)
            assert running_lifecycle == Lifecycle.running
            assert initial_succeeded_ids.isdisjoint(after_retry_ids)
            assert failed_ids <= retried_succeeded
            assert after_retry_lifecycle == Lifecycle.finished
            assert len(records) > 0
            assert len(record_ids) == len(records)

        await run.check(
            "The first `retryFailed()` returns the exact count `failedRequests()` "
            "listed, returns the ended Run to `running`, and finishes the same Run "
            "and Dataset with no Record twice",
            check_first_retry,
        )

        async def check_second_retry() -> None:
            assert second_readmitted == 0
            assert failed_after == []

        await run.check(
            "The second `retryFailed()` returns 0, making the no-op visible",
            check_second_retry,
        )

        await run.expect_task(
            "The oracle verifies the shelf's Records",
            {
                "status": "success",
                "records": [{"id": item.id, "price": item.price} for item in records],
            },
        )
    finally:
        if crawl_run is not None:
            await crawl_run.close()
        if foxhound is not None:
            await foxhound.close()

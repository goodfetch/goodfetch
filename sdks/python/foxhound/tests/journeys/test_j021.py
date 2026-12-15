"""J-021 on the `sdk-python` surface (ADRs 0063, 0075, 0094 and 0102).

"Feed a keep-alive run new work until it is let finish": starts a keep-alive
code-free catalog crawl with no initial seeds through `goodfetch_foxhound`,
verifies it stays `running` and `idle` while it waits for work, adds the
catalog's first listing page via `add_seed`, confirms the crawl processes the
added work while staying `running`, lets it finish with `finish()`, and
verifies every Record of `catalog/1`.
"""

from __future__ import annotations

import contextlib
import datetime
from typing import TYPE_CHECKING, Any, cast

import anyio
import anyio.to_thread
import pytest
from goodfetch_collie_client.generated.models import Lifecycle, StartedAs
from goodfetch_foxhound import AsyncCrawl, AsyncFoxhound, CrawlExtraction
from goodfetch_foxhound.generated.models import RequestSeed
from goodfetch_test_support import JourneyRun, journey

if TYPE_CHECKING:
    from goodfetch_foxhound import AsyncCrawlRun
    from goodfetch_foxhound.generated.models import (
        CrawlRunProgress,
        CrawlRunReport,
        Enqueued,
    )
    from goodfetch_foxhound.generated.settings import CrawlSettings
    from goodfetch_test_support import ProvingGround

RUN_ID = "keep-alive-catalog"
IDLE_PROGRESS_MESSAGE = "waiting for work"
# Protocol `Seeds` requires at least one entry; a refused seed leaves the
# Frontier empty while `crawl.keep_alive` holds the Run `running` (ADR 0102).
REFUSED_SEED_URL = "ftp://catalog.test/"


def _keep_alive_settings(proving_ground: ProvingGround) -> CrawlSettings:
    """Plain HTTP keep-alive settings resolving the Proving ground's hosts."""
    resolve = {host: [address] for host, address in proving_ground.resolve.items()}
    return {
        "fetch": {"tier": "http"},
        "politeness": {"domain": {"delay": datetime.timedelta(0)}},
        "crawl": {"keep_alive": True},
        "network": {"resolve": resolve},
        "egress": {"private_ranges": list(resolve)},
    }


def _catalog_extraction() -> CrawlExtraction:
    """Code-free extraction for the Proving ground's `catalog/1` pages."""
    return CrawlExtraction.model_validate(
        {
            "formats": {"markdown": True},
            "follow": "scope",
            "fields": {
                "id": {"locator": {"kind": "css", "selector": "article.product .id"}},
                "name": {
                    "locator": {"kind": "css", "selector": "article.product .name"}
                },
                "price": {
                    "locator": {"kind": "css", "selector": "article.product .price"},
                    "attribute": "data-price",
                },
            },
        }
    )


def _extract_products(records: list[dict[str, Any]]) -> list[dict[str, str]]:
    """Extracts the product records from `pages` for the `catalog/1` oracle."""
    out: list[dict[str, str]] = []
    for record in records:
        value = cast("dict[str, Any]", record["value"])
        item_id = value.get("id")
        name = value.get("name")
        price = value.get("price")
        if (
            isinstance(item_id, str)
            and isinstance(name, str)
            and isinstance(price, str)
        ):
            out.append({"id": item_id, "name": name, "price": price})
    return out


@pytest.mark.covers("row:RT-12", "story:3-128", "story:6-210")
@journey("J-021", "sdk-python")
async def test_j021(run: JourneyRun) -> None:
    """J-021 on `sdk-python`."""
    proving_ground = run.proving_ground
    assert proving_ground is not None, "J-021 has a Proving ground"

    schema_crawl = AsyncCrawl()
    pages = schema_crawl.dataset("pages")
    extraction = _catalog_extraction()

    foxhound: AsyncFoxhound | None = None
    crawl_run: AsyncCrawlRun | None = None
    initial_seeds: list[Enqueued] = []
    idle_before_wait: CrawlRunProgress | None = None
    idle_after_wait: CrawlRunProgress | None = None
    enqueued: Enqueued | None = None
    progress_after_work: CrawlRunProgress | None = None
    finished_report: CrawlRunReport | None = None
    committed: list[dict[str, Any]] = []

    try:

        async def start_step() -> None:
            nonlocal foxhound, crawl_run, initial_seeds
            foxhound = await AsyncFoxhound.connect(env=run.env)
            crawl_run = await foxhound.start_crawl(
                extraction,
                run_id=RUN_ID,
                seeds=[RequestSeed(url=REFUSED_SEED_URL, label="page")],
                settings=_keep_alive_settings(proving_ground),
            )
            assert crawl_run.started_as == StartedAs.new
            initial_seeds = crawl_run.seeds()

        await run.step(
            "Start a keep-alive Crawl of the catalog with no seed",
            start_step,
        )

        async def wait_idle_step() -> None:
            nonlocal idle_before_wait, idle_after_wait
            assert crawl_run is not None
            with anyio.fail_after(10):
                async with crawl_run.progress() as stream:
                    async for snapshot in stream:
                        if snapshot.idle is True:
                            idle_before_wait = snapshot
                            break
                    assert idle_before_wait is not None
                    # Prove the keep-alive Run stays live while idle via a live
                    # engine round-trip (fails with `run_not_found` if ended)
                    # and read the bumped snapshot from the open progress stream.
                    await crawl_run.set_progress_message(IDLE_PROGRESS_MESSAGE)
                    async for snapshot in stream:
                        if (
                            snapshot.message is not None
                            and snapshot.message.root == IDLE_PROGRESS_MESSAGE
                        ):
                            idle_after_wait = snapshot
                            break

        await run.step("Wait while the Crawl has nothing to do", wait_idle_step)

        async def add_work_step() -> None:
            nonlocal enqueued, progress_after_work
            assert crawl_run is not None
            start = await anyio.to_thread.run_sync(
                proving_ground.start_url, "catalog/1"
            )
            enqueued = await crawl_run.add_seed(RequestSeed(url=start, label="page"))
            with anyio.fail_after(30):
                async with crawl_run.progress() as stream:
                    async for snapshot in stream:
                        if (
                            snapshot.requests is not None
                            and snapshot.requests.succeeded > 0
                            and snapshot.idle is True
                        ):
                            progress_after_work = snapshot
                            break

        await run.step(
            "Add the catalog's first listing page to the Crawl as new work",
            add_work_step,
        )

        async def finish_step() -> None:
            nonlocal finished_report
            assert crawl_run is not None
            finished_report = await crawl_run.finish()
            async with crawl_run.records(pages) as stream:
                committed.extend(
                    [
                        {
                            "number": record.number,
                            "url": record.url,
                            "value": cast("dict[str, Any]", record.value),
                        }
                        async for record in stream
                    ]
                )

        await run.step(
            "Let the Crawl finish once its work is added, and wait for it to end",
            finish_step,
        )
    finally:
        if crawl_run is not None:
            with contextlib.suppress(Exception):
                await crawl_run.close()
        if foxhound is not None:
            with contextlib.suppress(Exception):
                await foxhound.close()

    async def check_stayed_running() -> None:
        assert len(initial_seeds) == 1
        assert initial_seeds[0].root.kind == "not_added"
        assert initial_seeds[0].root.reason == "unsupported_scheme"
        assert idle_before_wait is not None
        assert idle_before_wait.lifecycle == Lifecycle.running
        assert idle_before_wait.idle is True
        assert idle_before_wait.last is False
        assert idle_after_wait is not None
        assert idle_after_wait.position > idle_before_wait.position
        assert idle_after_wait.message is not None
        assert idle_after_wait.message.root == IDLE_PROGRESS_MESSAGE
        assert idle_after_wait.lifecycle == Lifecycle.running
        assert idle_after_wait.idle is True
        assert idle_after_wait.last is False
        assert idle_after_wait.requests is not None
        assert idle_after_wait.requests.succeeded == 0
        assert idle_after_wait.requests.pending == 0

    await run.check(
        "While it had nothing to do, the Crawl stayed `running` and did not end",
        check_stayed_running,
    )

    async def check_took_work_and_ended_on_finish() -> None:
        assert enqueued is not None
        assert enqueued.root.kind == "added"
        assert progress_after_work is not None
        assert progress_after_work.lifecycle == Lifecycle.running
        assert progress_after_work.idle is True
        assert progress_after_work.last is False
        assert progress_after_work.requests is not None
        assert progress_after_work.requests.succeeded > 0
        assert finished_report is not None
        assert finished_report.run_id.root == RUN_ID
        assert finished_report.lifecycle == Lifecycle.finished
        assert len(committed) == progress_after_work.requests.succeeded

    await run.check(
        "The Crawl took the added work as it arrived, and ended only after it "
        "was let finish and its work was done",
        check_took_work_and_ended_on_finish,
    )

    await run.expect_task(
        "The oracle verifies the Crawl's Records",
        {"status": "success", "records": _extract_products(committed)},
    )

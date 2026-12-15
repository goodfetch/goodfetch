"""J-014 on the `sdk-python` surface (ADRs 0063, 0075 and 0094).

"Pause a Crawl, restart the Daemon and resume it": starts the Daemon, runs a
code-free catalog crawl through `goodfetch_foxhound` against it, pauses the
crawl once it has committed some Records, restarts the Daemon, verifies the
crawl is still paused, resumes it by its Run ID to completion, and verifies
every Record of `catalog/1` with no duplicates.
"""

from __future__ import annotations

import contextlib
import datetime
import json
from pathlib import Path
from typing import TYPE_CHECKING, Any, cast

import anyio.to_thread
import pytest
from goodfetch_collie_client.generated.models import Lifecycle, StartedAs
from goodfetch_foxhound import AsyncCrawl, AsyncFoxhound, CrawlExtraction
from goodfetch_foxhound.generated.models import RequestSeed
from goodfetch_test_support import JourneyRun, journey

if TYPE_CHECKING:
    from goodfetch_collie_client.generated.models import RunReport
    from goodfetch_foxhound import AsyncCrawlRun
    from goodfetch_foxhound.crawl_run_view import AsyncCrawlRunView
    from goodfetch_foxhound.generated.models import CrawlRunProgress, CrawlRunReport
    from goodfetch_foxhound.generated.settings import CrawlSettings
    from goodfetch_test_support import ProvingGround

RUN_ID = "catalog"
BEFORE_THE_PAUSE = 3


def _crawl_settings(proving_ground: ProvingGround) -> CrawlSettings:
    """Plain HTTP settings resolving the Proving ground with a pause-friendly delay."""
    resolve = {host: [address] for host, address in proving_ground.resolve.items()}
    return {
        "fetch": {"tier": "http"},
        "politeness": {
            "domain": {
                "concurrency": 1,
                "delay": datetime.timedelta(milliseconds=200),
            }
        },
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


def _run_cli(run: JourneyRun, args: list[str]) -> tuple[int, str, str]:
    """Runs Foxhound's executable inside `run`'s home and returns exit, out, err."""
    proc = run.command(args)
    stdout, stderr = cast("tuple[bytes | None, bytes | None]", proc.communicate())
    return (
        proc.returncode,
        stdout.decode("utf-8") if stdout is not None else "",
        stderr.decode("utf-8") if stderr is not None else "",
    )


def _daemon_pid(run: JourneyRun, action: str) -> int:
    """Runs `daemon <action> --json` and returns the reported Daemon PID."""
    code, stdout, stderr = _run_cli(run, ["daemon", action, "--json"])
    assert code == 0, stderr
    parsed = cast("dict[str, Any]", json.loads(stdout))
    pid = parsed["pid"]
    assert isinstance(pid, int) and pid > 0, parsed
    return pid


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


@pytest.mark.covers("row:RT-11", "story:3-35")
@journey("J-014", "sdk-python")
async def test_j014(run: JourneyRun) -> None:
    """J-014 on `sdk-python`."""
    proving_ground = run.proving_ground
    assert proving_ground is not None, "J-014 has a Proving ground"
    home = run.env.get("GOODFETCH_HOME")
    assert home is not None, "GOODFETCH_HOME must be set"
    config_path = Path(home) / "0.0" / "configuration.toml"
    with config_path.open("a", encoding="utf-8") as handle:
        handle.write("\ndaemon.idle_timeout = 60000\n")

    schema_crawl = AsyncCrawl()
    pages = schema_crawl.dataset("pages")
    extraction = _catalog_extraction()

    pid1 = 0
    pid2 = 0
    first_client: AsyncFoxhound | None = None
    first_run: AsyncCrawlRun | None = None
    second_client: AsyncFoxhound | None = None
    view: AsyncCrawlRunView | None = None
    resumed_run: AsyncCrawlRun | None = None
    before: list[dict[str, Any]] = []
    paused_report: RunReport | None = None
    after_restart: CrawlRunProgress | None = None
    started_as: StartedAs | None = None
    finished_report: CrawlRunReport | None = None
    committed: list[dict[str, Any]] = []

    try:

        async def start_step() -> None:
            nonlocal pid1, first_client, first_run
            pid1 = await anyio.to_thread.run_sync(_daemon_pid, run, "start")
            start = await anyio.to_thread.run_sync(
                proving_ground.start_url, "catalog/1"
            )
            first_client = await AsyncFoxhound.connect(engine="daemon", env=run.env)
            first_run = await first_client.start_crawl(
                extraction,
                run_id=RUN_ID,
                seeds=[RequestSeed(url=start, label="page")],
                settings=_crawl_settings(proving_ground),
            )
            assert first_run.started_as == StartedAs.new

        await run.step("Start a Crawl of the catalog on the Daemon", start_step)

        async def pause_step() -> None:
            nonlocal first_run, first_client, paused_report
            assert first_run is not None
            async with first_run.records(pages) as stream:
                async for record in stream:
                    before.append(
                        {
                            "number": record.number,
                            "url": record.url,
                            "value": cast("dict[str, Any]", record.value),
                        }
                    )
                    if len(before) >= BEFORE_THE_PAUSE:
                        break
            paused_report = await first_run.pause()
            await first_run.close()
            first_run = None
            if first_client is not None:
                await first_client.close()
                first_client = None

        await run.step(
            "Pause the Crawl once it has committed some Records",
            pause_step,
        )

        async def restart_step() -> None:
            nonlocal pid2
            pid2 = await anyio.to_thread.run_sync(_daemon_pid, run, "restart")

        await run.step("Restart the Daemon", restart_step)

        async def resume_step() -> None:
            nonlocal second_client, view, after_restart, resumed_run
            nonlocal started_as, finished_report
            start = await anyio.to_thread.run_sync(
                proving_ground.start_url, "catalog/1"
            )
            second_client = await AsyncFoxhound.connect(engine="daemon", env=run.env)
            view = await second_client.open_crawl_run(RUN_ID)
            async with view.progress() as progress_stream:
                after_restart = await anext(progress_stream)
            await view.close()
            view = None

            resumed_run = await second_client.start_crawl(
                extraction,
                run_id=RUN_ID,
                seeds=[RequestSeed(url=start, label="page")],
                settings=_crawl_settings(proving_ground),
            )
            started_as = resumed_run.started_as
            finished_report = await resumed_run.finish()
            async with resumed_run.records(pages) as record_stream:
                committed.extend(
                    [
                        {
                            "number": record.number,
                            "url": record.url,
                            "value": cast("dict[str, Any]", record.value),
                        }
                        async for record in record_stream
                    ]
                )

        await run.step(
            "Resume the Crawl by its Run ID and let it finish",
            resume_step,
        )

        async def check_paused() -> None:
            assert paused_report is not None
            assert paused_report.run_id.root == RUN_ID
            assert paused_report.lifecycle == Lifecycle.stopped
            assert paused_report.stop_reason is not None
            assert paused_report.stop_reason.root.kind == "pause"
            assert paused_report.checkpoint is not None
            assert paused_report.checkpoint.run_id.root == RUN_ID

        await run.check(
            "The pause stopped the Crawl as resumable, with its Checkpoint, "
            "and returned its Run report",
            check_paused,
        )

        async def check_resumed_same_run() -> None:
            assert pid1 > 0
            assert pid2 > 0
            assert pid2 != pid1
            assert after_restart is not None
            assert after_restart.run_id.root == RUN_ID
            assert after_restart.lifecycle == Lifecycle.stopped
            assert after_restart.stop_reason is not None
            assert after_restart.stop_reason.root.kind == "pause"
            assert started_as == StartedAs.resumed
            assert finished_report is not None
            assert finished_report.run_id.root == RUN_ID
            assert finished_report.lifecycle == Lifecycle.finished

        await run.check(
            "After the restart the Crawl was still paused, and resuming it "
            "reached the same run rather than a new one",
            check_resumed_same_run,
        )

        async def check_no_duplicates() -> None:
            assert len(before) == BEFORE_THE_PAUSE
            assert len(before) < len(committed)
            assert committed[: len(before)] == before
            expected_numbers = list(range(1, len(committed) + 1))
            numbers = [cast("int", record["number"]) for record in committed]
            urls = {cast("str", record["url"]) for record in committed}
            products = _extract_products(committed)
            ids = {product["id"] for product in products}
            assert numbers == expected_numbers
            assert len(urls) == len(committed)
            assert len(ids) == len(products)

        await run.check(
            "No Record is in the Crawl's Dataset twice, across the pause and "
            "the resume",
            check_no_duplicates,
        )

        await run.expect_task(
            "The oracle verifies the resumed Crawl's Records",
            {"status": "success", "records": _extract_products(committed)},
        )
    finally:
        if view is not None:
            with contextlib.suppress(Exception):
                await view.close()
        if resumed_run is not None:
            with contextlib.suppress(Exception):
                await resumed_run.close()
        if second_client is not None:
            with contextlib.suppress(Exception):
                await second_client.close()
        if first_run is not None:
            with contextlib.suppress(Exception):
                await first_run.close()
        if first_client is not None:
            with contextlib.suppress(Exception):
                await first_client.close()
        await anyio.to_thread.run_sync(_run_cli, run, ["daemon", "stop"])

"""J-005 on the `sdk-python` surface (ADRs 0063, 0069, 0075 and 0094; issue 1511).

"Resume a Crawl after the Daemon is killed, with no Record delivered twice":
starts the Daemon, runs a code-free catalog crawl through `goodfetch_foxhound`
against it, reads Records as they arrive, kills the Daemon with SIGKILL, starts
a new Daemon, resumes by Run ID with no Record delivered twice, and verifies
story 1088's resume refusals.
"""

from __future__ import annotations

import contextlib
import datetime
import json
import os
import signal
import subprocess
import sys
import time
from pathlib import Path
from typing import TYPE_CHECKING, Any, cast
from urllib.parse import urlsplit

import anyio
import anyio.to_thread
import pytest
from goodfetch_collie_client.generated.errors import (
    RunConflictError,
    SettingNotApplicableError,
)
from goodfetch_collie_client.generated.models import Lifecycle, StartedAs, StartInput
from goodfetch_foxhound import (
    AsyncCrawl,
    AsyncCrawlContext,
    AsyncFoxhound,
    CrawlExtraction,
    seed,
)
from goodfetch_foxhound.generated.errors import LabelUnknownError
from goodfetch_foxhound.generated.models import RequestSeed
from goodfetch_test_support import JourneyRun, journey

if TYPE_CHECKING:
    from goodfetch_foxhound import AsyncCrawlRun
    from goodfetch_foxhound.generated.settings import CrawlSettings
    from goodfetch_test_support import ProvingGround

RUN_ID = "catalog"
BEFORE_THE_KILL = 3


def _crawl_settings(proving_ground: ProvingGround) -> CrawlSettings:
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
    proc = run.command(args)
    stdout, stderr = cast("tuple[bytes | None, bytes | None]", proc.communicate())
    return (
        proc.returncode,
        stdout.decode("utf-8") if stdout is not None else "",
        stderr.decode("utf-8") if stderr is not None else "",
    )


def _kill_process(pid: int) -> None:
    if sys.platform == "win32":
        subprocess.run(["taskkill", "/F", "/PID", str(pid)], check=True)
    else:
        os.kill(pid, signal.SIGKILL)


def _daemon_start_pid(run: JourneyRun) -> int:
    code, stdout, stderr = _run_cli(run, ["daemon", "start", "--json"])
    assert code == 0, stderr
    parsed = cast("dict[str, Any]", json.loads(stdout))
    pid = parsed["pid"]
    assert isinstance(pid, int)
    return pid


async def _wait_until_daemon_stopped(run: JourneyRun) -> None:
    deadline = time.monotonic() + 10.0
    while time.monotonic() < deadline:
        code, stdout, _ = await anyio.to_thread.run_sync(
            _run_cli, run, ["daemon", "status", "--json"]
        )
        if code != 0:
            return
        parsed = cast("dict[str, Any]", json.loads(stdout))
        if parsed.get("pid") is None or parsed.get("state") == "stopped":
            return
        await anyio.sleep(0.05)
    msg = "Daemon did not stop within deadline after SIGKILL"
    raise RuntimeError(msg)


def _extract_products(records: list[dict[str, Any]]) -> list[dict[str, str]]:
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


@pytest.mark.covers(
    "story:3-23",
    "story:11-1088",
    "row:RT-10",
    "row:RT-11",
    "row:durability-resume",
)
@journey("J-005", "sdk-python")
async def test_j005(run: JourneyRun) -> None:
    """J-005 on `sdk-python`."""
    proving_ground = run.proving_ground
    assert proving_ground is not None, "J-005 has a Proving ground"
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
    second_client: AsyncFoxhound | None = None
    resumed_run: AsyncCrawlRun | None = None
    started_as: StartedAs | None = None
    before: list[dict[str, Any]] = []
    after: list[dict[str, Any]] = []
    committed: list[dict[str, Any]] = []

    try:

        async def start_daemon_first() -> None:
            nonlocal pid1
            pid1 = await anyio.to_thread.run_sync(_daemon_start_pid, run)

        await run.step("Start the Daemon", start_daemon_first)

        async def start_and_read_before_kill() -> None:
            nonlocal first_client, before
            start = await anyio.to_thread.run_sync(
                proving_ground.start_url, "catalog/1"
            )
            first_client = await AsyncFoxhound.connect(engine="daemon", env=run.env)
            started = await first_client.start_crawl(
                extraction,
                run_id=RUN_ID,
                seeds=[RequestSeed(url=start, label="page")],
                settings=_crawl_settings(proving_ground),
            )
            collected: list[dict[str, Any]] = []
            async for record in started.records(pages):
                collected.append({"number": record.number, "value": record.value})
                if len(collected) >= BEFORE_THE_KILL:
                    break
            assert len(collected) == BEFORE_THE_KILL
            before = collected

        await run.step(
            "Start a Crawl of the catalog on the Daemon, reading its Records as "
            "they arrive",
            start_and_read_before_kill,
        )

        async def kill_daemon() -> None:
            nonlocal first_client
            await anyio.to_thread.run_sync(_kill_process, pid1)
            await _wait_until_daemon_stopped(run)
            if first_client is not None:
                with contextlib.suppress(Exception):
                    await first_client.close()
                first_client = None

        await run.step(
            "Kill the Daemon (`kill -9`) once the Crawl has committed some Records",
            kill_daemon,
        )

        async def restart_and_resume() -> None:
            nonlocal pid2, second_client, resumed_run, started_as
            start = await anyio.to_thread.run_sync(
                proving_ground.start_url, "catalog/1"
            )
            pid2 = await anyio.to_thread.run_sync(_daemon_start_pid, run)
            second_client = await AsyncFoxhound.connect(engine="daemon", env=run.env)
            resumed_run = await second_client.start_crawl(
                extraction,
                run_id=RUN_ID,
                seeds=[RequestSeed(url=start, label="page")],
                settings=_crawl_settings(proving_ground),
            )
            started_as = resumed_run.started_as

        await run.step(
            "Start the Daemon again and resume the Crawl by its Run ID",
            restart_and_resume,
        )

        async def read_until_finish() -> None:
            nonlocal after, committed
            assert resumed_run is not None
            last_before = cast("int", before[-1]["number"])
            active = resumed_run
            followed: list[dict[str, Any]] = []

            async def follow_records() -> None:
                followed.extend(
                    [
                        {"number": record.number, "value": record.value}
                        async for record in active.records(pages, after=last_before)
                    ]
                )

            async with anyio.create_task_group() as tg:
                tg.start_soon(follow_records)
                await active.finish()

            committed = [
                {"number": record.number, "value": record.value}
                async for record in active.records(pages)
            ]
            after = followed

        await run.step("Read the Crawl's Records until it finishes", read_until_finish)

        async def check_no_loss() -> None:
            assert committed[: len(before)] == before
            assert pid2 != pid1
            assert pid2 > 0
            assert started_as == StartedAs.resumed

        await run.check(
            "The kill lost none of the Records the Crawl committed before it: "
            "the Crawl resumed from its own state",
            check_no_loss,
        )

        async def check_no_duplicates() -> None:
            delivered = [*before, *after]
            expected_numbers = list(range(1, len(committed) + 1))
            prods = _extract_products(committed)
            ids = {product["id"] for product in prods}
            assert [r["number"] for r in delivered] == expected_numbers
            assert delivered == committed
            assert len(ids) == len(prods)

        await run.check(
            "No Record was delivered twice, across the kill and the resume",
            check_no_duplicates,
        )

        await run.expect_task(
            "The oracle verifies the resumed Crawl's Records",
            {"status": "success", "records": _extract_products(committed)},
        )

        async def check_story_1088() -> None:
            assert second_client is not None
            first_url = await anyio.to_thread.run_sync(
                proving_ground.start_url, "catalog/1"
            )
            second_url = f"{first_url}?page=2"
            parts = urlsplit(first_url)
            origin = f"{parts.scheme}://{parts.netloc}"
            resolve = {
                host: [address] for host, address in proving_ground.resolve.items()
            }
            scoped: CrawlSettings = {
                "fetch": {"tier": "http"},
                "network": {"resolve": resolve},
                "egress": {"private_ranges": list(resolve)},
                "run_state": {"durability": "full"},
                "crawl": {
                    "handler": {"concurrency": 1},
                    "scope": {"include": [f"{origin}/**"]},
                },
            }

            first_ready = anyio.Event()
            release_first = anyio.Event()
            stop_entered = anyio.Event()

            crawl = AsyncCrawl()
            first = crawl.label("first")
            second = crawl.label("second")

            @crawl.handle(first)
            async def handle_first(ctx: AsyncCrawlContext[None]) -> None:
                await ctx.enqueue(second_url, second)
                first_ready.set()
                await release_first.wait()

            @crawl.handle(second)
            async def handle_second(_ctx: AsyncCrawlContext[None]) -> None:
                return None

            ref_run_id = "j005-story-1088"
            live = await second_client.start_crawl(
                crawl,
                run_id=ref_run_id,
                seeds=[seed(first_url, first)],
                settings=scoped,
            )
            await first_ready.wait()
            stopped_lifecycle: Lifecycle | None = None

            async def stop_live() -> None:
                nonlocal stopped_lifecycle
                stop_entered.set()
                stopped_lifecycle = (await live.stop()).lifecycle

            async with anyio.create_task_group() as tg:
                tg.start_soon(stop_live)
                await stop_entered.wait()
                await live.key_value_store.get("__stop_barrier")
                release_first.set()
            assert stopped_lifecycle == Lifecycle.stopped

            # 1. Undeclared Label -> label_unknown
            missing_label = AsyncCrawl()
            ml_first = missing_label.label("first")

            @missing_label.handle(ml_first)
            async def handle_ml_first(_ctx: AsyncCrawlContext[None]) -> None:
                return None

            with pytest.raises(LabelUnknownError):
                await second_client.start_crawl(
                    missing_label,
                    run_id=ref_run_id,
                    seeds=[seed(first_url, ml_first)],
                    settings=scoped,
                )

            # 2. Changed seeds -> run_conflict
            with pytest.raises(RunConflictError) as seed_exc:
                await second_client.start_crawl(
                    crawl,
                    run_id=ref_run_id,
                    seeds=[seed(second_url, first)],
                    settings=scoped,
                )
            assert seed_exc.value.typed_details is not None
            assert StartInput.seeds in seed_exc.value.typed_details.differences

            # 3. Changed Plan file -> run_conflict
            plan_run = await second_client.start(
                run_id="j005-plan-conflict", plan="a.plan.json"
            )
            await plan_run.stop()
            with pytest.raises(RunConflictError) as plan_exc:
                await second_client.start(
                    run_id="j005-plan-conflict", plan="b.plan.json"
                )
            assert plan_exc.value.typed_details is not None
            assert StartInput.plan in plan_exc.value.typed_details.differences

            # 4. Changed fixed keys -> setting_not_applicable
            fragment_settings: CrawlSettings = {
                **scoped,
                "fetch": {"tier": "auto"},
                "crawl": {
                    "handler": {"concurrency": 1},
                    "scope": {"include": [f"{origin}/**"]},
                    "keep_url_fragment": True,
                },
            }
            with pytest.raises(SettingNotApplicableError) as fragment_exc:
                await second_client.start_crawl(
                    crawl,
                    run_id=ref_run_id,
                    seeds=[seed(first_url, first)],
                    settings=fragment_settings,
                )
            assert fragment_exc.value.typed_details is not None
            assert fragment_exc.value.typed_details.key == "crawl.keep_url_fragment"
            assert fragment_exc.value.fix == "a new Run"

            scope_settings: CrawlSettings = {
                **scoped,
                "crawl": {
                    "handler": {"concurrency": 1},
                    "scope": {"include": ["https://other.test/**"]},
                },
            }
            with pytest.raises(SettingNotApplicableError) as scope_exc:
                await second_client.start_crawl(
                    crawl,
                    run_id=ref_run_id,
                    seeds=[seed(first_url, first)],
                    settings=scope_settings,
                )
            assert scope_exc.value.typed_details is not None
            assert scope_exc.value.typed_details.key == "crawl.scope.include"
            assert scope_exc.value.fix == "a new Run"

        await run.check(
            "Resuming with an undeclared Label fails with `label_unknown`, "
            "changed seeds or a changed Plan file fail with `run_conflict`, and "
            "a changed fixed key (`crawl.keep_url_fragment` or scope) fails with "
            "`setting_not_applicable`",
            check_story_1088,
        )
    finally:
        if resumed_run is not None:
            await resumed_run.close()
        if second_client is not None:
            await second_client.close()
        if first_client is not None:
            with contextlib.suppress(Exception):
                await first_client.close()
        await anyio.to_thread.run_sync(_run_cli, run, ["daemon", "stop"])

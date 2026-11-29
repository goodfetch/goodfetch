"""J-012 on the `sdk-python` surface (ADRs 0003, 0063, 0066 and 0094; issue 1511).

"Move a Checkpoint to another Goodfetch home and finish the run there": starts
a code-free crawl through `goodfetch_foxhound` whose program declares the
`catalog/3` order as an Effect, migrates the crawl partway to a Checkpoint,
copies the Checkpoint to a second Goodfetch home, resumes from that Checkpoint
on a second engine in the second home, confirms the Effect journal answers the
order without placing it again, and verifies every Record of `catalog/1` once.
"""

from __future__ import annotations

import datetime
import http.client
import os
import shutil
from typing import TYPE_CHECKING, Any, cast
from urllib.parse import urlsplit

import anyio.to_thread
import pytest
from goodfetch_collie_client.generated.models import Lifecycle, StartedAs
from goodfetch_foxhound import AsyncCrawl, AsyncFoxhound, CrawlExtraction
from goodfetch_foxhound.generated.models import RequestSeed
from goodfetch_test_support import JourneyRun, TestEnv, journey

if TYPE_CHECKING:
    from pathlib import Path

    from goodfetch_foxhound import AsyncCrawlRun
    from goodfetch_foxhound.generated.settings import CrawlSettings
    from goodfetch_test_support import ProvingGround

RUN_ID = "moved"
ORDER_KEY = "order"
CATALOG_TASK = "catalog/1"
ORDER_TASK = "catalog/3"


def _crawl_settings(proving_ground: ProvingGround) -> CrawlSettings:
    resolve = {host: [address] for host, address in proving_ground.resolve.items()}
    return {
        "fetch": {"tier": "http"},
        "politeness": {"domain": {"delay": datetime.timedelta(milliseconds=50)}},
        "network": {"resolve": resolve},
        "egress": {"private_ranges": list(resolve)},
    }


def _catalog_extraction() -> CrawlExtraction:
    return CrawlExtraction.model_validate(
        {
            "formats": {},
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


def _place_order(address: str, order_form_url: str) -> int:
    parsed = urlsplit(order_form_url)
    product = next(
        (seg for seg in parsed.path.split("/") if seg.startswith("P-")), None
    )
    assert product is not None, f"order form URL {order_form_url} has no product"
    body = f"product={product}".encode()
    conn = http.client.HTTPConnection(address)
    try:
        conn.request(
            "POST",
            "/orders",
            body=body,
            headers={
                "Host": parsed.netloc,
                "Content-Type": "application/x-www-form-urlencoded",
                "Content-Length": str(len(body)),
                "Connection": "close",
            },
        )
        response = conn.getresponse()
        response.read()
        return response.status
    finally:
        conn.close()


async def _order_once(
    foxhound: AsyncFoxhound, proving_ground: ProvingGround
) -> dict[str, Any]:
    opened = cast(
        "dict[str, Any]",
        await foxhound.call("effect.open", {"run_id": RUN_ID, "key": ORDER_KEY}),
    )
    if opened.get("answer") == "perform":
        order_form = await anyio.to_thread.run_sync(
            proving_ground.start_url, ORDER_TASK
        )
        status = await anyio.to_thread.run_sync(
            _place_order, proving_ground.address, order_form
        )
        await foxhound.call(
            "effect.close",
            {
                "run_id": RUN_ID,
                "entry": opened["entry"],
                "outcome": {"ended": "returned", "output": {"status": status}},
            },
        )
    return opened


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
    "story:3-34",
    "row:RT-10",
    "operation:run.migrate",
    "operation:effect.open",
)
@journey("J-012", "sdk-python")
async def test_j012(run: JourneyRun) -> None:
    """J-012 on `sdk-python`."""
    proving_ground = run.proving_ground
    assert proving_ground is not None, "J-012 has a Proving ground"

    schema_crawl = AsyncCrawl()
    pages = schema_crawl.dataset("pages")
    extraction = _catalog_extraction()

    checkpoint_path = run.test_env.folder / "moved.sqlite"
    second_env: TestEnv | None = None
    carried_path: Path | None = None
    failed = False

    first_client: AsyncFoxhound | None = None
    first_run: AsyncCrawlRun | None = None
    second_client: AsyncFoxhound | None = None
    second_run: AsyncCrawlRun | None = None
    placed: dict[str, Any] = {}
    migrated_stop_kind: str | None = None
    at_migration: list[dict[str, Any]] = []
    started_as: StartedAs | None = None
    declared_again: dict[str, Any] = {}
    finished_lifecycle: Lifecycle | None = None
    committed: list[dict[str, Any]] = []

    try:

        async def start_and_order() -> None:
            nonlocal first_client, first_run, placed
            start = await anyio.to_thread.run_sync(
                proving_ground.start_url, CATALOG_TASK
            )
            first_client = await AsyncFoxhound.connect(env=run.env)
            first_run = await first_client.start_crawl(
                extraction,
                run_id=RUN_ID,
                seeds=[RequestSeed(url=start, label="page")],
                settings=_crawl_settings(proving_ground),
            )
            placed = await _order_once(first_client, proving_ground)

        await run.step(
            "Start a run that orders the product of the catalog's order page once, "
            "then crawls the catalog",
            start_and_order,
        )

        async def stop_and_migrate() -> None:
            nonlocal first_client, first_run, migrated_stop_kind, at_migration
            assert first_client is not None
            assert first_run is not None
            async for _first in first_run.records(pages):
                break
            migrated_report = await first_run.migrate(location=str(checkpoint_path))
            migrated_stop_kind = (
                migrated_report.stop_reason.root.kind
                if migrated_report.stop_reason is not None
                else None
            )
            at_migration = [
                {"number": rec.number, "url": rec.url, "value": rec.value}
                async for rec in first_run.records(pages)
            ]
            await first_run.close()
            first_run = None
            await first_client.close()
            first_client = None

        await run.step(
            "Stop the run once the order is placed and part of the catalog is crawled",
            stop_and_migrate,
        )

        async def copy_checkpoint() -> None:
            nonlocal second_env, carried_path
            second_env = await anyio.to_thread.run_sync(
                lambda: TestEnv.open("J-012-sdk-python-second-home", os.environ)
            )
            carried_path = second_env.folder / "moved.sqlite"
            shutil.copy2(checkpoint_path, carried_path)

        await run.step(
            "Take the run's Checkpoint to a second Goodfetch home",
            copy_checkpoint,
        )

        async def resume_in_second_home() -> None:
            nonlocal second_client, second_run, started_as
            nonlocal declared_again, finished_lifecycle, committed
            assert second_env is not None
            assert carried_path is not None
            start = await anyio.to_thread.run_sync(
                proving_ground.start_url, CATALOG_TASK
            )
            second_connect_env = {
                **second_env.env,
                run.product.engine_path_variable: str(run.engine),
            }
            second_client = await AsyncFoxhound.connect(env=second_connect_env)
            second_run = await second_client.start_crawl(
                extraction,
                run_id=RUN_ID,
                seeds=[RequestSeed(url=start, label="page")],
                checkpoint=carried_path,
                settings=_crawl_settings(proving_ground),
            )
            started_as = second_run.started_as
            declared_again = await _order_once(second_client, proving_ground)
            report = await second_run.finish()
            finished_lifecycle = report.lifecycle
            committed = [
                {"number": rec.number, "url": rec.url, "value": rec.value}
                async for rec in second_run.records(pages)
            ]
            await second_run.close()
            second_run = None
            await second_client.close()
            second_client = None

        await run.step(
            "Resume the run from its Checkpoint in the second home and let it finish",
            resume_in_second_home,
        )

        async def check_effect_journal() -> None:
            observations = await anyio.to_thread.run_sync(proving_ground.observations)
            effects = cast(
                "list[dict[str, Any]]",
                observations.get("effects", []),
            )
            order_count = sum(
                1 for effect in effects if effect.get("task") == ORDER_TASK
            )
            assert order_count == 1
            assert placed.get("answer") == "perform"
            assert migrated_stop_kind == "migrate"
            assert started_as == StartedAs.resumed
            assert declared_again.get("answer") == "journal"
            assert declared_again.get("output") == {"status": 200}
            assert finished_lifecycle == Lifecycle.finished

        await run.check(
            "The resumed run checked the order its Effect journal holds instead of "
            "placing it again",
            check_effect_journal,
        )

        await run.expect_task(
            "The oracle verifies the order was placed once",
            {"status": "success"},
        )

        async def check_no_duplicates() -> None:
            urls = {cast("str", r["url"]) for r in committed}
            numbers = [cast("int", r["number"]) for r in committed]
            expected_numbers = list(range(1, len(committed) + 1))
            assert len(at_migration) > 0
            assert len(at_migration) < len(committed)
            assert committed[: len(at_migration)] == at_migration
            assert len(urls) == len(committed)
            assert numbers == expected_numbers

        await run.check(
            "No Record is in the run's Dataset twice",
            check_no_duplicates,
        )

        await run.expect_task(
            "The oracle verifies the run's Records",
            {"status": "success", "records": _extract_products(committed)},
        )
    except BaseException:
        failed = True
        raise
    finally:
        if second_run is not None:
            await second_run.close()
        if second_client is not None:
            await second_client.close()
        if first_run is not None:
            await first_run.close()
        if first_client is not None:
            await first_client.close()
        if second_env is not None:
            env_to_close = second_env
            await anyio.to_thread.run_sync(lambda: env_to_close.close(failed=failed))

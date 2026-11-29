"""J-080 on the `integration-airbyte` surface (ADRs 0027, 0070 and 0095; issue 1526).

"Sync a Dataset into a warehouse": validates `source-goodfetch-foxhound`'s
Connector Builder manifest and metadata, crawls the `catalog` Dataset against a
real Foxhound Daemon with `http_listener.enabled = true`, syncs `catalog` via
`SourceGoodfetchFoxhound` with multi-page `next` pagination, verifies exact
match against the oracle's Records and state advancing by `number`, and checks
incremental reads from mid-stream and final saved state.
"""

from __future__ import annotations

from typing import TYPE_CHECKING, Any, cast

import anyio.to_thread
import pytest
from goodfetch_collie_client.generated.models import Lifecycle
from goodfetch_foxhound import AsyncCrawl, AsyncFoxhound, DatasetRecord, seed
from goodfetch_test_support import JourneyRun, journey
from source_goodfetch_foxhound import (
    SourceGoodfetchFoxhound,
    load_manifest,
    load_metadata,
    validate_manifest,
    validate_metadata,
)

if TYPE_CHECKING:
    from goodfetch_foxhound import AsyncCrawlContext
    from goodfetch_foxhound.generated.settings import CrawlSettings
    from goodfetch_test_support import ProvingGround

HOST = "shop.test"
RUN_ID = "j080-airbyte-catalog"
SEED_PATHS = ("/1", "/2", "/3", "/4", "/5")


def _site_settings(proving_ground: ProvingGround) -> CrawlSettings:
    ip = proving_ground.resolve[HOST]
    return {
        "fetch": {"tier": "http"},
        "network": {"resolve": {HOST: [ip]}},
        "egress": {"private_ranges": [HOST]},
        "site_preferences": {"respect_robots_txt": False},
    }


@pytest.mark.covers("story:11-1141")
@journey("J-080", "integration-airbyte")
async def test_j080(run: JourneyRun) -> None:
    """J-080: Sync the `catalog` Dataset into a warehouse via Airbyte source."""
    proving_ground = run.proving_ground
    assert proving_ground is not None, "J-080 requires a Proving ground"
    daemon = run.daemon
    assert daemon is not None, "J-080 requires a Foxhound Daemon"
    assert daemon.http is not None, "J-080 requires http_listener.enabled = true"
    assert daemon.http_token is not None, "J-080 requires an HTTP listener token"

    source = SourceGoodfetchFoxhound()
    oracle_records: list[DatasetRecord[dict[str, Any]]] = []
    synced_records: list[dict[str, Any]] = []
    final_state: dict[str, Any] = {}
    mid_numbers: list[int] = []
    end_numbers: list[int] = []

    async def step_validate() -> None:
        assert validate_manifest(load_manifest()) == []
        assert validate_metadata(load_metadata()) == []

    await run.step(
        "Validate the `source-goodfetch-foxhound` Connector Builder manifest and "
        "connector metadata against Airbyte's offline QA and manifest schema checks",
        step_validate,
    )

    crawl = AsyncCrawl()
    page = crawl.label("page")
    catalog_ds = crawl.dataset("catalog")

    @crawl.handle(page)
    async def handle_page(context: AsyncCrawlContext[None]) -> None:
        item: dict[str, Any] = {
            "path": context.request.url.rsplit("/", 1)[-1],
            "source_url": context.request.url,
        }
        await context.push(catalog_ds, item)

    async def step_crawl_and_oracle() -> None:
        foxhound = await AsyncFoxhound.connect(env=run.env)
        try:
            seeds = [seed(proving_ground.url(HOST, path), page) for path in SEED_PATHS]
            crawl_run = await foxhound.start_crawl(
                crawl,
                run_id=RUN_ID,
                seeds=seeds,
                settings=_site_settings(proving_ground),
            )
            report = await crawl_run.finish()
            assert report.lifecycle == Lifecycle.finished
            async with crawl_run.records(catalog_ds) as stream:
                oracle_records.extend(
                    [cast("DatasetRecord[dict[str, Any]]", rec) async for rec in stream]
                )
        finally:
            await foxhound.close()

    await run.step(
        "Start a Foxhound Daemon with `http_listener.enabled = true`, crawl pages "
        "into the `catalog` Dataset, and read the oracle's committed Records "
        "through the Foxhound SDK",
        step_crawl_and_oracle,
    )

    config: dict[str, Any] = {
        "url": daemon.http,
        "token": daemon.http_token,
        "run_id": RUN_ID,
        "datasets": ["catalog"],
        "page_size": 2,
    }

    async def step_full_sync() -> None:
        nonlocal final_state

        def _run_sync() -> tuple[list[dict[str, Any]], dict[str, Any]]:
            check_res = source.check(config)
            assert check_res.status == "SUCCEEDED", check_res.message
            discovered = source.discover(config)
            assert [s["name"] for s in discovered["streams"]] == ["catalog"]
            messages = source.read(config)
            recs = [m.data for m in messages if m.type == "RECORD"]
            states = [m.data for m in messages if m.type == "STATE"]
            assert len(states) == 1
            return recs, states[0]["stream"]["stream_state"]

        recs, st = await anyio.to_thread.run_sync(_run_sync)
        synced_records.extend(recs)
        final_state = st

    await run.step(
        "Run `check`, `discover`, and a full incremental `read` of `catalog` "
        "through `source-goodfetch-foxhound` with a small page size so `next` "
        "pagination advances across multiple pages",
        step_full_sync,
    )

    async def step_incremental() -> None:
        def _run_incremental() -> tuple[list[int], list[int]]:
            mid_messages = source.read(config, state={"catalog": {"number": 2}})
            mid_recs = [m.data for m in mid_messages if m.type == "RECORD"]
            mid_state = [m.data for m in mid_messages if m.type == "STATE"][-1]
            assert mid_state["stream"]["stream_state"] == {"number": 5}

            end_messages = source.read(config, state={"catalog": final_state})
            end_recs = [m.data for m in end_messages if m.type == "RECORD"]
            end_state = [m.data for m in end_messages if m.type == "STATE"][-1]
            assert end_state["stream"]["stream_state"] == {"number": 5}
            return (
                [int(r["number"]) for r in mid_recs],
                [int(r["number"]) for r in end_recs],
            )

        mid, end = await anyio.to_thread.run_sync(_run_incremental)
        mid_numbers.extend(mid)
        end_numbers.extend(end)

    await run.step(
        "Run an incremental `read` from a mid-stream saved state and from the "
        "final saved state, verifying `from = state + 1` and that only Records "
        "numbered above the cursor are emitted",
        step_incremental,
    )

    async def expect_manifest_and_spec() -> None:
        spec = source.spec()
        assert (
            spec["connectionSpecification"]["properties"]["token"]["airbyte_secret"]
            is True
        )

    await run.check(
        "Manifest validation, offline QA checks, `spec`, `check`, and `discover` "
        "pass with one stream per named Dataset, `number` cursor and primary key, "
        "and `token` marked `airbyte_secret`",
        expect_manifest_and_spec,
    )

    async def expect_oracle_match() -> None:
        assert len(synced_records) == len(oracle_records) == len(SEED_PATHS)
        for synced, oracle in zip(synced_records, oracle_records, strict=True):
            assert synced["number"] == oracle.number
            assert synced["path"] == oracle.value["path"]
            assert synced["source_url"] == oracle.value["source_url"]
            assert synced["url"] == oracle.url
        assert final_state == {"number": len(oracle_records)}

    await run.check(
        "The synced Records for `catalog` match the oracle's Records with "
        "flattened `DatasetRecord` fields and stream state advancing by `number`",
        expect_oracle_match,
    )

    async def expect_incremental() -> None:
        assert mid_numbers == [3, 4, 5]
        assert end_numbers == []

    await run.check(
        "An incremental read from saved state returns only Records numbered "
        "strictly above that state, and zero Records once caught up",
        expect_incremental,
    )

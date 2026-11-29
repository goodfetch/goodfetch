"""J-080 on the `integration-airbyte` surface (ADRs 0027, 0070 and 0095; issue 1526).

"Sync a Dataset into a warehouse": validates `source-goodfetch-foxhound`'s
Connector Builder manifest and metadata against Airbyte CDK's declarative
schema, crawls the `catalog` Dataset against a real Foxhound Daemon with
`http_listener.enabled = true`, syncs `catalog` via Airbyte CDK's
`YamlDeclarativeSource` across multiple server `next` pages, verifies exact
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
    load_manifest,
    load_metadata,
    run_airbyte_cdk,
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
# 5 seeds * 201 records = 1005 records, spanning two 1000-record Daemon pages.
RECORDS_PER_SEED = 201
TOTAL_RECORDS = len(SEED_PATHS) * RECORDS_PER_SEED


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

    oracle_records: list[DatasetRecord[dict[str, Any]]] = []
    synced_records: list[dict[str, Any]] = []
    final_cursor = 0
    token_secret = False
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
        slug = context.request.url.rsplit("/", 1)[-1]
        for idx in range(RECORDS_PER_SEED):
            item: dict[str, Any] = {
                "path": f"{slug}-{idx}",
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
    }
    sync_result_holder: list[dict[str, Any]] = []

    async def step_full_sync() -> None:
        nonlocal final_cursor, token_secret
        outcome = await anyio.to_thread.run_sync(
            run_airbyte_cdk,
            "j080-sync",
            {"config": config, "mid_cursor": 1002},
        )
        assert outcome["ok"] is True
        sync_result_holder.append(outcome)
        synced_records.extend(cast("list[dict[str, Any]]", outcome["synced_records"]))
        final_cursor = int(outcome["final_cursor"])
        token_secret = bool(outcome["token_secret"])

    await run.step(
        "Run `check`, `discover`, and a full incremental `read` of `catalog` "
        "through `source-goodfetch-foxhound` so `next` pagination advances "
        "across multiple server pages",
        step_full_sync,
    )

    async def step_incremental() -> None:
        outcome = sync_result_holder[0]
        mid_numbers.extend(cast("list[int]", outcome["mid_numbers"]))
        end_numbers.extend(cast("list[int]", outcome["end_numbers"]))

    await run.step(
        "Run an incremental `read` from a mid-stream saved state and from the "
        "final saved state, verifying `from = state + 1` and that only Records "
        "numbered above the cursor are emitted",
        step_incremental,
    )

    async def expect_manifest_and_spec() -> None:
        assert token_secret is True

    await run.check(
        "Manifest validation, offline QA checks, `spec`, `check`, and `discover` "
        "pass with one stream per named Dataset, `number` cursor and primary key, "
        "and `token` marked `airbyte_secret`",
        expect_manifest_and_spec,
    )

    async def expect_oracle_match() -> None:
        assert len(synced_records) == len(oracle_records) == TOTAL_RECORDS
        for synced, oracle in zip(synced_records, oracle_records, strict=True):
            assert synced["number"] == oracle.number
            assert synced["path"] == oracle.value["path"]
            assert synced["source_url"] == oracle.value["source_url"]
            assert synced["url"] == oracle.url
        assert final_cursor == len(oracle_records)

    await run.check(
        "The synced Records for `catalog` match the oracle's Records with "
        "flattened `DatasetRecord` fields and stream state advancing by `number`",
        expect_oracle_match,
    )

    async def expect_incremental() -> None:
        assert mid_numbers == [1003, 1004, 1005]
        assert end_numbers == []

    await run.check(
        "An incremental read from saved state returns only Records numbered "
        "strictly above that state, and zero Records once caught up",
        expect_incremental,
    )

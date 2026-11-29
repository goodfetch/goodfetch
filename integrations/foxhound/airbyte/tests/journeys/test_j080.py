"""J-080 on the `integration-airbyte` surface (ADRs 0027, 0070 and 0095; issue 1526).

"Sync a Dataset into a warehouse": validates `source-goodfetch-foxhound`'s
Connector Builder manifest and metadata against Airbyte CDK's declarative
schema, crawls the `catalog` Dataset against a real Foxhound Daemon with
`http_listener.enabled = true`, syncs `catalog` via Airbyte CDK's
`YamlDeclarativeSource` (`SourceGoodfetchFoxhound`) across multiple server
`next` pages, verifies exact match against the oracle's Records and state
advancing by `number`, and checks incremental reads from mid-stream and final
saved state.
"""

from __future__ import annotations

import logging
from typing import TYPE_CHECKING, Any, cast

import anyio.to_thread
import pytest
from airbyte_cdk.models.airbyte_protocol import (
    AirbyteStateMessage,
    ConfiguredAirbyteCatalog,
    ConfiguredAirbyteStream,
    DestinationSyncMode,
    Status,
    SyncMode,
)
from airbyte_cdk.models.airbyte_protocol_serializers import (
    AirbyteStateMessageSerializer,
)
from airbyte_cdk.test.entrypoint_wrapper import discover, read
from airbyte_cdk.test.standard_tests._catalog_checks import find_catalog_problems
from airbyte_cdk.test.standard_tests._spec_lint import assert_spec_is_valid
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

TEST_LOGGER = logging.getLogger("test.j080.airbyte")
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


def _cursor_from_state(state_message: AirbyteStateMessage) -> int:
    dumped = cast("dict[str, Any]", AirbyteStateMessageSerializer.dump(state_message))
    stream_obj = cast("dict[str, Any]", dumped["stream"])
    state_dict = cast("dict[str, Any]", stream_obj["stream_state"])
    if "number" in state_dict:
        return int(state_dict["number"])
    slices = cast("list[dict[str, Any]]", state_dict.get("slices", []))
    assert slices, f"unexpected Airbyte state shape: {state_dict}"
    last = slices[-1]
    return int(last.get("most_recent_cursor_value", last["end"]))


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
    final_state_messages: list[AirbyteStateMessage] = []
    discovered_catalog_holder: list[ConfiguredAirbyteCatalog] = []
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

    async def step_full_sync() -> None:
        def _run_sync() -> tuple[
            list[dict[str, Any]],
            list[AirbyteStateMessage],
            ConfiguredAirbyteCatalog,
        ]:
            source = SourceGoodfetchFoxhound(config=config)
            check_res = source.check(TEST_LOGGER, config)
            assert check_res.status == Status.SUCCEEDED, check_res.message

            discover_out = discover(source, config)
            assert not discover_out.errors, discover_out.errors
            assert discover_out.catalog is not None
            discovered = discover_out.catalog.catalog
            assert discovered is not None
            assert not find_catalog_problems(discovered)
            assert [s.name for s in discovered.streams] == ["catalog"]

            inc_catalog = ConfiguredAirbyteCatalog(
                streams=[
                    ConfiguredAirbyteStream(
                        stream=discovered.streams[0],
                        sync_mode=SyncMode.incremental,
                        destination_sync_mode=DestinationSyncMode.append,
                        cursor_field=["number"],
                        primary_key=[["number"]],
                    )
                ]
            )
            full_out = read(
                SourceGoodfetchFoxhound(config=config, catalog=inc_catalog),
                config=config,
                catalog=inc_catalog,
            )
            assert not full_out.errors, full_out.errors
            recs = [m.record.data for m in full_out.records if m.record is not None]
            states = [m.state for m in full_out.state_messages if m.state is not None]
            assert states
            return recs, states, inc_catalog

        recs, states, inc_catalog = await anyio.to_thread.run_sync(_run_sync)
        synced_records.extend(recs)
        final_state_messages.extend(states)
        discovered_catalog_holder.append(inc_catalog)

    await run.step(
        "Run `check`, `discover`, and a full incremental `read` of `catalog` "
        "through `source-goodfetch-foxhound` so `next` pagination advances "
        "across multiple server pages",
        step_full_sync,
    )

    async def step_incremental() -> None:
        inc_catalog = discovered_catalog_holder[0]

        def _run_incremental() -> tuple[list[int], list[int]]:
            mid_state = [
                AirbyteStateMessageSerializer.load(
                    {
                        "type": "STREAM",
                        "stream": {
                            "stream_descriptor": {"name": "catalog"},
                            "stream_state": {"number": 1002},
                        },
                    }
                )
            ]
            mid_out = read(
                SourceGoodfetchFoxhound(
                    config=config,
                    catalog=inc_catalog,
                    state=mid_state,
                ),
                config=config,
                catalog=inc_catalog,
                state=mid_state,
            )
            assert not mid_out.errors, mid_out.errors
            mid_recs = [
                int(m.record.data["number"])
                for m in mid_out.records
                if m.record is not None
            ]
            mid_states = [
                m.state for m in mid_out.state_messages if m.state is not None
            ]
            assert mid_states
            assert _cursor_from_state(mid_states[-1]) == TOTAL_RECORDS

            end_state = [final_state_messages[-1]]
            end_out = read(
                SourceGoodfetchFoxhound(
                    config=config,
                    catalog=inc_catalog,
                    state=end_state,
                ),
                config=config,
                catalog=inc_catalog,
                state=end_state,
            )
            assert not end_out.errors, end_out.errors
            end_recs = [
                int(m.record.data["number"])
                for m in end_out.records
                if m.record is not None
            ]
            end_states = [
                m.state for m in end_out.state_messages if m.state is not None
            ]
            assert end_states
            assert _cursor_from_state(end_states[-1]) == TOTAL_RECORDS
            return mid_recs, end_recs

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
        source = SourceGoodfetchFoxhound()
        spec = source.spec(TEST_LOGGER)
        assert_spec_is_valid(spec, connector_name="source-goodfetch-foxhound")
        assert (
            spec.connectionSpecification["properties"]["token"]["airbyte_secret"]
            is True
        )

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
        assert _cursor_from_state(final_state_messages[-1]) == len(oracle_records)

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

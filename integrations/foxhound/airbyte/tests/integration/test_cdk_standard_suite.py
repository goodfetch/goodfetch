"""Airbyte CDK standard suite against a real Foxhound Daemon HTTP listener (#1526).

Exercises `spec`, `check` (valid token, refused wrong token, invalid config),
`discover`, multi-page `read` (`next` pagination across the Daemon's 1000-record
page ceiling), envelope-key protection, incremental `read` from saved state, and
future-state reads through `airbyte_cdk.test.entrypoint_wrapper` and
`airbyte_cdk.test.standard_tests` against a real Foxhound Daemon started with
`http_listener.enabled = true`.
"""

from __future__ import annotations

import logging
import os
from pathlib import Path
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
    Type,
)
from airbyte_cdk.models.airbyte_protocol_serializers import (
    AirbyteStateMessageSerializer,
)
from airbyte_cdk.test.entrypoint_wrapper import discover, read
from airbyte_cdk.test.standard_tests._catalog_checks import find_catalog_problems
from airbyte_cdk.test.standard_tests._future_state import assert_future_state_read
from airbyte_cdk.test.standard_tests._spec_lint import (
    assert_no_secrets_in_output,
    assert_spec_is_valid,
)
from goodfetch_collie_client.generated.models import Lifecycle
from goodfetch_foxhound import AsyncCrawl, AsyncFoxhound, seed
from goodfetch_test_support import Product, TestEnv
from source_goodfetch_foxhound import SourceGoodfetchFoxhound

if TYPE_CHECKING:
    from goodfetch_foxhound import AsyncCrawlContext
    from goodfetch_foxhound.generated.settings import CrawlSettings
    from goodfetch_test_support import ProvingGround

pytestmark = pytest.mark.anyio

TEST_LOGGER = logging.getLogger("test.source_goodfetch_foxhound.cdk_suite")
HOST = "shop.test"
RUN_ID = "cdk-suite-1526"
SEED_PATHS = ("/1", "/2", "/3", "/4", "/5")
# 5 seeds * 201 records = 1005 records, exceeding the Daemon's 1000-record page
# ceiling so `read` must follow `next: 1001` across two HTTP pages.
RECORDS_PER_SEED = 201
TOTAL_CATALOG_RECORDS = len(SEED_PATHS) * RECORDS_PER_SEED


def _site_settings(proving_ground: ProvingGround) -> CrawlSettings:
    ip = proving_ground.resolve[HOST]
    return {
        "fetch": {"tier": "http"},
        "network": {"resolve": {HOST: [ip]}},
        "egress": {"private_ranges": [HOST]},
        "site_preferences": {"respect_robots_txt": False},
    }


def _configured_catalog(
    catalog_streams: list[Any],
    *,
    sync_mode: SyncMode,
    selected: set[str] | None = None,
) -> ConfiguredAirbyteCatalog:
    return ConfiguredAirbyteCatalog(
        streams=[
            ConfiguredAirbyteStream(
                stream=stream,
                sync_mode=sync_mode,
                destination_sync_mode=DestinationSyncMode.append,
                cursor_field=["number"],
                primary_key=[["number"]],
            )
            for stream in catalog_streams
            if selected is None or stream.name in selected
        ]
    )


def _cursor_from_state_message(state_message: AirbyteStateMessage) -> int:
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
async def test_cdk_standard_suite_against_real_foxhound_daemon() -> None:
    """Run Airbyte CDK spec/check/discover/read/incremental/future-state checks."""
    env = TestEnv.open(
        "test_cdk_standard_suite_against_real_foxhound_daemon",
        os.environ,
        proving_ground_seed=1526,
        daemon=Product.FOXHOUND,
        http_listener=True,
    )
    failed = True
    try:
        proving_ground = env.proving_ground
        assert proving_ground is not None
        assert env.daemon is not None
        assert env.daemon.http is not None
        assert env.daemon.http_token is not None

        crawl = AsyncCrawl()
        page = crawl.label("page")
        catalog_ds = crawl.dataset("catalog")
        reviews_ds = crawl.dataset("reviews")

        @crawl.handle(page)
        async def handle_page(context: AsyncCrawlContext[None]) -> None:
            slug = context.request.url.rsplit("/", 1)[-1]
            # Include colliding envelope keys in `value` on the first item of each
            # page to verify `RemoveFields` + `DpathFlattenFields` protect all 5
            # envelope keys end-to-end against the real Daemon.
            for idx in range(RECORDS_PER_SEED):
                item: dict[str, Any] = {"sku": f"SKU-{slug}-{idx}"}
                if idx == 0:
                    item.update(
                        {
                            "url": "http://spoofed-in-value.invalid/bad",
                            "number": 999_999,
                            "request_id": "spoofed-request",
                            "committed_at": "1970-01-01T00:00:00Z",
                            "provenance": {"fetch_tier": "spoofed"},
                        }
                    )
                await context.push(catalog_ds, item)
            if slug in {"1", "2"}:
                review_item: dict[str, Any] = {"sku": f"SKU-{slug}", "rating": 5}
                await context.push(reviews_ds, review_item)

        foxhound = await AsyncFoxhound.connect(env=env.env)
        try:
            seeds = [seed(proving_ground.url(HOST, p), page) for p in SEED_PATHS]
            crawl_run = await foxhound.start_crawl(
                crawl,
                run_id=RUN_ID,
                seeds=seeds,
                settings=_site_settings(proving_ground),
            )
            report = await crawl_run.finish()
            assert report.lifecycle == Lifecycle.finished
        finally:
            await foxhound.close()

        config: dict[str, Any] = {
            "url": env.daemon.http,
            "token": env.daemon.http_token,
            "run_id": RUN_ID,
            "datasets": ["catalog", "reviews"],
        }

        def _run_cdk_suite() -> None:
            source = SourceGoodfetchFoxhound(config=config)

            # 1. `spec` passes Airbyte's credential-free spec lint.
            spec = source.spec(TEST_LOGGER)
            assert_spec_is_valid(spec, connector_name="source-goodfetch-foxhound")

            # 2. `check` succeeds with valid token and fails on wrong token / 404 Run.
            ok_status = source.check(TEST_LOGGER, config)
            assert ok_status.status == Status.SUCCEEDED, ok_status.message

            bad_token_cfg = {**config, "token": "wrong-bearer-token"}
            bad_status = SourceGoodfetchFoxhound(config=bad_token_cfg).check(
                TEST_LOGGER, bad_token_cfg
            )
            assert bad_status.status == Status.FAILED

            bad_run_cfg = {**config, "run_id": "nonexistent-run-1526"}
            bad_run_status = SourceGoodfetchFoxhound(config=bad_run_cfg).check(
                TEST_LOGGER, bad_run_cfg
            )
            assert bad_run_status.status == Status.FAILED

            # 3. `discover` passes Airbyte's `CATALOG_CHECKS` for dynamic datasets.
            discover_out = discover(source, config)
            assert not discover_out.errors, discover_out.errors
            assert discover_out.catalog is not None
            discovered_catalog = discover_out.catalog.catalog
            assert discovered_catalog is not None
            assert not find_catalog_problems(discovered_catalog)
            assert [s.name for s in discovered_catalog.streams] == [
                "catalog",
                "reviews",
            ]
            assert_no_secrets_in_output(
                discover_out,
                config=config,
                spec=spec,
                verb="discover",
                connector_name="source-goodfetch-foxhound",
            )

            # 4. Full `read` of both dynamic datasets across multiple `next` pages.
            full_catalog = _configured_catalog(
                discovered_catalog.streams,
                sync_mode=SyncMode.full_refresh,
            )
            full_out = read(
                SourceGoodfetchFoxhound(config=config, catalog=full_catalog),
                config=config,
                catalog=full_catalog,
            )
            assert not full_out.errors, full_out.errors
            assert_no_secrets_in_output(
                full_out,
                config=config,
                spec=spec,
                verb="read",
                connector_name="source-goodfetch-foxhound",
            )

            catalog_records = [
                m.record.data
                for m in full_out.records
                if m.record is not None and m.record.stream == "catalog"
            ]
            review_records = [
                m.record.data
                for m in full_out.records
                if m.record is not None and m.record.stream == "reviews"
            ]
            assert [r["number"] for r in catalog_records] == list(
                range(1, TOTAL_CATALOG_RECORDS + 1)
            )
            assert [r["number"] for r in review_records] == [1, 2]

            first_record = catalog_records[0]
            assert first_record["sku"].startswith("SKU-")
            assert first_record["url"].startswith(f"http://{HOST}:")
            assert first_record["request_id"] != "spoofed-request"
            assert first_record["committed_at"] != "1970-01-01T00:00:00Z"
            assert isinstance(first_record["provenance"], dict)
            provenance = cast("dict[str, Any]", first_record["provenance"])
            assert provenance.get("fetch_tier") != "spoofed"
            assert "value" not in first_record

            catalog_states = [
                m.state
                for m in full_out.state_messages
                if m.state is not None
                and m.state.stream is not None
                and m.state.stream.stream_descriptor.name == "catalog"
            ]
            assert catalog_states
            assert _cursor_from_state_message(catalog_states[-1]) == (
                TOTAL_CATALOG_RECORDS
            )

            # 5. Incremental `read` from saved state (`number: 1002`): only 1003..1005.
            inc_catalog = _configured_catalog(
                discovered_catalog.streams,
                sync_mode=SyncMode.incremental,
                selected={"catalog"},
            )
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
            mid_numbers = [
                m.record.data["number"] for m in mid_out.records if m.record is not None
            ]
            assert mid_numbers == [1003, 1004, 1005]
            assert mid_out.state_messages
            assert mid_out.state_messages[-1].state is not None
            assert _cursor_from_state_message(mid_out.state_messages[-1].state) == (
                TOTAL_CATALOG_RECORDS
            )

            # 6. Incremental `read` from emitted Airbyte state is caught up (0 recs).
            emitted_state = [
                m.state for m in mid_out.state_messages if m.state is not None
            ][-1:]
            caught_up_out = read(
                SourceGoodfetchFoxhound(
                    config=config,
                    catalog=inc_catalog,
                    state=emitted_state,
                ),
                config=config,
                catalog=inc_catalog,
                state=emitted_state,
            )
            assert not caught_up_out.errors, caught_up_out.errors
            assert caught_up_out.records == []
            assert caught_up_out.state_messages

            # 7. Future-state read passes Airbyte's `assert_future_state_read`.
            future_state = [
                AirbyteStateMessageSerializer.load(
                    {
                        "type": "STREAM",
                        "stream": {
                            "stream_descriptor": {"name": "catalog"},
                            "stream_state": {"number": 999_999},
                        },
                    }
                )
            ]
            future_out = read(
                SourceGoodfetchFoxhound(
                    config=config,
                    catalog=inc_catalog,
                    state=future_state,
                ),
                config=config,
                catalog=inc_catalog,
                state=future_state,
            )
            assert not future_out.errors, future_out.errors
            assert_future_state_read(
                records=iter(m for m in future_out.records if m.type == Type.RECORD),
                state_messages=future_out.state_messages,
                catalog=inc_catalog,
                display_path=Path("inline-future-state"),
            )

        await anyio.to_thread.run_sync(_run_cdk_suite)
        failed = False
    finally:
        env.close(failed=failed)

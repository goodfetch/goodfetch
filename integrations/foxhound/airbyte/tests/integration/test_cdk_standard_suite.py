"""Airbyte CDK standard suite against a real Foxhound Daemon HTTP listener (#1526).

Exercises `spec`, `check` (valid token, refused wrong token, 404 Run),
`discover`, multi-page `read` (`next` pagination across the Daemon's 1000-record
page ceiling), envelope-key protection, incremental `read` from saved state, and
future-state reads through the isolated `airbyte-cdk==7.49.0` runtime against a
real Foxhound Daemon started with `http_listener.enabled = true`.
"""

from __future__ import annotations

import os
from typing import TYPE_CHECKING, Any

import anyio.to_thread
import pytest
from goodfetch_collie_client.generated.models import Lifecycle
from goodfetch_foxhound import AsyncCrawl, AsyncFoxhound, seed
from goodfetch_test_support import Product, TestEnv
from source_goodfetch_foxhound import run_airbyte_cdk

if TYPE_CHECKING:
    from goodfetch_foxhound import AsyncCrawlContext
    from goodfetch_foxhound.generated.settings import CrawlSettings
    from goodfetch_test_support import ProvingGround

pytestmark = pytest.mark.anyio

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
        outcome = await anyio.to_thread.run_sync(
            run_airbyte_cdk,
            "cdk-suite",
            {
                "config": config,
                "host": HOST,
                "total_catalog_records": TOTAL_CATALOG_RECORDS,
                "mid_cursor": 1002,
            },
        )
        assert outcome["ok"] is True
        assert outcome["catalog_count"] == TOTAL_CATALOG_RECORDS
        assert outcome["reviews_count"] == 2
        assert outcome["mid_numbers"] == [1003, 1004, 1005]
        failed = False
    finally:
        env.close(failed=failed)

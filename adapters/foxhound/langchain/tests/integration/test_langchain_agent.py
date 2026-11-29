"""Integration tests for `goodfetch-foxhound-langchain` against Attached Foxhound."""

from __future__ import annotations

import json
from typing import TYPE_CHECKING, Any

import pytest
from goodfetch_foxhound import Foxhound
from goodfetch_foxhound_langchain import foxhound_tools
from goodfetch_test_support import Product

if TYPE_CHECKING:
    from goodfetch_test_support import ProvingGround


@pytest.fixture
def proving_ground_seed() -> int:
    """Seed for the Proving ground used by Foxhound adapter integration tests."""
    return 1522


@pytest.mark.covers("adapter:langchain", "story:11-1137")
@pytest.mark.parametrize("product", [Product.FOXHOUND])
def test_foxhound_langchain_starts_crawl_and_reads_records(
    env: dict[str, str],
    proving_ground: ProvingGround,
    product: Product,
) -> None:
    """Starts a code-free crawl and reads its Records through `foxhound_tools`."""
    assert product is Product.FOXHOUND
    host = "shop.test"
    seed_url = proving_ground.url(host, "/1")
    ip = proving_ground.resolve[host]

    with Foxhound.connect(env=env) as foxhound:
        tools = {t.name: t for t in foxhound_tools(foxhound, profile="crawl")}

        start_raw = tools["crawl_start"].invoke(
            {
                "run_id": "langchain-py-crawl-1522",
                "seeds": [{"url": seed_url, "label": "page"}],
                "extraction": {
                    "formats": {"markdown": True},
                    "follow": "none",
                },
                "settings": {
                    "fetch": {"tier": "http"},
                    "network": {"resolve": {host: [ip]}},
                    "egress": {"private_ranges": [host]},
                    "site_preferences": {"respect_robots_txt": False},
                },
            }
        )
        started: dict[str, Any] = json.loads(str(start_raw))
        assert started["ok"] is True, started
        run_id = str(started["result"]["run_id"])

        finish_raw = tools["run_finish"].invoke({"run_id": run_id})
        finished: dict[str, Any] = json.loads(str(finish_raw))
        assert finished["ok"] is True, finished

        records_raw = tools["run_records"].invoke(
            {"run_id": run_id, "dataset": "pages"}
        )
        paged: dict[str, Any] = json.loads(str(records_raw))
        assert paged["ok"] is True, paged
        assert len(paged["result"]["records"]) == 1

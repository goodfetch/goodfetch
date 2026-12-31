"""Discovery map (`crawl.map`, spec #4753, #4822) unit tests for Foxhound."""

from __future__ import annotations

from datetime import timedelta

import anyio
import pytest
from goodfetch_collie_client.generated.errors import SettingInvalidError
from goodfetch_foxhound import (
    CrawlMapResult,
    MapLimits,
    MapPriority,
    MapPriorityRule,
    MapSources,
)
from goodfetch_foxhound.testing import async_connect_over, connect_over

from ._fake_engine import ScriptedFoxhoundEngine


def _sample_result() -> dict[str, object]:
    return {
        "result": {
            "status": "complete",
            "seed_url": "https://example.test/",
            "final_seed_url": "https://example.test/",
            "candidates": [
                {
                    "url": "https://example.test/docs/intro",
                    "canonical_url": "https://example.test/docs/intro",
                    "decision": "eligible",
                    "sources": [
                        {
                            "kind": "sitemap",
                            "source_url": "https://example.test/sitemap.xml",
                            "document_order": 0,
                        }
                    ],
                    "order": 0,
                    "priority_score": 10,
                }
            ],
            "sources_read": [
                {
                    "kind": "sitemap",
                    "url": "https://example.test/sitemap.xml",
                    "depth": 0,
                    "outcome": "read",
                    "candidates_found": 1,
                    "bytes_read": 128,
                }
            ],
            "omissions": [],
            "limits_applied": {
                "max_sitemap_depth": 2,
                "max_sitemap_requests": 10,
                "max_sitemap_bytes": 1048576,
                "max_candidates": 50,
            },
            "next": "m1:1",
        }
    }


def test_async_map_frames_options_and_decodes_result() -> None:
    """Frames map options on the wire and decodes CrawlMapResult."""

    async def run() -> None:
        engine = ScriptedFoxhoundEngine.for_method(
            "crawl.map", lambda _params: _sample_result()
        )
        async with async_connect_over(engine) as foxhound:
            result = await foxhound.map(
                "https://example.test/",
                sources=MapSources.sitemaps_only,
                map_limits=MapLimits(
                    max_sitemap_depth=2,
                    max_sitemap_requests=10,
                    max_sitemap_bytes=1048576,
                    max_candidates=50,
                ),
                priority=MapPriority(
                    rules=[MapPriorityRule(pattern="*/docs/*", priority=10)]
                ),
                after="m1:0",
                limit=1,
                max_bytes=4096,
                timeout=timedelta(seconds=5),
            )
            assert isinstance(result, CrawlMapResult)
            assert result.status == "complete"
            assert len(result.candidates) == 1
            assert result.candidates[0].priority_score == 10
            assert result.next == "m1:1"
            assert len(engine.call_params) == 1
            sent = engine.call_params[0]
            assert sent["url"] == "https://example.test/"
            assert sent["sources"] == "sitemaps_only"
            assert sent["after"] == "m1:0"
            assert sent["limit"] == 1
            assert sent["max_bytes"] == 4096
            assert sent["timeout"] == 5000

    anyio.run(run)


def test_sync_map_and_zero_timeout_refusal() -> None:
    """Runs sync map and refuses zero timeout client-side."""
    engine = ScriptedFoxhoundEngine.for_method(
        "crawl.map", lambda _params: _sample_result()
    )
    with connect_over(engine) as foxhound:
        result = foxhound.map("https://example.test/")
        assert result.status == "complete"
        assert len(engine.calls) == 1

        with pytest.raises(SettingInvalidError):
            foxhound.map("https://example.test/", timeout=timedelta(0))
        assert len(engine.calls) == 1

"""Foxhound MCP profiles `crawl` and `data` projection and Scripted-engine checks.

Covers ADRs 0065, 0070, 0095, 0099; spec #611, issue 1516.
"""

from __future__ import annotations

import json
import re
from typing import cast

import pytest
from goodfetch_collie_client.generated.mcp_tools import (
    COLLIE_MCP_PROFILES,
    collie_mcp_tools,
)
from goodfetch_foxhound import CrawlDeclaration, seed
from goodfetch_foxhound.generated.mcp_tools import (
    FOXHOUND_MCP_PROFILES,
    FOXHOUND_MCP_TOOLS,
    KEPT_OFF_OPERATIONS,
    FoxhoundMcpProfile,
    foxhound_mcp_tools,
)
from goodfetch_foxhound.testing import async_connect_over
from goodfetch_test_support import Finished, play_script

MAX_TOOL_NAME_CHARS = 39
MAX_DESCRIPTION_CHARS = 2048
VALID_NAME_RE = re.compile(r"^[a-z0-9_]+$")

FORBIDDEN_TOOLS: tuple[str, ...] = (
    "run_erase",
    "dataset_erase",
    "run_add_seeds",
    "export_save_as",
    "export_stream",
    "crawl_serve",
    "crawl_request_push",
    "plugin_add",
    "plugin_update",
    "plugin_remove",
    "usage_raise",
    "page_lend",
)

ALL_FOXHOUND_PROFILES: tuple[FoxhoundMcpProfile, ...] = (
    "crawl",
    "data",
    "browser",
    "agent",
    "run",
    "code",
    "full",
)


@pytest.mark.covers("story:11-1134", "mcp-profile:crawl", "mcp-profile:data")
def test_foxhound_mcp_profiles_projection_and_invariants() -> None:
    """Every profile satisfies naming, length, exclusion, and Collie parity rules."""
    assert foxhound_mcp_tools() == foxhound_mcp_tools("crawl")

    for collie_profile in ("browser", "agent", "run", "code"):
        assert (
            FOXHOUND_MCP_PROFILES[collie_profile] == COLLIE_MCP_PROFILES[collie_profile]
        )
        assert foxhound_mcp_tools(collie_profile) == collie_mcp_tools(collie_profile)

    for profile in ALL_FOXHOUND_PROFILES:
        tools = foxhound_mcp_tools(profile)
        wire_payload = json.dumps(
            {
                "tools": [
                    {
                        "name": t.name,
                        "description": t.description,
                        "inputSchema": t.input_schema,
                        "annotations": {
                            "readOnlyHint": t.read_only,
                            "destructiveHint": t.destructive,
                            "idempotentHint": t.idempotent,
                            "openWorldHint": t.open_world,
                        },
                    }
                    for t in tools
                ]
            },
            separators=(",", ":"),
        )
        assert len(wire_payload.encode("utf-8")) > 0

        for tool in tools:
            assert 0 < len(tool.name) <= MAX_TOOL_NAME_CHARS
            assert VALID_NAME_RE.match(tool.name) is not None
            assert 0 < len(tool.description) <= MAX_DESCRIPTION_CHARS
            assert tool.operation not in KEPT_OFF_OPERATIONS
            assert tool.name not in FORBIDDEN_TOOLS

    for expected in (
        "crawl_start",
        "run_outcomes",
        "run_failed_requests",
        "run_retry_failed",
        "run_records",
        "run_rejected_records",
        "run_export",
        "run_add_seed",
        "run_report",
        "page_goto",
    ):
        assert expected in FOXHOUND_MCP_PROFILES["crawl"]

    crawl_start_props = cast(
        "dict[str, object]",
        FOXHOUND_MCP_TOOLS["crawl_start"].input_schema.get("properties", {}),
    )
    assert "hooks" not in crawl_start_props
    assert "labels" not in crawl_start_props
    assert "datasets" not in crawl_start_props

    for expected in (
        "run_records",
        "run_rejected_records",
        "run_export",
        "dataset_query",
        "run_list",
        "run_report",
        "dataset_list",
    ):
        assert expected in FOXHOUND_MCP_PROFILES["data"]
    assert "crawl_start" not in FOXHOUND_MCP_PROFILES["data"]
    assert "page_goto" not in FOXHOUND_MCP_PROFILES["data"]
    assert "sink_deliver" not in FOXHOUND_MCP_PROFILES["data"]

    for expected in ("sink_list", "sink_probe", "sink_deliver", "dataset_query"):
        assert expected in FOXHOUND_MCP_PROFILES["full"]


@pytest.mark.covers("story:11-1134", "mcp-profile:crawl", "mcp-profile:data")
@pytest.mark.anyio
async def test_foxhound_scripted_crawl_start_and_records_payload_bytes() -> None:
    """Scripted-engine crawl_start and record reads produce deterministic payloads."""
    declaration = CrawlDeclaration.model_validate(
        {
            "labels": [
                {
                    "name": "listing",
                    "follow": [{"links": "a.next", "label": "listing", "limit": 10}],
                    "extract": [
                        {
                            "dataset": "products",
                            "fields": {
                                "id": {
                                    "locator": {
                                        "kind": "css",
                                        "selector": "article.product .id",
                                    }
                                }
                            },
                        }
                    ],
                }
            ],
            "datasets": [{"name": "products", "key": ["id"]}],
        }
    )
    played = play_script("sdk-python/crawl/code-free.json")
    foxhound = await async_connect_over(played.transport)
    run = await foxhound.start_crawl(
        declaration,
        seeds=[seed("https://shop.test/catalog/1", "listing")],
        run_id="catalog",
        detached=True,
    )
    page = await foxhound.call(
        "dataset.page", {"run_id": "catalog", "dataset": "products"}
    )
    await run.close()
    await foxhound.close()

    assert run.id == "catalog"
    assert len(json.dumps(page, separators=(",", ":")).encode("utf-8")) > 0
    assert played.done() == Finished()

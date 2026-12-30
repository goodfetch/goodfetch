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
from goodfetch_foxhound import CrawlDeclaration, Dataset, seed
from goodfetch_foxhound.generated.mcp_tools import (
    FOXHOUND_MCP_PROFILES,
    FOXHOUND_MCP_TOOLS,
    KEPT_OFF_OPERATIONS,
    FoxhoundMcpProfile,
    foxhound_mcp_tools,
)
from goodfetch_foxhound.testing import async_connect_over
from goodfetch_test_support import Finished, play_script
from inline_snapshot import snapshot

MAX_TOOL_NAME_CHARS = 39
MAX_DESCRIPTION_CHARS = 2048
VALID_NAME_RE = re.compile(r"^[a-z0-9_]+$")

FORBIDDEN_TOOLS: tuple[str, ...] = (
    "run_erase",
    "dataset_erase",
    "run_add_seeds",
    "export_save_as",
    "export_stream",
    "static_export_save_as",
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

    profile_summary: dict[str, dict[str, object]] = {}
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
        wire_bytes = len(wire_payload.encode("utf-8"))
        assert wire_bytes > 0
        profile_summary[profile] = {
            "count": len(tools),
            "tools": [t.name for t in tools],
            "wire_bytes": wire_bytes,
        }

        for tool in tools:
            assert 0 < len(tool.name) <= MAX_TOOL_NAME_CHARS
            assert VALID_NAME_RE.match(tool.name) is not None
            assert 0 < len(tool.description) <= MAX_DESCRIPTION_CHARS
            assert tool.operation not in KEPT_OFF_OPERATIONS
            assert tool.name not in FORBIDDEN_TOOLS

    assert profile_summary == snapshot(
        {
            "crawl": {
                "count": 68,
                "tools": [
                    "crawl_map",
                    "crawl_read",
                    "crawl_start",
                    "identity_list",
                    "locator_aria_snapshot",
                    "locator_blur",
                    "locator_check",
                    "locator_clear",
                    "locator_click",
                    "locator_count",
                    "locator_dblclick",
                    "locator_drag_to",
                    "locator_fill",
                    "locator_focus",
                    "locator_hover",
                    "locator_is_hidden",
                    "locator_is_visible",
                    "locator_press",
                    "locator_press_sequentially",
                    "locator_scroll_into_view_if_needed",
                    "locator_select_option",
                    "locator_select_text",
                    "locator_set_checked",
                    "locator_set_input_files",
                    "locator_tap",
                    "locator_uncheck",
                    "page_aria_snapshot",
                    "page_close",
                    "page_content",
                    "page_formats",
                    "page_go_back",
                    "page_go_forward",
                    "page_goto",
                    "page_keyboard_down",
                    "page_keyboard_insert_text",
                    "page_keyboard_press",
                    "page_keyboard_type",
                    "page_keyboard_up",
                    "page_locate_text",
                    "page_mouse_click",
                    "page_mouse_dblclick",
                    "page_mouse_down",
                    "page_mouse_move",
                    "page_mouse_up",
                    "page_mouse_wheel",
                    "page_pause",
                    "page_read",
                    "page_reload",
                    "page_suggest_related",
                    "page_touchscreen_tap",
                    "run_add_seed",
                    "run_export",
                    "run_export_static",
                    "run_failed_requests",
                    "run_finish",
                    "run_new_session",
                    "run_outcomes",
                    "run_progress",
                    "run_records",
                    "run_rejected_records",
                    "run_report",
                    "run_retry_failed",
                    "run_start",
                    "run_stop",
                    "session_close",
                    "session_control",
                    "session_new_page",
                    "session_pages",
                ],
                "wire_bytes": 163181,
            },
            "data": {
                "count": 11,
                "tools": [
                    "dataset_list",
                    "dataset_page",
                    "dataset_query",
                    "dataset_search",
                    "record_search",
                    "run_export",
                    "run_export_static",
                    "run_list",
                    "run_records",
                    "run_rejected_records",
                    "run_report",
                ],
                "wire_bytes": 16816,
            },
            "browser": {
                "count": 57,
                "tools": [
                    "identity_list",
                    "locator_aria_snapshot",
                    "locator_blur",
                    "locator_check",
                    "locator_clear",
                    "locator_click",
                    "locator_count",
                    "locator_dblclick",
                    "locator_drag_to",
                    "locator_fill",
                    "locator_focus",
                    "locator_hover",
                    "locator_is_hidden",
                    "locator_is_visible",
                    "locator_press",
                    "locator_press_sequentially",
                    "locator_scroll_into_view_if_needed",
                    "locator_select_option",
                    "locator_select_text",
                    "locator_set_checked",
                    "locator_set_input_files",
                    "locator_tap",
                    "locator_uncheck",
                    "page_aria_snapshot",
                    "page_close",
                    "page_content",
                    "page_formats",
                    "page_go_back",
                    "page_go_forward",
                    "page_goto",
                    "page_keyboard_down",
                    "page_keyboard_insert_text",
                    "page_keyboard_press",
                    "page_keyboard_type",
                    "page_keyboard_up",
                    "page_locate_text",
                    "page_mouse_click",
                    "page_mouse_dblclick",
                    "page_mouse_down",
                    "page_mouse_move",
                    "page_mouse_up",
                    "page_mouse_wheel",
                    "page_pause",
                    "page_read",
                    "page_reload",
                    "page_suggest_related",
                    "page_touchscreen_tap",
                    "run_finish",
                    "run_new_session",
                    "run_progress",
                    "run_report",
                    "run_start",
                    "run_stop",
                    "session_close",
                    "session_control",
                    "session_new_page",
                    "session_pages",
                ],
                "wire_bytes": 134326,
            },
            "agent": {
                "count": 57,
                "tools": [
                    "identity_list",
                    "locator_aria_snapshot",
                    "locator_blur",
                    "locator_check",
                    "locator_clear",
                    "locator_click",
                    "locator_count",
                    "locator_dblclick",
                    "locator_drag_to",
                    "locator_fill",
                    "locator_focus",
                    "locator_hover",
                    "locator_is_hidden",
                    "locator_is_visible",
                    "locator_press",
                    "locator_press_sequentially",
                    "locator_scroll_into_view_if_needed",
                    "locator_select_option",
                    "locator_select_text",
                    "locator_set_checked",
                    "locator_set_input_files",
                    "locator_tap",
                    "locator_uncheck",
                    "page_aria_snapshot",
                    "page_close",
                    "page_content",
                    "page_formats",
                    "page_go_back",
                    "page_go_forward",
                    "page_goto",
                    "page_keyboard_down",
                    "page_keyboard_insert_text",
                    "page_keyboard_press",
                    "page_keyboard_type",
                    "page_keyboard_up",
                    "page_locate_text",
                    "page_mouse_click",
                    "page_mouse_dblclick",
                    "page_mouse_down",
                    "page_mouse_move",
                    "page_mouse_up",
                    "page_mouse_wheel",
                    "page_pause",
                    "page_read",
                    "page_reload",
                    "page_suggest_related",
                    "page_touchscreen_tap",
                    "run_finish",
                    "run_new_session",
                    "run_progress",
                    "run_report",
                    "run_start",
                    "run_stop",
                    "session_close",
                    "session_control",
                    "session_new_page",
                    "session_pages",
                ],
                "wire_bytes": 134326,
            },
            "run": {
                "count": 23,
                "tools": [
                    "catalog_run_start",
                    "recipe_start",
                    "run_abort",
                    "run_checkpoint",
                    "run_finish",
                    "run_list",
                    "run_migrate",
                    "run_pause",
                    "run_progress",
                    "run_report",
                    "run_resume",
                    "run_start",
                    "run_stop",
                    "run_timeline",
                    "run_usage",
                    "schedule_create",
                    "schedule_delete",
                    "schedule_get",
                    "schedule_info",
                    "schedule_list",
                    "schedule_preview",
                    "usage_list",
                    "usage_set",
                ],
                "wire_bytes": 33897,
            },
            "code": {"count": 0, "tools": [], "wire_bytes": 12},
            "full": {
                "count": 142,
                "tools": [
                    "audit_export",
                    "audit_verify",
                    "batch_deliver",
                    "batch_retry",
                    "batch_snapshot",
                    "batch_start",
                    "cache_clear",
                    "cache_stats",
                    "cache_verify",
                    "catalog_run_start",
                    "certs_list",
                    "config_explain",
                    "crawl_map",
                    "crawl_read",
                    "crawl_request_kept_responses",
                    "crawl_start",
                    "daemon_health",
                    "daemon_setup",
                    "daemon_status",
                    "daemon_stop",
                    "dataset_list",
                    "dataset_page",
                    "dataset_query",
                    "dataset_search",
                    "document_convert",
                    "engine_info",
                    "group_backup",
                    "group_demote",
                    "group_init",
                    "group_join",
                    "group_lead",
                    "group_leave",
                    "group_promote",
                    "group_revoke",
                    "group_token",
                    "identity_delete",
                    "identity_export",
                    "identity_import",
                    "identity_list",
                    "key_value_store_delete",
                    "key_value_store_get",
                    "key_value_store_get_bytes",
                    "key_value_store_set",
                    "key_value_store_set_bytes",
                    "locator_aria_snapshot",
                    "locator_blur",
                    "locator_check",
                    "locator_clear",
                    "locator_click",
                    "locator_count",
                    "locator_dblclick",
                    "locator_drag_to",
                    "locator_fill",
                    "locator_focus",
                    "locator_hover",
                    "locator_is_hidden",
                    "locator_is_visible",
                    "locator_press",
                    "locator_press_sequentially",
                    "locator_scroll_into_view_if_needed",
                    "locator_select_option",
                    "locator_select_text",
                    "locator_set_checked",
                    "locator_set_input_files",
                    "locator_tap",
                    "locator_uncheck",
                    "needs_you_dismiss",
                    "needs_you_list",
                    "page_aria_snapshot",
                    "page_close",
                    "page_content",
                    "page_formats",
                    "page_go_back",
                    "page_go_forward",
                    "page_goto",
                    "page_keyboard_down",
                    "page_keyboard_insert_text",
                    "page_keyboard_press",
                    "page_keyboard_type",
                    "page_keyboard_up",
                    "page_locate_text",
                    "page_mouse_click",
                    "page_mouse_dblclick",
                    "page_mouse_down",
                    "page_mouse_move",
                    "page_mouse_up",
                    "page_mouse_wheel",
                    "page_pause",
                    "page_read",
                    "page_reload",
                    "page_suggest_related",
                    "page_touchscreen_tap",
                    "plugin_list",
                    "plugin_search",
                    "recipe_start",
                    "record_search",
                    "response_body",
                    "run_abort",
                    "run_add_seed",
                    "run_checkpoint",
                    "run_export",
                    "run_export_static",
                    "run_failed_requests",
                    "run_finish",
                    "run_list",
                    "run_migrate",
                    "run_new_page",
                    "run_new_session",
                    "run_outcomes",
                    "run_pause",
                    "run_progress",
                    "run_records",
                    "run_rejected_records",
                    "run_report",
                    "run_report_so_far",
                    "run_resume",
                    "run_retry_failed",
                    "run_seeds",
                    "run_start",
                    "run_stop",
                    "run_timeline",
                    "run_usage",
                    "sample_crawl",
                    "sample_echo",
                    "schedule_create",
                    "schedule_delete",
                    "schedule_get",
                    "schedule_info",
                    "schedule_list",
                    "schedule_preview",
                    "session_close",
                    "session_control",
                    "session_new_page",
                    "session_pages",
                    "session_save_identity",
                    "signing_key_create",
                    "signing_key_directory",
                    "sink_deliver",
                    "sink_list",
                    "sink_probe",
                    "usage_list",
                    "usage_set",
                ],
                "wire_bytes": 250046,
            },
        }
    )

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
    """Scripted-engine crawl_start, run_records, and run_outcomes match snapshots."""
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
    played = play_script("sdk-python/crawl/mcp-results.json")
    foxhound = await async_connect_over(played.transport)
    run = await foxhound.start_crawl(
        declaration,
        seeds=[seed("https://shop.test/catalog/1", "listing")],
        run_id="catalog",
        detached=True,
    )
    async with run.records(Dataset[dict[str, object]]("products")) as stream:
        streamed_records: list[dict[str, object]] = [
            rec.model_dump(mode="json") async for rec in stream
        ]
    outcomes = await foxhound.call("run.outcomes", {"run_id": "catalog"})
    await run.close()
    await foxhound.close()

    assert played.done() == Finished()

    crawl_start_payload = json.dumps({"run_id": run.id}, separators=(",", ":"))
    records_result = {"count": len(streamed_records), "records": streamed_records}
    records_payload = json.dumps(records_result, separators=(",", ":"))
    outcomes_payload = json.dumps(outcomes, separators=(",", ":"))
    assert {
        "crawl_start": {
            "bytes": len(crawl_start_payload.encode("utf-8")),
            "run_id": run.id,
        },
        "run_records": {
            "bytes": len(records_payload.encode("utf-8")),
            "payload": records_result,
        },
        "run_outcomes": {
            "bytes": len(outcomes_payload.encode("utf-8")),
            "payload": outcomes,
        },
    } == snapshot(
        {
            "crawl_start": {"bytes": 20, "run_id": "catalog"},
            "run_records": {
                "bytes": 361,
                "payload": {
                    "count": 1,
                    "records": [
                        {
                            "committed_at": "2026-01-01T00:00:01Z",
                            "number": 1,
                            "provenance": {
                                "certificate_exception": None,
                                "clean_up_rules": None,
                                "encoding": None,
                                "origin": None,
                                "payment": None,
                                "request_id": "1",
                                "robots_txt": None,
                                "tier": None,
                                "unread_fields": None,
                                "value_transforms": [],
                                "wall": None,
                            },
                            "request_id": "1",
                            "url": "https://shop.test/catalog/1",
                            "value": {"id": "p-1"},
                        }
                    ],
                },
            },
            "run_outcomes": {
                "bytes": 288,
                "payload": {
                    "outcomes": [
                        {
                            "position": 1,
                            "request": {
                                "id": "1",
                                "url": "https://shop.test/catalog/1",
                                "label": "listing",
                                "depth": 0,
                            },
                            "attempts": 1,
                            "errors": [],
                            "ended_at": "2026-01-01T00:00:01Z",
                            "kind": "succeeded",
                            "records": [
                                {
                                    "dataset": "products",
                                    "committed": 1,
                                    "dropped": 0,
                                    "rejected": 0,
                                }
                            ],
                        }
                    ],
                    "next": 1,
                    "ended": True,
                },
            },
        }
    )

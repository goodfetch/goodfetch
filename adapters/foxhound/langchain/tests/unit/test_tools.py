"""Unit tests for `goodfetch-foxhound-langchain` (ADRs 0011, 0070, 0095, 0099).

Covers `ToolsUnitTests` from pinned `langchain-tests` on every generated
Foxhound Python tool, converted OpenAI/LangChain tool snapshots per profile,
kept-off operation checks, `form="tool"` + `GoodfetchError` formatting, and
`run_records` forwarding `through` and `wall`.
"""

from __future__ import annotations

import hashlib
import json
from contextlib import nullcontext
from datetime import UTC, datetime
from typing import TYPE_CHECKING, Any, cast

import pytest
from goodfetch_collie_client.generated.errors import ProgramError
from goodfetch_foxhound.crawl import Dataset, DatasetRecord
from goodfetch_foxhound.generated.mcp_tools import (
    FOXHOUND_MCP_PROFILES,
    FOXHOUND_MCP_TOOLS,
    KEPT_OFF_OPERATIONS,
    FoxhoundMcpProfile,
    McpToolSpec,
    foxhound_mcp_tools,
)
from goodfetch_foxhound.generated.models import RecordProvenance
from goodfetch_foxhound_langchain import FoxhoundTool, foxhound_tools
from inline_snapshot import snapshot
from langchain_core.utils.function_calling import convert_to_openai_tool
from langchain_tests.unit_tests import ToolsUnitTests

if TYPE_CHECKING:
    from collections.abc import Iterator, Mapping

    from goodfetch_collie_client.generated.models import Form
    from pydantic import JsonValue

ALL_PROFILES: tuple[FoxhoundMcpProfile, ...] = (
    "crawl",
    "data",
    "browser",
    "agent",
    "run",
    "code",
    "full",
)


class _StubConnection:
    """In-memory stub of Foxhound's raw `call` for unit tests."""

    def __init__(self) -> None:
        self.calls: list[tuple[str, Mapping[str, JsonValue] | None, str | None]] = []

    def call(
        self,
        operation: str,
        params: Mapping[str, JsonValue] | None = None,
        *,
        form: Form | str | None = None,
    ) -> JsonValue:
        self.calls.append((operation, params, None if form is None else str(form)))
        if operation == "run.report":
            raise ProgramError(
                "unknown run",
                code="run_not_found",
                group="program",
                retryable=False,
                operation=operation,
                fix="Start or open a valid run_id.",
            )
        return {"run_id": "r1"}


def _example_value(prop_schema: Mapping[str, Any]) -> object:
    raw_enum: object = prop_schema.get("enum")
    if isinstance(raw_enum, list):
        enum_vals = cast("list[object]", raw_enum)
        if enum_vals:
            return enum_vals[0]
    schema_type = prop_schema.get("type")
    if schema_type == "string":
        return "example"
    if schema_type == "integer":
        return 1
    if schema_type == "number":
        return 1.0
    if schema_type == "boolean":
        return True
    if schema_type == "array":
        return []
    if schema_type == "object":
        return {}
    return "example"


def _example_params(spec: McpToolSpec) -> dict[str, Any]:
    raw_props: object = spec.input_schema.get("properties")
    properties: dict[str, Any] = (
        cast("dict[str, Any]", raw_props) if isinstance(raw_props, dict) else {}
    )
    raw_required: object = spec.input_schema.get("required")
    required: list[str] = (
        [item for item in cast("list[object]", raw_required) if isinstance(item, str)]
        if isinstance(raw_required, list)
        else []
    )
    return {key: _example_value(properties.get(key, {})) for key in required}


def _make_unit_test_class(spec: McpToolSpec) -> type[ToolsUnitTests]:
    connection = _StubConnection()
    example = _example_params(spec)

    @pytest.mark.covers("adapter:langchain", "story:11-1137")
    class _GeneratedToolUnitTests(ToolsUnitTests):
        @property
        def tool_constructor(self) -> type[FoxhoundTool]:
            return FoxhoundTool

        @property
        def tool_constructor_params(self) -> dict[str, Any]:
            return {"connection": connection, "spec": spec}

        @property
        def tool_invoke_params_example(self) -> dict[str, Any]:
            return dict(example)

    _GeneratedToolUnitTests.__name__ = f"TestToolUnit_{spec.name}"
    _GeneratedToolUnitTests.__qualname__ = _GeneratedToolUnitTests.__name__
    return _GeneratedToolUnitTests


# Register one `ToolsUnitTests` subclass for every generated Foxhound Python tool.
for _tool_name, _tool_spec in FOXHOUND_MCP_TOOLS.items():
    globals()[f"TestToolUnit_{_tool_name}"] = _make_unit_test_class(_tool_spec)


@pytest.mark.covers("adapter:langchain", "story:11-1137")
def test_converted_tools_snapshot_per_profile() -> None:
    """Snapshots converted OpenAI/LangChain tools for every Foxhound profile."""
    connection = _StubConnection()
    forbidden_tool_names = {op.replace(".", "_") for op in KEPT_OFF_OPERATIONS}
    summary: dict[str, list[dict[str, Any]]] = {}

    for profile in ALL_PROFILES:
        tools = foxhound_tools(connection, profile=profile)
        entries: list[dict[str, Any]] = []
        for item in tools:
            assert item.name not in forbidden_tool_names
            assert item.operation not in KEPT_OFF_OPERATIONS
            converted = convert_to_openai_tool(item)
            fn = converted["function"]
            raw_params: object = fn.get("parameters", {})
            params_dict = (
                cast("dict[str, Any]", raw_params)
                if isinstance(raw_params, dict)
                else {}
            )
            description = str(fn.get("description", ""))
            assert description
            canonical_schema = json.dumps(
                params_dict,
                sort_keys=True,
                separators=(",", ":"),
            )
            entries.append(
                {
                    "name": fn["name"],
                    "description_sha256": hashlib.sha256(
                        description.encode("utf-8")
                    ).hexdigest()[:16],
                    "schema_sha256": hashlib.sha256(
                        canonical_schema.encode("utf-8")
                    ).hexdigest()[:16],
                    "read_only": (item.metadata or {}).get("read_only"),
                    "operation_class": (item.metadata or {}).get("operation_class"),
                    "has_object_schema": params_dict.get("type") == "object",
                }
            )
        summary[profile] = entries

    assert [item.name for item in foxhound_tools(connection)] == [
        spec.name for spec in foxhound_mcp_tools("crawl")
    ]
    assert "crawl_start" in FOXHOUND_MCP_PROFILES["crawl"]
    assert "page_goto" in FOXHOUND_MCP_PROFILES["browser"]
    assert summary == snapshot(
        {
            "crawl": [
                {
                    "name": "crawl_start",
                    "description_sha256": "1a3bb7b22e07e23d",
                    "schema_sha256": "adec4f1d291e2d19",
                    "read_only": False,
                    "operation_class": "idempotent_write",
                    "has_object_schema": True,
                },
                {
                    "name": "locator_click",
                    "description_sha256": "54c9bf7325590295",
                    "schema_sha256": "c07edd11f48df28c",
                    "read_only": False,
                    "operation_class": "effect",
                    "has_object_schema": True,
                },
                {
                    "name": "locator_fill",
                    "description_sha256": "89eb3dd0f9cfdd3a",
                    "schema_sha256": "ac95bcadbfbf89c7",
                    "read_only": False,
                    "operation_class": "effect",
                    "has_object_schema": True,
                },
                {
                    "name": "locator_press",
                    "description_sha256": "8a9446be6745b3da",
                    "schema_sha256": "cf19f5b6ad407416",
                    "read_only": False,
                    "operation_class": "effect",
                    "has_object_schema": True,
                },
                {
                    "name": "page_close",
                    "description_sha256": "f004d80a79660b1b",
                    "schema_sha256": "51e021ee6dfb1bcc",
                    "read_only": False,
                    "operation_class": "idempotent_write",
                    "has_object_schema": True,
                },
                {
                    "name": "page_formats",
                    "description_sha256": "5300495fab893c73",
                    "schema_sha256": "20ebca4314b7ed88",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "page_go_back",
                    "description_sha256": "5bcc0baf890f3990",
                    "schema_sha256": "61d284264408b20e",
                    "read_only": False,
                    "operation_class": "effect",
                    "has_object_schema": True,
                },
                {
                    "name": "page_go_forward",
                    "description_sha256": "12f577a50435a4e4",
                    "schema_sha256": "61d284264408b20e",
                    "read_only": False,
                    "operation_class": "effect",
                    "has_object_schema": True,
                },
                {
                    "name": "page_goto",
                    "description_sha256": "e9a0e4f918ebb303",
                    "schema_sha256": "3ae18d3a7c81b807",
                    "read_only": False,
                    "operation_class": "effect",
                    "has_object_schema": True,
                },
                {
                    "name": "page_read",
                    "description_sha256": "c23e27e43e3a50c5",
                    "schema_sha256": "7f4653b0249874dc",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "page_reload",
                    "description_sha256": "24fcd73a2053d9b6",
                    "schema_sha256": "61d284264408b20e",
                    "read_only": False,
                    "operation_class": "effect",
                    "has_object_schema": True,
                },
                {
                    "name": "run_add_seed",
                    "description_sha256": "95fe45cdad3c0b01",
                    "schema_sha256": "0509cafeadf15667",
                    "read_only": False,
                    "operation_class": "idempotent_write",
                    "has_object_schema": True,
                },
                {
                    "name": "run_export",
                    "description_sha256": "8341923814d8ded5",
                    "schema_sha256": "f6466fec36589ec8",
                    "read_only": False,
                    "operation_class": "idempotent_write",
                    "has_object_schema": True,
                },
                {
                    "name": "run_failed_requests",
                    "description_sha256": "f33d090fb032aad8",
                    "schema_sha256": "cd0229fb3435d886",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "run_finish",
                    "description_sha256": "34d16f97f45a2308",
                    "schema_sha256": "8b60a9f352504cfe",
                    "read_only": False,
                    "operation_class": "idempotent_write",
                    "has_object_schema": True,
                },
                {
                    "name": "run_new_session",
                    "description_sha256": "04f1fc7411aef885",
                    "schema_sha256": "f14a4dfe75b31ea4",
                    "read_only": False,
                    "operation_class": "effect",
                    "has_object_schema": True,
                },
                {
                    "name": "run_outcomes",
                    "description_sha256": "ef26a6cb56d015b5",
                    "schema_sha256": "65cfbacf8e47a9dd",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "run_progress",
                    "description_sha256": "6552fd1398b37b9e",
                    "schema_sha256": "bd7ccde1401ce131",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "run_records",
                    "description_sha256": "bb64f995346ab9fb",
                    "schema_sha256": "36d89d8c34364221",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "run_rejected_records",
                    "description_sha256": "c8be2947a72dfef9",
                    "schema_sha256": "3dec12399e0cc9cb",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "run_report",
                    "description_sha256": "bd14e00e9e2cf93c",
                    "schema_sha256": "71474f04e922c457",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "run_retry_failed",
                    "description_sha256": "4d69c8887242e7bf",
                    "schema_sha256": "109fa9687209295c",
                    "read_only": False,
                    "operation_class": "effect",
                    "has_object_schema": True,
                },
                {
                    "name": "run_start",
                    "description_sha256": "3efa1de6a2ea1187",
                    "schema_sha256": "e8adcef8ce15ad7b",
                    "read_only": False,
                    "operation_class": "idempotent_write",
                    "has_object_schema": True,
                },
                {
                    "name": "run_stop",
                    "description_sha256": "c765017010f04a0f",
                    "schema_sha256": "a4d25137c5c561fd",
                    "read_only": False,
                    "operation_class": "idempotent_write",
                    "has_object_schema": True,
                },
                {
                    "name": "session_close",
                    "description_sha256": "ddb1bacfce046daf",
                    "schema_sha256": "bd3fe5d873494461",
                    "read_only": False,
                    "operation_class": "idempotent_write",
                    "has_object_schema": True,
                },
                {
                    "name": "session_new_page",
                    "description_sha256": "56176dc107d63f2b",
                    "schema_sha256": "0d9a69410153815c",
                    "read_only": False,
                    "operation_class": "effect",
                    "has_object_schema": True,
                },
                {
                    "name": "session_pages",
                    "description_sha256": "6fb21daeed4d00e6",
                    "schema_sha256": "bd3fe5d873494461",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
            ],
            "data": [
                {
                    "name": "dataset_list",
                    "description_sha256": "fc317a7a6151c9a5",
                    "schema_sha256": "214f1a7d9bf70ebd",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "dataset_page",
                    "description_sha256": "1c28ac7576af9396",
                    "schema_sha256": "6f702607f6d50859",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "dataset_query",
                    "description_sha256": "e69167c4aee531a7",
                    "schema_sha256": "5b36ecbe3f8a1f7f",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "dataset_search",
                    "description_sha256": "42a6681c218919a2",
                    "schema_sha256": "0376e2752c9d6208",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "record_search",
                    "description_sha256": "f5ad12e0273ad622",
                    "schema_sha256": "4e75cf763de5c949",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "run_export",
                    "description_sha256": "8341923814d8ded5",
                    "schema_sha256": "f6466fec36589ec8",
                    "read_only": False,
                    "operation_class": "idempotent_write",
                    "has_object_schema": True,
                },
                {
                    "name": "run_list",
                    "description_sha256": "16bcac4ee102dad8",
                    "schema_sha256": "b198e52703b33ee9",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "run_records",
                    "description_sha256": "bb64f995346ab9fb",
                    "schema_sha256": "36d89d8c34364221",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "run_rejected_records",
                    "description_sha256": "c8be2947a72dfef9",
                    "schema_sha256": "3dec12399e0cc9cb",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "run_report",
                    "description_sha256": "bd14e00e9e2cf93c",
                    "schema_sha256": "71474f04e922c457",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
            ],
            "browser": [
                {
                    "name": "locator_click",
                    "description_sha256": "54c9bf7325590295",
                    "schema_sha256": "c07edd11f48df28c",
                    "read_only": False,
                    "operation_class": "effect",
                    "has_object_schema": True,
                },
                {
                    "name": "locator_fill",
                    "description_sha256": "89eb3dd0f9cfdd3a",
                    "schema_sha256": "ac95bcadbfbf89c7",
                    "read_only": False,
                    "operation_class": "effect",
                    "has_object_schema": True,
                },
                {
                    "name": "locator_press",
                    "description_sha256": "8a9446be6745b3da",
                    "schema_sha256": "cf19f5b6ad407416",
                    "read_only": False,
                    "operation_class": "effect",
                    "has_object_schema": True,
                },
                {
                    "name": "page_close",
                    "description_sha256": "f004d80a79660b1b",
                    "schema_sha256": "51e021ee6dfb1bcc",
                    "read_only": False,
                    "operation_class": "idempotent_write",
                    "has_object_schema": True,
                },
                {
                    "name": "page_formats",
                    "description_sha256": "5300495fab893c73",
                    "schema_sha256": "20ebca4314b7ed88",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "page_go_back",
                    "description_sha256": "5bcc0baf890f3990",
                    "schema_sha256": "61d284264408b20e",
                    "read_only": False,
                    "operation_class": "effect",
                    "has_object_schema": True,
                },
                {
                    "name": "page_go_forward",
                    "description_sha256": "12f577a50435a4e4",
                    "schema_sha256": "61d284264408b20e",
                    "read_only": False,
                    "operation_class": "effect",
                    "has_object_schema": True,
                },
                {
                    "name": "page_goto",
                    "description_sha256": "e9a0e4f918ebb303",
                    "schema_sha256": "3ae18d3a7c81b807",
                    "read_only": False,
                    "operation_class": "effect",
                    "has_object_schema": True,
                },
                {
                    "name": "page_read",
                    "description_sha256": "c23e27e43e3a50c5",
                    "schema_sha256": "7f4653b0249874dc",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "page_reload",
                    "description_sha256": "24fcd73a2053d9b6",
                    "schema_sha256": "61d284264408b20e",
                    "read_only": False,
                    "operation_class": "effect",
                    "has_object_schema": True,
                },
                {
                    "name": "run_finish",
                    "description_sha256": "34d16f97f45a2308",
                    "schema_sha256": "8b60a9f352504cfe",
                    "read_only": False,
                    "operation_class": "idempotent_write",
                    "has_object_schema": True,
                },
                {
                    "name": "run_new_session",
                    "description_sha256": "04f1fc7411aef885",
                    "schema_sha256": "f14a4dfe75b31ea4",
                    "read_only": False,
                    "operation_class": "effect",
                    "has_object_schema": True,
                },
                {
                    "name": "run_progress",
                    "description_sha256": "6552fd1398b37b9e",
                    "schema_sha256": "bd7ccde1401ce131",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "run_report",
                    "description_sha256": "bd14e00e9e2cf93c",
                    "schema_sha256": "71474f04e922c457",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "run_start",
                    "description_sha256": "3efa1de6a2ea1187",
                    "schema_sha256": "e8adcef8ce15ad7b",
                    "read_only": False,
                    "operation_class": "idempotent_write",
                    "has_object_schema": True,
                },
                {
                    "name": "run_stop",
                    "description_sha256": "c765017010f04a0f",
                    "schema_sha256": "a4d25137c5c561fd",
                    "read_only": False,
                    "operation_class": "idempotent_write",
                    "has_object_schema": True,
                },
                {
                    "name": "session_close",
                    "description_sha256": "ddb1bacfce046daf",
                    "schema_sha256": "bd3fe5d873494461",
                    "read_only": False,
                    "operation_class": "idempotent_write",
                    "has_object_schema": True,
                },
                {
                    "name": "session_new_page",
                    "description_sha256": "56176dc107d63f2b",
                    "schema_sha256": "0d9a69410153815c",
                    "read_only": False,
                    "operation_class": "effect",
                    "has_object_schema": True,
                },
                {
                    "name": "session_pages",
                    "description_sha256": "6fb21daeed4d00e6",
                    "schema_sha256": "bd3fe5d873494461",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
            ],
            "agent": [
                {
                    "name": "locator_click",
                    "description_sha256": "54c9bf7325590295",
                    "schema_sha256": "c07edd11f48df28c",
                    "read_only": False,
                    "operation_class": "effect",
                    "has_object_schema": True,
                },
                {
                    "name": "locator_fill",
                    "description_sha256": "89eb3dd0f9cfdd3a",
                    "schema_sha256": "ac95bcadbfbf89c7",
                    "read_only": False,
                    "operation_class": "effect",
                    "has_object_schema": True,
                },
                {
                    "name": "locator_press",
                    "description_sha256": "8a9446be6745b3da",
                    "schema_sha256": "cf19f5b6ad407416",
                    "read_only": False,
                    "operation_class": "effect",
                    "has_object_schema": True,
                },
                {
                    "name": "page_close",
                    "description_sha256": "f004d80a79660b1b",
                    "schema_sha256": "51e021ee6dfb1bcc",
                    "read_only": False,
                    "operation_class": "idempotent_write",
                    "has_object_schema": True,
                },
                {
                    "name": "page_formats",
                    "description_sha256": "5300495fab893c73",
                    "schema_sha256": "20ebca4314b7ed88",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "page_go_back",
                    "description_sha256": "5bcc0baf890f3990",
                    "schema_sha256": "61d284264408b20e",
                    "read_only": False,
                    "operation_class": "effect",
                    "has_object_schema": True,
                },
                {
                    "name": "page_go_forward",
                    "description_sha256": "12f577a50435a4e4",
                    "schema_sha256": "61d284264408b20e",
                    "read_only": False,
                    "operation_class": "effect",
                    "has_object_schema": True,
                },
                {
                    "name": "page_goto",
                    "description_sha256": "e9a0e4f918ebb303",
                    "schema_sha256": "3ae18d3a7c81b807",
                    "read_only": False,
                    "operation_class": "effect",
                    "has_object_schema": True,
                },
                {
                    "name": "page_read",
                    "description_sha256": "c23e27e43e3a50c5",
                    "schema_sha256": "7f4653b0249874dc",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "page_reload",
                    "description_sha256": "24fcd73a2053d9b6",
                    "schema_sha256": "61d284264408b20e",
                    "read_only": False,
                    "operation_class": "effect",
                    "has_object_schema": True,
                },
                {
                    "name": "run_finish",
                    "description_sha256": "34d16f97f45a2308",
                    "schema_sha256": "8b60a9f352504cfe",
                    "read_only": False,
                    "operation_class": "idempotent_write",
                    "has_object_schema": True,
                },
                {
                    "name": "run_new_session",
                    "description_sha256": "04f1fc7411aef885",
                    "schema_sha256": "f14a4dfe75b31ea4",
                    "read_only": False,
                    "operation_class": "effect",
                    "has_object_schema": True,
                },
                {
                    "name": "run_progress",
                    "description_sha256": "6552fd1398b37b9e",
                    "schema_sha256": "bd7ccde1401ce131",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "run_report",
                    "description_sha256": "bd14e00e9e2cf93c",
                    "schema_sha256": "71474f04e922c457",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "run_start",
                    "description_sha256": "3efa1de6a2ea1187",
                    "schema_sha256": "e8adcef8ce15ad7b",
                    "read_only": False,
                    "operation_class": "idempotent_write",
                    "has_object_schema": True,
                },
                {
                    "name": "run_stop",
                    "description_sha256": "c765017010f04a0f",
                    "schema_sha256": "a4d25137c5c561fd",
                    "read_only": False,
                    "operation_class": "idempotent_write",
                    "has_object_schema": True,
                },
                {
                    "name": "session_close",
                    "description_sha256": "ddb1bacfce046daf",
                    "schema_sha256": "bd3fe5d873494461",
                    "read_only": False,
                    "operation_class": "idempotent_write",
                    "has_object_schema": True,
                },
                {
                    "name": "session_new_page",
                    "description_sha256": "56176dc107d63f2b",
                    "schema_sha256": "0d9a69410153815c",
                    "read_only": False,
                    "operation_class": "effect",
                    "has_object_schema": True,
                },
                {
                    "name": "session_pages",
                    "description_sha256": "6fb21daeed4d00e6",
                    "schema_sha256": "bd3fe5d873494461",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
            ],
            "run": [
                {
                    "name": "catalog_run_start",
                    "description_sha256": "c3fc49760191370c",
                    "schema_sha256": "70fa89d3a3bbf597",
                    "read_only": False,
                    "operation_class": "idempotent_write",
                    "has_object_schema": True,
                },
                {
                    "name": "recipe_start",
                    "description_sha256": "fc89d134055ef080",
                    "schema_sha256": "15fceb4d46eb166d",
                    "read_only": False,
                    "operation_class": "idempotent_write",
                    "has_object_schema": True,
                },
                {
                    "name": "run_abort",
                    "description_sha256": "6559df26f440bad5",
                    "schema_sha256": "70038772491bcb2c",
                    "read_only": False,
                    "operation_class": "idempotent_write",
                    "has_object_schema": True,
                },
                {
                    "name": "run_checkpoint",
                    "description_sha256": "7e4fd6d836afaa31",
                    "schema_sha256": "5976db06ac12379e",
                    "read_only": False,
                    "operation_class": "effect",
                    "has_object_schema": True,
                },
                {
                    "name": "run_finish",
                    "description_sha256": "34d16f97f45a2308",
                    "schema_sha256": "8b60a9f352504cfe",
                    "read_only": False,
                    "operation_class": "idempotent_write",
                    "has_object_schema": True,
                },
                {
                    "name": "run_list",
                    "description_sha256": "16bcac4ee102dad8",
                    "schema_sha256": "b198e52703b33ee9",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "run_migrate",
                    "description_sha256": "204d8548e07efdbb",
                    "schema_sha256": "56d0ca8208821084",
                    "read_only": False,
                    "operation_class": "idempotent_write",
                    "has_object_schema": True,
                },
                {
                    "name": "run_pause",
                    "description_sha256": "9374f51f5555edf4",
                    "schema_sha256": "71474f04e922c457",
                    "read_only": False,
                    "operation_class": "idempotent_write",
                    "has_object_schema": True,
                },
                {
                    "name": "run_progress",
                    "description_sha256": "6552fd1398b37b9e",
                    "schema_sha256": "bd7ccde1401ce131",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "run_report",
                    "description_sha256": "bd14e00e9e2cf93c",
                    "schema_sha256": "71474f04e922c457",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "run_resume",
                    "description_sha256": "05f3e2157312e1a5",
                    "schema_sha256": "c1ccc760a9247035",
                    "read_only": False,
                    "operation_class": "idempotent_write",
                    "has_object_schema": True,
                },
                {
                    "name": "run_start",
                    "description_sha256": "3efa1de6a2ea1187",
                    "schema_sha256": "e8adcef8ce15ad7b",
                    "read_only": False,
                    "operation_class": "idempotent_write",
                    "has_object_schema": True,
                },
                {
                    "name": "run_stop",
                    "description_sha256": "c765017010f04a0f",
                    "schema_sha256": "a4d25137c5c561fd",
                    "read_only": False,
                    "operation_class": "idempotent_write",
                    "has_object_schema": True,
                },
                {
                    "name": "run_usage",
                    "description_sha256": "f520aac7cf8ed98d",
                    "schema_sha256": "71474f04e922c457",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "schedule_create",
                    "description_sha256": "e98e629f4a558fd4",
                    "schema_sha256": "193f10417c3ecd7a",
                    "read_only": False,
                    "operation_class": "effect",
                    "has_object_schema": True,
                },
                {
                    "name": "schedule_delete",
                    "description_sha256": "8c644d9bba49be92",
                    "schema_sha256": "f89aaa4ec258e99f",
                    "read_only": False,
                    "operation_class": "idempotent_write",
                    "has_object_schema": True,
                },
                {
                    "name": "schedule_get",
                    "description_sha256": "218bd76ee019be4a",
                    "schema_sha256": "6416b537ec34fd0f",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "schedule_info",
                    "description_sha256": "b4dc51691f9f93e6",
                    "schema_sha256": "f89aaa4ec258e99f",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "schedule_list",
                    "description_sha256": "f22e53a27b8aa649",
                    "schema_sha256": "fa7712b30b2a70cb",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "schedule_preview",
                    "description_sha256": "2e4541dd2afc6576",
                    "schema_sha256": "20d00c9b207da732",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "usage_list",
                    "description_sha256": "08c7ed549093f14e",
                    "schema_sha256": "efddc7bd8bbcef73",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "usage_set",
                    "description_sha256": "6c7ae953d22c8be2",
                    "schema_sha256": "88a7b715ad777278",
                    "read_only": False,
                    "operation_class": "idempotent_write",
                    "has_object_schema": True,
                },
            ],
            "code": [],
            "full": [
                {
                    "name": "audit_export",
                    "description_sha256": "2ddbc94c19329d83",
                    "schema_sha256": "efddc7bd8bbcef73",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "audit_verify",
                    "description_sha256": "24d412ed8f9050a4",
                    "schema_sha256": "efddc7bd8bbcef73",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "cache_clear",
                    "description_sha256": "b585270013480734",
                    "schema_sha256": "3429478c83fe4424",
                    "read_only": False,
                    "operation_class": "idempotent_write",
                    "has_object_schema": True,
                },
                {
                    "name": "cache_stats",
                    "description_sha256": "65cd4df322606956",
                    "schema_sha256": "efddc7bd8bbcef73",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "cache_verify",
                    "description_sha256": "96e26c41f3323223",
                    "schema_sha256": "efddc7bd8bbcef73",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "catalog_run_start",
                    "description_sha256": "c3fc49760191370c",
                    "schema_sha256": "70fa89d3a3bbf597",
                    "read_only": False,
                    "operation_class": "idempotent_write",
                    "has_object_schema": True,
                },
                {
                    "name": "certs_list",
                    "description_sha256": "9942967ccc0dd4d1",
                    "schema_sha256": "efddc7bd8bbcef73",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "config_explain",
                    "description_sha256": "b8cbd040f0fd1d62",
                    "schema_sha256": "0c81758d7cf9f73c",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "crawl_start",
                    "description_sha256": "1a3bb7b22e07e23d",
                    "schema_sha256": "adec4f1d291e2d19",
                    "read_only": False,
                    "operation_class": "idempotent_write",
                    "has_object_schema": True,
                },
                {
                    "name": "daemon_health",
                    "description_sha256": "6f9990f1ec211b7a",
                    "schema_sha256": "efddc7bd8bbcef73",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "daemon_status",
                    "description_sha256": "3535837c4d0000ee",
                    "schema_sha256": "efddc7bd8bbcef73",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "daemon_stop",
                    "description_sha256": "6fc24f3cd061ccfd",
                    "schema_sha256": "efddc7bd8bbcef73",
                    "read_only": False,
                    "operation_class": "effect",
                    "has_object_schema": True,
                },
                {
                    "name": "dataset_list",
                    "description_sha256": "fc317a7a6151c9a5",
                    "schema_sha256": "214f1a7d9bf70ebd",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "dataset_page",
                    "description_sha256": "1c28ac7576af9396",
                    "schema_sha256": "6f702607f6d50859",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "dataset_query",
                    "description_sha256": "e69167c4aee531a7",
                    "schema_sha256": "5b36ecbe3f8a1f7f",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "dataset_search",
                    "description_sha256": "42a6681c218919a2",
                    "schema_sha256": "0376e2752c9d6208",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "engine_info",
                    "description_sha256": "356a14292e4c2fbf",
                    "schema_sha256": "efddc7bd8bbcef73",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "group_init",
                    "description_sha256": "fcc9ee944aeca60a",
                    "schema_sha256": "8ec2b15ee12e2b3a",
                    "read_only": False,
                    "operation_class": "effect",
                    "has_object_schema": True,
                },
                {
                    "name": "group_join",
                    "description_sha256": "facc7f86f3c6bc95",
                    "schema_sha256": "87b97ef85f35111e",
                    "read_only": False,
                    "operation_class": "effect",
                    "has_object_schema": True,
                },
                {
                    "name": "group_lead",
                    "description_sha256": "d75fbfa4cf709d91",
                    "schema_sha256": "23fb8476bd6737a1",
                    "read_only": False,
                    "operation_class": "effect",
                    "has_object_schema": True,
                },
                {
                    "name": "group_leave",
                    "description_sha256": "6bdbba499b509adb",
                    "schema_sha256": "efddc7bd8bbcef73",
                    "read_only": False,
                    "operation_class": "effect",
                    "has_object_schema": True,
                },
                {
                    "name": "group_revoke",
                    "description_sha256": "ffb0230b732feb53",
                    "schema_sha256": "ed31fc79fd09d20e",
                    "read_only": False,
                    "operation_class": "effect",
                    "has_object_schema": True,
                },
                {
                    "name": "group_token",
                    "description_sha256": "10d85c8fd2a5779c",
                    "schema_sha256": "efddc7bd8bbcef73",
                    "read_only": False,
                    "operation_class": "effect",
                    "has_object_schema": True,
                },
                {
                    "name": "key_value_store_delete",
                    "description_sha256": "bb8144e84eef1239",
                    "schema_sha256": "987574514b063265",
                    "read_only": False,
                    "operation_class": "idempotent_write",
                    "has_object_schema": True,
                },
                {
                    "name": "key_value_store_get",
                    "description_sha256": "1b7d50db4fb1279b",
                    "schema_sha256": "987574514b063265",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "key_value_store_get_bytes",
                    "description_sha256": "b1d79aa17759d26c",
                    "schema_sha256": "987574514b063265",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "key_value_store_set",
                    "description_sha256": "e07e1bec31cb5631",
                    "schema_sha256": "8462964b2d259583",
                    "read_only": False,
                    "operation_class": "idempotent_write",
                    "has_object_schema": True,
                },
                {
                    "name": "key_value_store_set_bytes",
                    "description_sha256": "41642e6f2698eae7",
                    "schema_sha256": "4c771a2e211773bf",
                    "read_only": False,
                    "operation_class": "idempotent_write",
                    "has_object_schema": True,
                },
                {
                    "name": "locator_click",
                    "description_sha256": "54c9bf7325590295",
                    "schema_sha256": "c07edd11f48df28c",
                    "read_only": False,
                    "operation_class": "effect",
                    "has_object_schema": True,
                },
                {
                    "name": "locator_fill",
                    "description_sha256": "89eb3dd0f9cfdd3a",
                    "schema_sha256": "ac95bcadbfbf89c7",
                    "read_only": False,
                    "operation_class": "effect",
                    "has_object_schema": True,
                },
                {
                    "name": "locator_press",
                    "description_sha256": "8a9446be6745b3da",
                    "schema_sha256": "cf19f5b6ad407416",
                    "read_only": False,
                    "operation_class": "effect",
                    "has_object_schema": True,
                },
                {
                    "name": "needs_you_dismiss",
                    "description_sha256": "565451ef7f952246",
                    "schema_sha256": "7688d983273ad550",
                    "read_only": False,
                    "operation_class": "idempotent_write",
                    "has_object_schema": True,
                },
                {
                    "name": "needs_you_list",
                    "description_sha256": "fcd5e7f0b91883f3",
                    "schema_sha256": "d88492d36789fe61",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "page_close",
                    "description_sha256": "f004d80a79660b1b",
                    "schema_sha256": "51e021ee6dfb1bcc",
                    "read_only": False,
                    "operation_class": "idempotent_write",
                    "has_object_schema": True,
                },
                {
                    "name": "page_formats",
                    "description_sha256": "5300495fab893c73",
                    "schema_sha256": "20ebca4314b7ed88",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "page_go_back",
                    "description_sha256": "5bcc0baf890f3990",
                    "schema_sha256": "61d284264408b20e",
                    "read_only": False,
                    "operation_class": "effect",
                    "has_object_schema": True,
                },
                {
                    "name": "page_go_forward",
                    "description_sha256": "12f577a50435a4e4",
                    "schema_sha256": "61d284264408b20e",
                    "read_only": False,
                    "operation_class": "effect",
                    "has_object_schema": True,
                },
                {
                    "name": "page_goto",
                    "description_sha256": "e9a0e4f918ebb303",
                    "schema_sha256": "3ae18d3a7c81b807",
                    "read_only": False,
                    "operation_class": "effect",
                    "has_object_schema": True,
                },
                {
                    "name": "page_read",
                    "description_sha256": "c23e27e43e3a50c5",
                    "schema_sha256": "7f4653b0249874dc",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "page_reload",
                    "description_sha256": "24fcd73a2053d9b6",
                    "schema_sha256": "61d284264408b20e",
                    "read_only": False,
                    "operation_class": "effect",
                    "has_object_schema": True,
                },
                {
                    "name": "plugin_list",
                    "description_sha256": "7c4e8aca7767751b",
                    "schema_sha256": "4bad9ecfd3765a83",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "plugin_search",
                    "description_sha256": "5f019c7525576642",
                    "schema_sha256": "a349957a52a76e47",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "recipe_start",
                    "description_sha256": "fc89d134055ef080",
                    "schema_sha256": "15fceb4d46eb166d",
                    "read_only": False,
                    "operation_class": "idempotent_write",
                    "has_object_schema": True,
                },
                {
                    "name": "record_search",
                    "description_sha256": "f5ad12e0273ad622",
                    "schema_sha256": "4e75cf763de5c949",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "response_body",
                    "description_sha256": "025ebb801b7b73ec",
                    "schema_sha256": "d489f731d4100f67",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "run_abort",
                    "description_sha256": "6559df26f440bad5",
                    "schema_sha256": "70038772491bcb2c",
                    "read_only": False,
                    "operation_class": "idempotent_write",
                    "has_object_schema": True,
                },
                {
                    "name": "run_add_seed",
                    "description_sha256": "95fe45cdad3c0b01",
                    "schema_sha256": "0509cafeadf15667",
                    "read_only": False,
                    "operation_class": "idempotent_write",
                    "has_object_schema": True,
                },
                {
                    "name": "run_checkpoint",
                    "description_sha256": "7e4fd6d836afaa31",
                    "schema_sha256": "5976db06ac12379e",
                    "read_only": False,
                    "operation_class": "effect",
                    "has_object_schema": True,
                },
                {
                    "name": "run_export",
                    "description_sha256": "8341923814d8ded5",
                    "schema_sha256": "f6466fec36589ec8",
                    "read_only": False,
                    "operation_class": "idempotent_write",
                    "has_object_schema": True,
                },
                {
                    "name": "run_failed_requests",
                    "description_sha256": "f33d090fb032aad8",
                    "schema_sha256": "cd0229fb3435d886",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "run_finish",
                    "description_sha256": "34d16f97f45a2308",
                    "schema_sha256": "8b60a9f352504cfe",
                    "read_only": False,
                    "operation_class": "idempotent_write",
                    "has_object_schema": True,
                },
                {
                    "name": "run_list",
                    "description_sha256": "16bcac4ee102dad8",
                    "schema_sha256": "b198e52703b33ee9",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "run_migrate",
                    "description_sha256": "204d8548e07efdbb",
                    "schema_sha256": "56d0ca8208821084",
                    "read_only": False,
                    "operation_class": "idempotent_write",
                    "has_object_schema": True,
                },
                {
                    "name": "run_new_page",
                    "description_sha256": "7ee2b0a90d526db3",
                    "schema_sha256": "59c80f0420c63978",
                    "read_only": False,
                    "operation_class": "effect",
                    "has_object_schema": True,
                },
                {
                    "name": "run_new_session",
                    "description_sha256": "04f1fc7411aef885",
                    "schema_sha256": "f14a4dfe75b31ea4",
                    "read_only": False,
                    "operation_class": "effect",
                    "has_object_schema": True,
                },
                {
                    "name": "run_outcomes",
                    "description_sha256": "ef26a6cb56d015b5",
                    "schema_sha256": "65cfbacf8e47a9dd",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "run_pause",
                    "description_sha256": "9374f51f5555edf4",
                    "schema_sha256": "71474f04e922c457",
                    "read_only": False,
                    "operation_class": "idempotent_write",
                    "has_object_schema": True,
                },
                {
                    "name": "run_progress",
                    "description_sha256": "6552fd1398b37b9e",
                    "schema_sha256": "bd7ccde1401ce131",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "run_records",
                    "description_sha256": "bb64f995346ab9fb",
                    "schema_sha256": "36d89d8c34364221",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "run_rejected_records",
                    "description_sha256": "c8be2947a72dfef9",
                    "schema_sha256": "3dec12399e0cc9cb",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "run_report",
                    "description_sha256": "bd14e00e9e2cf93c",
                    "schema_sha256": "71474f04e922c457",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "run_report_so_far",
                    "description_sha256": "5e8b468eee678379",
                    "schema_sha256": "71474f04e922c457",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "run_resume",
                    "description_sha256": "05f3e2157312e1a5",
                    "schema_sha256": "c1ccc760a9247035",
                    "read_only": False,
                    "operation_class": "idempotent_write",
                    "has_object_schema": True,
                },
                {
                    "name": "run_retry_failed",
                    "description_sha256": "4d69c8887242e7bf",
                    "schema_sha256": "109fa9687209295c",
                    "read_only": False,
                    "operation_class": "effect",
                    "has_object_schema": True,
                },
                {
                    "name": "run_seeds",
                    "description_sha256": "b800839a73dd38b8",
                    "schema_sha256": "214f1a7d9bf70ebd",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "run_start",
                    "description_sha256": "3efa1de6a2ea1187",
                    "schema_sha256": "e8adcef8ce15ad7b",
                    "read_only": False,
                    "operation_class": "idempotent_write",
                    "has_object_schema": True,
                },
                {
                    "name": "run_stop",
                    "description_sha256": "c765017010f04a0f",
                    "schema_sha256": "a4d25137c5c561fd",
                    "read_only": False,
                    "operation_class": "idempotent_write",
                    "has_object_schema": True,
                },
                {
                    "name": "run_usage",
                    "description_sha256": "f520aac7cf8ed98d",
                    "schema_sha256": "71474f04e922c457",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "sample_crawl",
                    "description_sha256": "c302478329ad2a62",
                    "schema_sha256": "2aed2b50a98af595",
                    "read_only": False,
                    "operation_class": "effect",
                    "has_object_schema": True,
                },
                {
                    "name": "sample_echo",
                    "description_sha256": "336e53dbe3ce95fb",
                    "schema_sha256": "fdcf865357425f82",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "schedule_create",
                    "description_sha256": "e98e629f4a558fd4",
                    "schema_sha256": "193f10417c3ecd7a",
                    "read_only": False,
                    "operation_class": "effect",
                    "has_object_schema": True,
                },
                {
                    "name": "schedule_delete",
                    "description_sha256": "8c644d9bba49be92",
                    "schema_sha256": "f89aaa4ec258e99f",
                    "read_only": False,
                    "operation_class": "idempotent_write",
                    "has_object_schema": True,
                },
                {
                    "name": "schedule_get",
                    "description_sha256": "218bd76ee019be4a",
                    "schema_sha256": "6416b537ec34fd0f",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "schedule_info",
                    "description_sha256": "b4dc51691f9f93e6",
                    "schema_sha256": "f89aaa4ec258e99f",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "schedule_list",
                    "description_sha256": "f22e53a27b8aa649",
                    "schema_sha256": "fa7712b30b2a70cb",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "schedule_preview",
                    "description_sha256": "2e4541dd2afc6576",
                    "schema_sha256": "20d00c9b207da732",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "session_close",
                    "description_sha256": "ddb1bacfce046daf",
                    "schema_sha256": "bd3fe5d873494461",
                    "read_only": False,
                    "operation_class": "idempotent_write",
                    "has_object_schema": True,
                },
                {
                    "name": "session_new_page",
                    "description_sha256": "56176dc107d63f2b",
                    "schema_sha256": "0d9a69410153815c",
                    "read_only": False,
                    "operation_class": "effect",
                    "has_object_schema": True,
                },
                {
                    "name": "session_pages",
                    "description_sha256": "6fb21daeed4d00e6",
                    "schema_sha256": "bd3fe5d873494461",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "signing_key_create",
                    "description_sha256": "5a07bb1f99d1e0d2",
                    "schema_sha256": "fde7b6bb42a8e1b2",
                    "read_only": False,
                    "operation_class": "idempotent_write",
                    "has_object_schema": True,
                },
                {
                    "name": "signing_key_directory",
                    "description_sha256": "476bd31d46cda7be",
                    "schema_sha256": "74ad0a1d64f7bd3e",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "sink_deliver",
                    "description_sha256": "3d23c7244aed19fe",
                    "schema_sha256": "ca36ba679a16cd37",
                    "read_only": False,
                    "operation_class": "idempotent_write",
                    "has_object_schema": True,
                },
                {
                    "name": "sink_list",
                    "description_sha256": "1f64f3ef21ed813f",
                    "schema_sha256": "97954e98f02bb03b",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "sink_probe",
                    "description_sha256": "ea667f80b25360fc",
                    "schema_sha256": "a276d3ab8896d376",
                    "read_only": False,
                    "operation_class": "idempotent_write",
                    "has_object_schema": True,
                },
                {
                    "name": "usage_list",
                    "description_sha256": "08c7ed549093f14e",
                    "schema_sha256": "efddc7bd8bbcef73",
                    "read_only": True,
                    "operation_class": "read",
                    "has_object_schema": True,
                },
                {
                    "name": "usage_set",
                    "description_sha256": "6c7ae953d22c8be2",
                    "schema_sha256": "88a7b715ad777278",
                    "read_only": False,
                    "operation_class": "idempotent_write",
                    "has_object_schema": True,
                },
            ],
        }
    )


@pytest.mark.covers("adapter:langchain", "story:11-1137")
def test_form_tool_error_formatting_and_run_records_forwarding() -> None:
    """Tools announce form='tool', format GoodfetchError, and forward through/wall."""
    observed_records_kwargs: list[dict[str, object]] = []

    class _View:
        def records(
            self,
            dataset: Dataset[object],
            *,
            after: int | None = None,
            through: int | None = None,
            wall: bool | None = None,
        ) -> Iterator[DatasetRecord[dict[str, object]]]:
            observed_records_kwargs.append(
                {
                    "dataset": dataset.name,
                    "after": after,
                    "through": through,
                    "wall": wall,
                }
            )
            yield DatasetRecord(
                number=2,
                value={"sku": "SKU-2"},
                request_id="req-2",
                url="https://shop.test/2",
                committed_at=datetime(2026, 1, 1, tzinfo=UTC),
                provenance=RecordProvenance(request_id="req-2"),
            )

    class _RecordsConn(_StubConnection):
        def open_crawl_run(self, run_id: str) -> object:
            assert run_id == "r-bound"
            return nullcontext(_View())

    conn = _RecordsConn()
    tools = {t.name: t for t in foxhound_tools(conn, profile="crawl")}

    err_raw = tools["run_report"].invoke({"run_id": "missing"})
    err_parsed: dict[str, Any] = json.loads(str(err_raw))
    assert err_parsed["ok"] is False
    assert err_parsed["error"]["code"] == "run_not_found"
    assert err_parsed["error"]["fix"] == "Start or open a valid run_id."
    assert conn.calls[-1] == ("run.report", {"run_id": "missing"}, "tool")

    rec_raw = tools["run_records"].invoke(
        {
            "run_id": "r-bound",
            "dataset": "catalog",
            "after": 1,
            "through": 2,
            "wall": False,
        }
    )
    rec_parsed: dict[str, Any] = json.loads(str(rec_raw))
    assert rec_parsed["ok"] is True
    assert rec_parsed["result"]["count"] == 1
    assert observed_records_kwargs == [
        {"dataset": "catalog", "after": 1, "through": 2, "wall": False}
    ]

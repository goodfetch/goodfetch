"""Unit tests for `goodfetch-foxhound-langchain` (ADRs 0011, 0070, 0095, 0099)."""

from __future__ import annotations

from typing import TYPE_CHECKING

import pytest
from goodfetch_foxhound.generated.mcp_tools import (
    KEPT_OFF_OPERATIONS,
    foxhound_mcp_tools,
)
from goodfetch_foxhound_langchain import foxhound_tools

if TYPE_CHECKING:
    from collections.abc import Mapping

    from goodfetch_collie_client.generated.models import Form
    from pydantic import JsonValue


class _StubConnection:
    def call(
        self,
        operation: str,
        params: Mapping[str, JsonValue] | None = None,
        *,
        form: Form | str | None = None,
    ) -> JsonValue:
        _ = (operation, params, form)
        return {}


@pytest.mark.covers("adapter:langchain", "story:11-1137")
def test_crawl_profile_matches_mcp_projection_with_no_kept_off_ops() -> None:
    """`foxhound_tools` defaults to `crawl` and matches the MCP projection."""
    expected = foxhound_mcp_tools("crawl")
    tools = foxhound_tools(_StubConnection())

    assert [t.name for t in tools] == [s.name for s in expected]
    for tool, spec in zip(tools, expected, strict=True):
        assert tool.description == spec.description
        assert tool.operation == spec.operation
        assert spec.operation not in KEPT_OFF_OPERATIONS

    # Collie's tools are also available under Collie profiles.
    browser_tools = foxhound_tools(_StubConnection(), profile="browser")
    assert "page_goto" in {t.name for t in browser_tools}

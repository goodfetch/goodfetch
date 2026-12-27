"""Collie's LangChain and LangGraph tools for Python (ADRs 0011, 0070, 0095, 0099).

Projects Collie's canonical MCP tool profiles onto `langchain_core.tools.BaseTool`
subclasses usable with both LangChain and LangGraph. Loads no AI provider or
Playwright on import (ADR 0071).
"""

from __future__ import annotations

from typing import TYPE_CHECKING, ClassVar

from goodfetch_collie_client.generated.mcp_tools import (
    McpOperationClass,
    McpProfile,
    collie_mcp_tools,
)

from .generated._langchain_tools import (
    GoodfetchLangChainTool,
    build_tools,
)
from .generated._langchain_tools import (
    ToolConnection as CollieConnection,
)

if TYPE_CHECKING:
    from goodfetch_collie_client.generated.mcp_tools import McpToolSpec

__all__ = [
    "CollieTool",
    "McpOperationClass",
    "McpProfile",
    "collie_tools",
]


class CollieTool(GoodfetchLangChainTool):
    """One Collie catalog operation projected as a LangChain `BaseTool`."""

    _product_name: ClassVar[str] = "Collie"

    def __init__(self, *, connection: CollieConnection, spec: McpToolSpec) -> None:
        """Builds a LangChain tool backed by `connection` for `spec`."""
        super().__init__(connection=connection, spec=spec)


def collie_tools(
    connection: CollieConnection,
    *,
    profile: McpProfile = "browser",
) -> list[CollieTool]:
    """Returns LangChain tools for Collie's chosen MCP profile (`browser` by default).

    The returned tools work directly with both LangChain and LangGraph, and
    announce naming form `"tool"` on every call so engine error messages and
    `fix` hints render in tool form (ADRs 0011, 0070, 0095 and 0099).
    """
    return build_tools(CollieTool, connection, collie_mcp_tools(profile))

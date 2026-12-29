"""Foxhound's LangChain and LangGraph tools for Python (ADRs 0011, 0070, 0095, 0099).

Projects Foxhound's canonical MCP tool profiles (default `crawl`, including
Collie's tools) onto `langchain_core.tools.BaseTool` subclasses usable with
both LangChain and LangGraph. Loads no AI provider or Playwright on import.
"""

from __future__ import annotations

import inspect
from functools import partial
from typing import TYPE_CHECKING, Any, ClassVar, Protocol, runtime_checkable

import anyio.to_thread
from goodfetch_collie_client._internal import (
    async_model_caller_of,
    async_model_crawl_run_opener_of,
    sync_model_caller_of,
    sync_model_crawl_run_opener_of,
)
from goodfetch_collie_client.generated.mcp_tools import McpOperationClass
from goodfetch_foxhound.crawl import Dataset
from goodfetch_foxhound.generated.mcp_tools import (
    FoxhoundMcpProfile,
    foxhound_mcp_tools,
)

from .generated._dataset_page import (
    committed_page,
    page_through,
    record_number,
    records_exhausted,
)
from .generated._langchain_tools import (
    AsyncToolCaller as AsyncFoxhoundCaller,
)
from .generated._langchain_tools import (
    GoodfetchLangChainTool,
    assert_unregistered_model_call_safe,
    build_tools,
)
from .generated._langchain_tools import (
    SyncToolCaller as SyncFoxhoundCaller,
)
from .generated._langchain_tools import (
    ToolConnection as FoxhoundConnection,
)

if TYPE_CHECKING:
    from collections.abc import Mapping

    from goodfetch_collie_client.generated.mcp_tools import McpToolSpec
    from goodfetch_foxhound.crawl_run_view import AsyncCrawlRunView, CrawlRunView
    from pydantic import JsonValue

__all__ = [
    "FoxhoundConnection",
    "FoxhoundMcpProfile",
    "FoxhoundTool",
    "McpOperationClass",
    "foxhound_tools",
]

# Maximum committed Records collected per `run_records` tool call, matching
# `goodfetch-mcp` (`MAX_RECORDS_PER_CALL`).
_MAX_RECORDS_PER_CALL = 10_000


def _optional_bool(value: object) -> bool | None:
    return value if isinstance(value, bool) else None


@runtime_checkable
class _SyncRunOpener(Protocol):
    def open_crawl_run(self, run_id: str) -> CrawlRunView: ...


@runtime_checkable
class _AsyncRunOpener(Protocol):
    async def open_crawl_run(self, run_id: str) -> AsyncCrawlRunView: ...


def _call_records_sync(
    connection: _SyncRunOpener, params: Mapping[str, JsonValue]
) -> dict[str, Any]:
    run_id = str(params.get("run_id", ""))
    dataset_name = str(params.get("dataset", ""))
    after = record_number(params.get("after"))
    through = record_number(params.get("through"))
    wall = _optional_bool(params.get("wall"))

    # `run.records` never takes `_meta`, `project`, `accept_plugin_change`, or
    # restricted `settings`; fail closed before calling `dataset.page` or
    # `open_crawl_run`, matching TypeScript `callFoxhoundOperation`.
    assert_unregistered_model_call_safe("run.records", params)

    model_caller = sync_model_caller_of(connection)
    model_opener = sync_model_crawl_run_opener_of(connection)

    if through is None:
        if model_caller is not None:
            through = page_through(
                committed_page(
                    lambda op, p: model_caller(op, p, "tool"), run_id, dataset_name
                )
            )
        elif isinstance(connection, SyncFoxhoundCaller):
            call = partial(connection.call, form="tool")
            through = page_through(committed_page(call, run_id, dataset_name))
    if records_exhausted(after, through):
        return {"count": 0, "records": []}

    records: list[Any] = []
    truncated = False
    opened: Any = (
        model_opener(run_id)
        if model_opener is not None
        else connection.open_crawl_run(run_id)
    )
    with opened as view:
        for record in view.records(
            Dataset[Any](dataset_name), after=after, through=through, wall=wall
        ):
            if through is not None and record.number > through:
                break
            if len(records) >= _MAX_RECORDS_PER_CALL:
                truncated = True
                break
            records.append(record.model_dump(mode="json"))
            if through is not None and record.number >= through:
                break
    out: dict[str, Any] = {"count": len(records), "records": records}
    if truncated:
        out["truncated"] = True
    return out


async def _call_records_async(
    connection: _AsyncRunOpener, params: Mapping[str, JsonValue]
) -> dict[str, Any]:
    run_id = str(params.get("run_id", ""))
    dataset_name = str(params.get("dataset", ""))
    after = record_number(params.get("after"))
    through = record_number(params.get("through"))
    wall = _optional_bool(params.get("wall"))

    # `run.records` never takes `_meta`, `project`, `accept_plugin_change`, or
    # restricted `settings`; fail closed before calling `dataset.page` or
    # `open_crawl_run`, matching TypeScript `callFoxhoundOperation`.
    assert_unregistered_model_call_safe("run.records", params)

    model_caller = async_model_caller_of(connection)
    model_opener = async_model_crawl_run_opener_of(connection)

    if through is None:
        if model_caller is not None:
            through = page_through(
                await committed_page(
                    lambda op, p: model_caller(op, p, "tool"), run_id, dataset_name
                )
            )
        elif isinstance(connection, AsyncFoxhoundCaller):
            call = partial(connection.call, form="tool")
            through = page_through(await committed_page(call, run_id, dataset_name))
    if records_exhausted(after, through):
        return {"count": 0, "records": []}

    records: list[Any] = []
    truncated = False
    opened: Any = (
        await model_opener(run_id)
        if model_opener is not None
        else await connection.open_crawl_run(run_id)
    )
    async with opened as view:
        async for record in view.records(
            Dataset[Any](dataset_name), after=after, through=through, wall=wall
        ):
            if through is not None and record.number > through:
                break
            if len(records) >= _MAX_RECORDS_PER_CALL:
                truncated = True
                break
            records.append(record.model_dump(mode="json"))
            if through is not None and record.number >= through:
                break
    out: dict[str, Any] = {"count": len(records), "records": records}
    if truncated:
        out["truncated"] = True
    return out


class FoxhoundTool(GoodfetchLangChainTool):
    """One Foxhound catalog operation projected as a LangChain `BaseTool`."""

    _product_name: ClassVar[str] = "Foxhound"

    def __init__(self, *, connection: FoxhoundConnection, spec: McpToolSpec) -> None:
        """Builds a LangChain tool backed by `connection` for `spec`."""
        super().__init__(connection=connection, spec=spec)

    def _invoke_sync(self, params: Mapping[str, JsonValue]) -> object:
        if self.operation == "run.records" and hasattr(
            self._connection, "open_crawl_run"
        ):
            return _call_records_sync(self._connection, params)
        return super()._invoke_sync(params)

    async def _invoke_async(self, params: Mapping[str, JsonValue]) -> object:
        if self.operation == "run.records" and hasattr(
            self._connection, "open_crawl_run"
        ):
            if inspect.iscoroutinefunction(self._connection.call):
                return await _call_records_async(self._connection, params)
            return await anyio.to_thread.run_sync(
                lambda: _call_records_sync(self._connection, params)
            )
        return await super()._invoke_async(params)


def foxhound_tools(
    connection: FoxhoundConnection,
    *,
    profile: FoxhoundMcpProfile = "crawl",
) -> list[FoxhoundTool]:
    """Returns LangChain tools for Foxhound's chosen MCP profile (`crawl` by default).

    The returned tools include Collie's tools where the profile includes them,
    work directly with both LangChain and LangGraph, and announce naming form
    `"tool"` on every call (ADRs 0011, 0070, 0095 and 0099).
    """
    return build_tools(FoxhoundTool, connection, foxhound_mcp_tools(profile))

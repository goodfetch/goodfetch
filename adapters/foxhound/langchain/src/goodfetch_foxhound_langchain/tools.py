"""Foxhound's LangChain and LangGraph tools for Python (ADRs 0011, 0070, 0095, 0099).

Projects Foxhound's canonical MCP tool profiles (default `crawl`, including
Collie's tools) onto `langchain_core.tools.BaseTool` subclasses usable with
both LangChain and LangGraph. Loads no AI provider or Playwright on import.
"""

from __future__ import annotations

import inspect
import json
from functools import cache
from typing import TYPE_CHECKING, Any, Protocol, cast, runtime_checkable

import anyio.to_thread
from goodfetch_collie_client.generated.mcp_tools import (
    McpOperationClass,
    McpToolSpec,
)
from goodfetch_collie_client.goodfetch_error import GoodfetchError
from goodfetch_foxhound.crawl import Dataset
from goodfetch_foxhound.generated.mcp_tools import (
    FoxhoundMcpProfile,
    foxhound_mcp_tools,
)
from langchain_core.tools import BaseTool, ToolException
from pydantic import BaseModel, ConfigDict, Field, PrivateAttr, create_model

if TYPE_CHECKING:
    from collections.abc import Mapping

    from goodfetch_collie_client.generated.models import Form
    from goodfetch_foxhound.crawl_run_view import AsyncCrawlRunView, CrawlRunView
    from langchain_core.callbacks import (
        AsyncCallbackManagerForToolRun,
        CallbackManagerForToolRun,
    )
    from pydantic import JsonValue

__all__ = [
    "FoxhoundMcpProfile",
    "FoxhoundTool",
    "McpOperationClass",
    "foxhound_tools",
]


@runtime_checkable
class SyncFoxhoundCaller(Protocol):
    """Sync Foxhound connection interface accepted by `foxhound_tools`."""

    def call(
        self,
        operation: str,
        params: Mapping[str, JsonValue] | None = None,
        *,
        form: Form | str | None = None,
    ) -> JsonValue:
        """Sends one raw catalog call synchronously."""
        ...


@runtime_checkable
class AsyncFoxhoundCaller(Protocol):
    """Async Foxhound connection interface accepted by `foxhound_tools`."""

    async def call(
        self,
        operation: str,
        params: Mapping[str, JsonValue] | None = None,
        *,
        form: Form | str | None = None,
    ) -> JsonValue:
        """Sends one raw catalog call asynchronously."""
        ...


FoxhoundConnection = SyncFoxhoundCaller | AsyncFoxhoundCaller


def _pascal(name: str) -> str:
    return "".join(part.capitalize() for part in name.split("_") if part)


def _python_type(schema: Mapping[str, Any], *, required: bool) -> object:
    schema_type = schema.get("type")
    if schema_type == "string":
        return str if required else str | None
    if schema_type == "integer":
        return int if required else int | None
    if schema_type == "number":
        return (float | int) if required else (float | int | None)
    if schema_type == "boolean":
        return bool if required else bool | None
    if schema_type == "array":
        return list[Any] if required else list[Any] | None
    if schema_type == "object":
        return dict[str, Any] if required else dict[str, Any] | None
    return Any


@cache
def _input_model_for(tool_name: str, schema_json: str) -> type[BaseModel]:
    schema = cast("dict[str, Any]", json.loads(schema_json))
    raw_props: object = schema.get("properties")
    properties: dict[str, Any] = (
        cast("dict[str, Any]", raw_props) if isinstance(raw_props, dict) else {}
    )
    raw_required: object = schema.get("required")
    required: set[str] = (
        {item for item in cast("list[object]", raw_required) if isinstance(item, str)}
        if isinstance(raw_required, list)
        else set()
    )

    fields: dict[str, Any] = {}
    for prop_name, prop_schema in properties.items():
        prop_map: Mapping[str, Any] = (
            cast("dict[str, Any]", prop_schema) if isinstance(prop_schema, dict) else {}
        )
        is_required = prop_name in required
        annotation = _python_type(prop_map, required=is_required)
        description: object = prop_map.get("description")
        desc = description if isinstance(description, str) else None
        if is_required:
            fields[prop_name] = (annotation, Field(description=desc))
        else:
            # LangChain builds its argument list from the model's serialized fields.
            # Some optional arguments use None here but disallow null on the wire.
            nullable = "null" in prop_map.get("type", ()) or {"type": "null"} in (
                prop_map.get("anyOf", ())
            )
            fields[prop_name] = (
                annotation,
                Field(
                    default=None,
                    description=desc,
                    exclude_if=None if nullable else lambda value: value is None,
                ),
            )

    model_config = ConfigDict(extra="allow")
    return create_model(
        f"{_pascal(tool_name)}Input",
        __config__=model_config,
        **fields,
    )


def _format_error(error: GoodfetchError, fallback_operation: str) -> str:
    payload: dict[str, Any] = {
        "code": error.code,
        "group": error.group,
        "retryable": error.retryable,
        "message": str(error),
        "operation": error.operation or fallback_operation,
    }
    if error.fix is not None:
        payload["fix"] = error.fix
    if error.target is not None:
        payload["target"] = error.target
    if error.url is not None:
        payload["url"] = error.url
    if error.observed is not None:
        payload["observed"] = error.observed
    if error.limit is not None:
        # The SDK keeps engine enum values as strings, including newer ones.
        payload["limit"] = error.limit.model_dump(
            mode="json", exclude_unset=True, serialize_as_any=True
        )
    if error.details:
        payload["details"] = dict(error.details)
    return json.dumps({"ok": False, "error": payload})


# Maximum committed Records collected per `run_records` tool call, matching
# `goodfetch-mcp` (`MAX_RECORDS_PER_CALL`).
_MAX_RECORDS_PER_CALL = 10_000


def _optional_int(value: object) -> int | None:
    return value if isinstance(value, int) and not isinstance(value, bool) else None


def _optional_bool(value: object) -> bool | None:
    return value if isinstance(value, bool) else None


@runtime_checkable
class _SyncRunOpener(Protocol):
    def open_crawl_run(self, run_id: str) -> CrawlRunView: ...


@runtime_checkable
class _SyncCaller(Protocol):
    def call(
        self,
        operation: str,
        params: Mapping[str, JsonValue] | None = None,
        *,
        form: Form | str | None = None,
    ) -> JsonValue: ...


@runtime_checkable
class _AsyncRunOpener(Protocol):
    async def open_crawl_run(self, run_id: str) -> AsyncCrawlRunView: ...


@runtime_checkable
class _AsyncCaller(Protocol):
    async def call(
        self,
        operation: str,
        params: Mapping[str, JsonValue] | None = None,
        *,
        form: Form | str | None = None,
    ) -> JsonValue: ...


def _call_records_sync(
    connection: _SyncRunOpener, params: Mapping[str, JsonValue]
) -> dict[str, Any]:
    run_id = str(params.get("run_id", ""))
    dataset_name = str(params.get("dataset", ""))
    after = _optional_int(params.get("after"))
    through = _optional_int(params.get("through"))
    wall = _optional_bool(params.get("wall"))

    if through is None and isinstance(connection, _SyncCaller):
        page = connection.call(
            "dataset.page",
            {"run_id": run_id, "dataset": dataset_name, "columns": [], "limit": 1},
            form="tool",
        )
        if isinstance(page, dict):
            through = _optional_int(cast("dict[str, object]", page).get("through"))

    if through is not None and (
        through == 0 or (after is not None and after >= through)
    ):
        return {"count": 0, "records": []}

    records: list[Any] = []
    truncated = False
    with connection.open_crawl_run(run_id) as view:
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
    after = _optional_int(params.get("after"))
    through = _optional_int(params.get("through"))
    wall = _optional_bool(params.get("wall"))

    if through is None and isinstance(connection, _AsyncCaller):
        page = await connection.call(
            "dataset.page",
            {"run_id": run_id, "dataset": dataset_name, "columns": [], "limit": 1},
            form="tool",
        )
        if isinstance(page, dict):
            through = _optional_int(cast("dict[str, object]", page).get("through"))

    if through is not None and (
        through == 0 or (after is not None and after >= through)
    ):
        return {"count": 0, "records": []}

    records: list[Any] = []
    truncated = False
    async with await connection.open_crawl_run(run_id) as view:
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


class FoxhoundTool(BaseTool):
    """One Foxhound catalog operation projected as a LangChain `BaseTool`."""

    operation: str
    _connection: Any = PrivateAttr()
    _spec: McpToolSpec | None = PrivateAttr(default=None)

    def __init__(
        self,
        *,
        connection: FoxhoundConnection,
        spec: McpToolSpec,
    ) -> None:
        """Builds a LangChain tool backed by `connection` for `spec`."""
        super().__init__(
            name=spec.name,
            description=spec.description,
            operation=spec.operation,
            metadata={
                "read_only": spec.read_only,
                "operation_class": spec.operation_class,
                "destructive": spec.destructive,
                "idempotent": spec.idempotent,
                "open_world": spec.open_world,
            },
        )
        self._connection = connection
        self._spec = spec

    def __getattribute__(self, name: str) -> object:
        """Lazily builds and caches the Pydantic `args_schema` model on first access."""
        value: object = super().__getattribute__(name)
        if name == "args_schema" and value is None:
            private: object = super().__getattribute__("__pydantic_private__")
            spec: object = (
                cast("dict[str, object]", private).get("_spec")
                if isinstance(private, dict)
                else None
            )
            if isinstance(spec, McpToolSpec):
                schema_json = json.dumps(spec.input_schema, sort_keys=True)
                model = _input_model_for(spec.name, schema_json)
                super().__setattr__("args_schema", model)
                return model
        return value

    def _sole_required_argument(self) -> str:
        schema = self.args_schema
        required = (
            [name for name, field in schema.model_fields.items() if field.is_required()]
            if isinstance(schema, type) and issubclass(schema, BaseModel)
            else []
        )
        if len(required) != 1:
            msg = (
                f"{self.name}: a string input needs exactly one required argument, "
                f"and this tool has {len(required)}; pass a dictionary of named "
                "arguments"
            )
            raise ToolException(msg)
        return required[0]

    def _parse_input(
        self, tool_input: str | dict[str, Any], tool_call_id: str | None
    ) -> str | dict[str, Any]:
        if isinstance(tool_input, str):
            # LangChain would pass a string positionally. The engine takes named
            # arguments only.
            tool_input = {self._sole_required_argument(): tool_input}
        parsed = super()._parse_input(tool_input, tool_call_id)
        if isinstance(parsed, dict):
            # LangChain adds None defaults. Only an explicit null disables a timeout.
            return {key: value for key, value in parsed.items() if key in tool_input}
        return parsed

    def _run(
        self,
        *args: object,
        run_manager: CallbackManagerForToolRun | None = None,
        **params: JsonValue,
    ) -> str:
        del args, run_manager
        call_fn = self._connection.call
        if inspect.iscoroutinefunction(call_fn):
            msg = (
                f"{self.name}: cannot invoke synchronously on an async Foxhound "
                "connection; use `ainvoke` or pass a synchronous `Foxhound` connection"
            )
            raise TypeError(msg)
        try:
            if self.operation == "run.records" and hasattr(
                self._connection, "open_crawl_run"
            ):
                result: object = _call_records_sync(self._connection, params)
            else:
                result = call_fn(self.operation, params, form="tool")
        except GoodfetchError as error:
            return _format_error(error, self.operation)
        return json.dumps({"ok": True, "result": result})

    async def _arun(
        self,
        *args: object,
        run_manager: AsyncCallbackManagerForToolRun | None = None,
        **params: JsonValue,
    ) -> str:
        del args, run_manager
        call_fn = self._connection.call
        try:
            if self.operation == "run.records" and hasattr(
                self._connection, "open_crawl_run"
            ):
                if inspect.iscoroutinefunction(call_fn):
                    result: object = await _call_records_async(self._connection, params)
                else:
                    result = await anyio.to_thread.run_sync(
                        lambda: _call_records_sync(self._connection, params)
                    )
            elif inspect.iscoroutinefunction(call_fn):
                result = await call_fn(self.operation, params, form="tool")
            else:
                result = await anyio.to_thread.run_sync(
                    lambda: call_fn(self.operation, params, form="tool")
                )
        except GoodfetchError as error:
            return _format_error(error, self.operation)
        return json.dumps({"ok": True, "result": result})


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
    return [
        FoxhoundTool(connection=connection, spec=spec)
        for spec in foxhound_mcp_tools(profile)
    ]

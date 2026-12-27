"""Shared LangChain `BaseTool` machinery for Python adapters (ADRs 0070, 0095).

Synced by `xtask codegen` into both `goodfetch_collie_langchain` and
`goodfetch_foxhound_langchain` so neither wheel depends on the other while
sharing the canonical Pydantic input-model synthesizer, Goodfetch Error
formatter, and `BaseTool` dispatch logic.
"""

from __future__ import annotations

import inspect
import json
from functools import cache
from typing import (
    TYPE_CHECKING,
    Any,
    ClassVar,
    Protocol,
    TypeVar,
    cast,
    runtime_checkable,
)

import anyio.to_thread
from goodfetch_collie_client.generated.mcp_tools import McpToolSpec
from goodfetch_collie_client.goodfetch_error import GoodfetchError
from langchain_core.tools import BaseTool, ToolException
from pydantic import BaseModel, ConfigDict, Field, PrivateAttr, create_model

if TYPE_CHECKING:
    from collections.abc import Iterable, Mapping

    from goodfetch_collie_client.generated.models import Form
    from langchain_core.callbacks import (
        AsyncCallbackManagerForToolRun,
        CallbackManagerForToolRun,
    )
    from pydantic import JsonValue


@runtime_checkable
class SyncToolCaller(Protocol):
    """Sync Product connection interface accepted by LangChain tool factories."""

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
class AsyncToolCaller(Protocol):
    """Async Product connection interface accepted by LangChain tool factories."""

    async def call(
        self,
        operation: str,
        params: Mapping[str, JsonValue] | None = None,
        *,
        form: Form | str | None = None,
    ) -> JsonValue:
        """Sends one raw catalog call asynchronously."""
        ...


ToolConnection = SyncToolCaller | AsyncToolCaller

_ToolT = TypeVar("_ToolT", bound="GoodfetchLangChainTool")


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


def format_error(error: GoodfetchError, fallback_operation: str) -> str:
    """Formats a `GoodfetchError` onto the canonical JSON tool-error envelope."""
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


class GoodfetchLangChainTool(BaseTool):
    """Base LangChain `BaseTool` projecting one Goodfetch catalog operation."""

    _product_name: ClassVar[str] = "Goodfetch"

    operation: str
    _connection: Any = PrivateAttr()
    _spec: McpToolSpec | None = PrivateAttr(default=None)

    def __init__(
        self,
        *,
        connection: ToolConnection,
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

    def _to_args_and_kwargs(
        self, tool_input: str | dict[str, Any], tool_call_id: str | None
    ) -> tuple[tuple[str, ...], dict[str, Any]]:
        if isinstance(tool_input, str):
            # Name the argument before LangChain skips parsing for empty schemas.
            tool_input = {self._sole_required_argument(): tool_input}
        args, kwargs = super()._to_args_and_kwargs(tool_input, tool_call_id)
        # LangChain adds None defaults. Only an explicit null disables a timeout.
        return args, {key: value for key, value in kwargs.items() if key in tool_input}

    def _invoke_sync(self, params: Mapping[str, JsonValue]) -> object:
        return self._connection.call(self.operation, params, form="tool")

    async def _invoke_async(self, params: Mapping[str, JsonValue]) -> object:
        call_fn = self._connection.call
        if inspect.iscoroutinefunction(call_fn):
            return await call_fn(self.operation, params, form="tool")
        return await anyio.to_thread.run_sync(
            lambda: call_fn(self.operation, params, form="tool")
        )

    def _run(
        self,
        *args: object,
        run_manager: CallbackManagerForToolRun | None = None,
        **params: JsonValue,
    ) -> str:
        del args, run_manager
        if inspect.iscoroutinefunction(self._connection.call):
            product = self._product_name
            msg = (
                f"{self.name}: cannot invoke synchronously on an async {product} "
                f"connection; use `ainvoke` or pass a synchronous `{product}` "
                "connection"
            )
            raise TypeError(msg)
        try:
            result = self._invoke_sync(params)
        except GoodfetchError as error:
            return format_error(error, self.operation)
        return json.dumps({"ok": True, "result": result})

    async def _arun(
        self,
        *args: object,
        run_manager: AsyncCallbackManagerForToolRun | None = None,
        **params: JsonValue,
    ) -> str:
        del args, run_manager
        try:
            result = await self._invoke_async(params)
        except GoodfetchError as error:
            return format_error(error, self.operation)
        return json.dumps({"ok": True, "result": result})


def build_tools(
    tool_cls: type[_ToolT],
    connection: ToolConnection,
    specs: Iterable[McpToolSpec],
) -> list[_ToolT]:
    """Constructs one `tool_cls` instance per MCP tool spec."""
    return [tool_cls(connection=connection, spec=spec) for spec in specs]

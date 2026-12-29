"""Shared LangChain `BaseTool` machinery for Python adapters (ADRs 0070, 0095).

Synced by `xtask codegen` into both `goodfetch_collie_langchain` and
`goodfetch_foxhound_langchain` so neither wheel depends on the other while
sharing the canonical Pydantic input-model synthesizer, Goodfetch Error
formatter, and `BaseTool` dispatch logic.
"""

from __future__ import annotations

import inspect
import json
from collections.abc import Mapping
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
from goodfetch_collie_client._internal import (
    async_model_caller_of,
    sync_model_caller_of,
)
from goodfetch_collie_client.generated.mcp_tools import McpToolSpec
from goodfetch_collie_client.goodfetch_error import GoodfetchError
from langchain_core.tools import BaseTool, ToolException
from pydantic import BaseModel, ConfigDict, Field, PrivateAttr, create_model

from .generated._model_guard import (
    UNREGISTERED_PRIVILEGED_OP_PREFIXES,
    UNREGISTERED_PRIVILEGED_OPS,
    UNREGISTERED_RESTRICTED_NAMESPACES,
    UNREGISTERED_RESTRICTED_SETTING_KEYS,
)

if TYPE_CHECKING:
    from collections.abc import Iterable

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


class UnregisteredModelCallError(Exception):
    """Fail-closed refusal when a custom connection lacks per-call model tagging."""

    def __init__(self, payload: dict[str, Any]) -> None:
        super().__init__(str(payload.get("message", "")))
        self.payload = payload


def _matched_restricted_setting_key(key: str) -> str | None:
    if key in UNREGISTERED_RESTRICTED_SETTING_KEYS:
        return key
    dot = key.find(".")
    while dot != -1:
        prefix = key[:dot]
        if prefix in UNREGISTERED_RESTRICTED_SETTING_KEYS:
            return prefix
        dot = key.find(".", dot + 1)
    return None


def _find_restricted_setting(value: object, prefix: str = "") -> str | None:
    if not isinstance(value, Mapping):
        return None
    mapping = cast("Mapping[object, object]", value)
    for raw_key, nested in mapping.items():
        if not isinstance(raw_key, str):
            continue
        full = raw_key if not prefix else f"{prefix}.{raw_key}"
        matched = _matched_restricted_setting_key(full)
        if matched is not None:
            return matched
        if isinstance(nested, Mapping):
            found = _find_restricted_setting(
                cast("Mapping[object, object]", nested), full
            )
            if found is not None:
                return found
        elif full in UNREGISTERED_RESTRICTED_NAMESPACES:
            return full
    return None


def _find_restricted_setting_in_labels(labels: object) -> str | None:
    if isinstance(labels, list):
        for entry in cast("list[object]", labels):
            if isinstance(entry, Mapping):
                found = _find_restricted_setting(
                    cast("Mapping[object, object]", entry).get("settings")
                )
                if found is not None:
                    return found
        return None
    if isinstance(labels, Mapping):
        for entry in cast("Mapping[object, object]", labels).values():
            if isinstance(entry, Mapping):
                found = _find_restricted_setting(
                    cast("Mapping[object, object]", entry).get("settings")
                )
                if found is not None:
                    return found
    return None


def _find_restricted_setting_in_params(params: Mapping[object, object]) -> str | None:
    direct = _find_restricted_setting(params.get("settings"))
    if direct is not None:
        return direct
    recipe = params.get("recipe")
    if isinstance(recipe, Mapping):
        from_recipe = _find_restricted_setting(
            cast("Mapping[object, object]", recipe).get("settings")
        )
        if from_recipe is not None:
            return from_recipe
    declaration = params.get("declaration")
    if isinstance(declaration, Mapping):
        decl_map = cast("Mapping[object, object]", declaration)
        from_decl = _find_restricted_setting(decl_map.get("settings"))
        if from_decl is not None:
            return from_decl
        from_decl_labels = _find_restricted_setting_in_labels(decl_map.get("labels"))
        if from_decl_labels is not None:
            return from_decl_labels
    from_labels = _find_restricted_setting_in_labels(params.get("labels"))
    if from_labels is not None:
        return from_labels
    definition = params.get("definition")
    if isinstance(definition, Mapping):
        def_map = cast("Mapping[object, object]", definition)
        from_def = _find_restricted_setting(def_map.get("settings"))
        if from_def is not None:
            return from_def
        target = def_map.get("target")
        if isinstance(target, Mapping):
            target_map = cast("Mapping[object, object]", target)
            from_target = _find_restricted_setting(target_map.get("settings"))
            if from_target is not None:
                return from_target
            run_params = target_map.get("run")
            if isinstance(run_params, Mapping):
                return _find_restricted_setting_in_params(
                    cast("Mapping[object, object]", run_params)
                )
    return None


def _nested_scheduled_run_params(
    params: Mapping[object, object],
) -> Mapping[object, object] | None:
    definition = params.get("definition")
    if not isinstance(definition, Mapping):
        return None
    target = cast("Mapping[object, object]", definition).get("target")
    if not isinstance(target, Mapping):
        return None
    run_params = cast("Mapping[object, object]", target).get("run")
    if isinstance(run_params, Mapping):
        return cast("Mapping[object, object]", run_params)
    return None


def assert_unregistered_model_call_safe(
    operation: str, params: Mapping[str, JsonValue]
) -> None:
    """Refuses privileged ops, `project`, or restricted settings on custom links."""
    if "_meta" in params:
        raise UnregisteredModelCallError(
            {
                "code": "invalid_params",
                "group": "program",
                "retryable": False,
                "operation": operation,
                "message": (
                    f"{operation}: `_meta` is the call's envelope, which the SDK writes"
                ),
                "fix": "Leave `_meta` out of its params.",
            }
        )
    if operation in UNREGISTERED_PRIVILEGED_OPS or operation.startswith(
        UNREGISTERED_PRIVILEGED_OP_PREFIXES
    ):
        raise UnregisteredModelCallError(
            {
                "code": "person_required",
                "group": "refused",
                "retryable": False,
                "operation": operation,
                "message": (
                    f"{operation}: requires a person and cannot run through a model "
                    "adapter on an unverified custom Connection"
                ),
                "fix": (
                    "Use a Goodfetch SDK Connection or run this operation directly "
                    "as a person."
                ),
            }
        )
    params_obj = cast("Mapping[object, object]", params)
    scheduled_run = _nested_scheduled_run_params(params_obj)
    if params.get("project") is not None or (
        scheduled_run is not None and scheduled_run.get("project") is not None
    ):
        raise UnregisteredModelCallError(
            {
                "code": "setting_locked",
                "group": "refused",
                "retryable": False,
                "operation": operation,
                "message": (
                    f"{operation}: a model call on a custom Connection without "
                    "per-call caller separation cannot pass `project` configuration"
                ),
                "fix": (
                    "Pass a Goodfetch SDK Connection (`Collie`, `AsyncCollie`, "
                    "`Foxhound`, or `AsyncFoxhound`) or configure project settings "
                    "outside model tool arguments."
                ),
            }
        )
    if params.get("accept_plugin_change") is not None or (
        scheduled_run is not None
        and scheduled_run.get("accept_plugin_change") is not None
    ):
        raise UnregisteredModelCallError(
            {
                "code": "person_required",
                "group": "refused",
                "retryable": False,
                "operation": operation,
                "message": (
                    f"{operation}: a model call cannot grant `accept_plugin_change`"
                ),
                "fix": (
                    "Approve plugin changes directly from trusted program code or as a "
                    "person."
                ),
            }
        )
    if operation == "run.new_session" and params.get("source") is not None:
        raise UnregisteredModelCallError(
            {
                "code": "person_required",
                "group": "refused",
                "retryable": False,
                "operation": operation,
                "message": (
                    f"{operation}: a model call on a custom Connection without "
                    "per-call caller separation cannot open a Session with `source`"
                ),
                "fix": (
                    "Use a Goodfetch SDK Connection (`Collie`, `AsyncCollie`, "
                    "`Foxhound`, or `AsyncFoxhound`) so login-source approval is "
                    "enforced, or configure the Session source in trusted program code."
                ),
            }
        )
    if params.get("force") is True:
        raise UnregisteredModelCallError(
            {
                "code": "setting_locked",
                "group": "refused",
                "retryable": False,
                "operation": operation,
                "message": (
                    f"{operation}: a model call on a custom Connection without "
                    "per-call caller separation cannot set `force: true`"
                ),
                "fix": (
                    "Use a Goodfetch SDK Connection (`Collie`, `AsyncCollie`, "
                    "`Foxhound`, or `AsyncFoxhound`), or leave `force` out of the "
                    "call unless trusted layers enable `action.force`."
                ),
                "details": {"key": "action.force"},
            }
        )
    restricted = _find_restricted_setting_in_params(params_obj)
    if restricted is not None:
        raise UnregisteredModelCallError(
            {
                "code": "setting_locked",
                "group": "refused",
                "retryable": False,
                "operation": operation,
                "message": (
                    f"{operation}: a model call on a custom Connection without "
                    f"per-call caller separation cannot set `{restricted}`"
                ),
                "fix": (
                    "Use a Goodfetch SDK Connection (`Collie`, `AsyncCollie`, "
                    "`Foxhound`, or `AsyncFoxhound`) and configure privileged settings "
                    "on the trusted Connection or in configuration."
                ),
                "details": {"key": restricted},
            }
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
        caller = sync_model_caller_of(self._connection)
        if caller is not None:
            return caller(self.operation, params, "tool")
        assert_unregistered_model_call_safe(self.operation, params)
        return self._connection.call(self.operation, params, form="tool")

    async def _invoke_async(self, params: Mapping[str, JsonValue]) -> object:
        async_caller = async_model_caller_of(self._connection)
        if async_caller is not None:
            return await async_caller(self.operation, params, "tool")
        sync_caller = sync_model_caller_of(self._connection)
        if sync_caller is not None:
            return await anyio.to_thread.run_sync(
                lambda: sync_caller(self.operation, params, "tool")
            )
        assert_unregistered_model_call_safe(self.operation, params)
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
        except UnregisteredModelCallError as error:
            return json.dumps({"ok": False, "error": error.payload})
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
        except UnregisteredModelCallError as error:
            return json.dumps({"ok": False, "error": error.payload})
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

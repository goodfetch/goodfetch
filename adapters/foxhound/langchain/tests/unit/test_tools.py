"""Unit tests for `goodfetch-foxhound-langchain` (ADRs 0011, 0070, 0095, 0099).

Covers `ToolsUnitTests` from pinned `langchain-tests` on every generated
Foxhound Python tool, converted OpenAI/LangChain tool snapshots per profile,
kept-off operation checks, `form="tool"` + `GoodfetchError` formatting, and
`run_records` forwarding `through` and `wall`.
"""

from __future__ import annotations

import json
import os
from pathlib import Path
from typing import TYPE_CHECKING, Any, cast

import pytest
from goodfetch_foxhound.generated.mcp_tools import (
    FOXHOUND_MCP_PROFILES,
    FOXHOUND_MCP_TOOLS,
    KEPT_OFF_OPERATIONS,
    FoxhoundMcpProfile,
    McpToolSpec,
    foxhound_mcp_tools,
)
from goodfetch_foxhound.testing import async_connect_over, connect_over
from goodfetch_foxhound_langchain import FoxhoundTool, foxhound_tools
from goodfetch_test_support import Finished, play_script
from goodfetch_test_support.langchain_model import BindToolsChatModel, invoke_scripted
from langchain import agents
from langchain_core.messages import HumanMessage, ToolMessage
from langchain_core.tools import ToolException
from langchain_core.utils.function_calling import convert_to_openai_tool
from langchain_tests.unit_tests import ToolsUnitTests

if TYPE_CHECKING:
    from collections.abc import Iterator, Mapping

    from goodfetch_foxhound import AsyncFoxhound, Foxhound
    from goodfetch_test_support.langchain_model import AgentFactory, Dispatch
    from langchain.agents.middleware.types import InputAgentState, OutputAgentState
    from langchain_core.runnables import Runnable

ALL_PROFILES: tuple[FoxhoundMcpProfile, ...] = (
    "crawl",
    "data",
    "browser",
    "agent",
    "run",
    "code",
    "full",
)
SNAPSHOT_DIR = Path(__file__).parent / "snapshots"
TOOLS_SNAPSHOT = SNAPSHOT_DIR / "tools_snapshot.json"


@pytest.fixture(scope="module")
def schema_client() -> Iterator[Foxhound]:
    """The schema-only cases must perform no calls after hello."""
    played = play_script("sdk-python/connect/foxhound-accepted.json")
    with connect_over(played.transport) as client:
        yield client
    assert played.done() == Finished()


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
    example = _example_params(spec)

    @pytest.mark.covers("adapter:langchain", "story:11-1137")
    class _GeneratedToolUnitTests(ToolsUnitTests):
        @pytest.fixture(autouse=True)
        def _bind_client(self, schema_client: Foxhound) -> None:
            self._client = schema_client

        @property
        def tool_constructor(self) -> type[FoxhoundTool]:
            return FoxhoundTool

        @property
        def tool_constructor_params(self) -> dict[str, Any]:
            return {"connection": self._client, "spec": spec}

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
def test_converted_tools_snapshot_per_profile(schema_client: Foxhound) -> None:
    """Snapshots converted OpenAI/LangChain tools for every Foxhound profile."""
    forbidden_tool_names = {op.replace(".", "_") for op in KEPT_OFF_OPERATIONS}
    summary: dict[str, list[dict[str, Any]]] = {}

    for profile in ALL_PROFILES:
        tools = foxhound_tools(schema_client, profile=profile)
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
            entries.append(
                {
                    "name": fn["name"],
                    "description": description,
                    "parameters": params_dict,
                    "read_only": (item.metadata or {}).get("read_only"),
                    "operation_class": (item.metadata or {}).get("operation_class"),
                }
            )
        summary[profile] = entries

    assert "session_take_control" in forbidden_tool_names
    assert "session_hand_back" in forbidden_tool_names
    assert [item.name for item in foxhound_tools(schema_client)] == [
        spec.name for spec in foxhound_mcp_tools("crawl")
    ]
    assert "crawl_start" in FOXHOUND_MCP_PROFILES["crawl"]
    assert "page_goto" in FOXHOUND_MCP_PROFILES["browser"]

    if os.environ.get("UPDATE_SNAPSHOTS") == "1":
        rendered = json.dumps(summary, indent=2, sort_keys=True) + "\n"
        SNAPSHOT_DIR.mkdir(parents=True, exist_ok=True)
        TOOLS_SNAPSHOT.write_text(rendered, encoding="utf-8")
    assert TOOLS_SNAPSHOT.is_file(), (
        f"missing snapshot {TOOLS_SNAPSHOT}; run with UPDATE_SNAPSHOTS=1"
    )
    assert summary == json.loads(TOOLS_SNAPSHOT.read_text(encoding="utf-8"))


def _call(
    script: str, dispatch: Dispatch, name: str, args: dict[str, Any]
) -> dict[str, Any]:
    model = BindToolsChatModel.for_tool_call(name, args)

    def agent(
        client: Foxhound | AsyncFoxhound,
        api: AgentFactory[InputAgentState, OutputAgentState[Any]] = agents,
    ) -> Runnable[InputAgentState, OutputAgentState[Any]]:
        tool = next(t for t in foxhound_tools(client, profile="full") if t.name == name)
        return api.create_agent(model=model, tools=[tool], context_schema=type(None))

    inputs: InputAgentState = {"messages": [HumanMessage(content="Call the tool")]}
    result = invoke_scripted(
        script, dispatch, connect_over, async_connect_over, agent, inputs
    )
    message = result["messages"][-2]
    assert isinstance(message, ToolMessage)
    assert message.name == name
    assert message.tool_call_id == name
    assert isinstance(message.content, str)
    return json.loads(message.content)


@pytest.mark.covers("adapter:langchain", "story:11-1137")
@pytest.mark.parametrize(
    ("case", "options"),
    [
        pytest.param("omitted", {}, id="omitted"),
        pytest.param("null", {"timeout": None}, id="null"),
        pytest.param("positive", {"timeout": 1500}, id="positive"),
    ],
)
@pytest.mark.parametrize("dispatch", ["invoke", "ainvoke", "offload"])
def test_page_goto_preserves_timeout(
    case: str, options: dict[str, int | None], dispatch: Dispatch
) -> None:
    """Forward an explicit timeout, including null, and leave an absent one unset."""
    payload = _call(
        f"sdk-python/langchain/foxhound-goto-{case}.json",
        dispatch,
        "page_goto",
        {"page_id": "page-1", "url": "https://shop.test/missing", **options},
    )

    assert payload["ok"] is True
    assert payload["result"]["response"]["status"] == 404


@pytest.mark.covers("adapter:langchain", "story:11-1137")
@pytest.mark.parametrize("dispatch", ["invoke", "ainvoke", "offload"])
def test_zero_timeout_returns_the_setting_error_and_limit(dispatch: Dispatch) -> None:
    """Expose the engine's setting error and the rejected argument in tool JSON."""
    payload = _call(
        "sdk-python/langchain/foxhound-goto-zero.json",
        dispatch,
        "page_goto",
        {"page_id": "page-1", "url": "https://shop.test/missing", "timeout": 0},
    )

    assert payload["ok"] is False
    assert payload["error"]["code"] == "setting_invalid"
    assert payload["error"]["limit"] == {
        "key": "timeout.navigation",
        "layer": "run",
        "origin": "argument",
        "value": 0,
    }


@pytest.mark.covers("adapter:langchain", "story:11-1137")
@pytest.mark.parametrize("dispatch", ["invoke", "ainvoke", "offload"])
def test_string_input_names_the_only_required_argument(dispatch: Dispatch) -> None:
    """Only direct LangChain input can be a string. Agent calls always carry a dict."""

    def content(client: Foxhound | AsyncFoxhound) -> FoxhoundTool:
        tools = foxhound_tools(client, profile="browser")
        return next(t for t in tools if t.name == "page_content")

    result = invoke_scripted(
        "sdk-python/langchain/foxhound-content.json",
        dispatch,
        connect_over,
        async_connect_over,
        content,
        "page-1",
    )

    assert json.loads(result) == {"ok": True, "result": {"content": "<p>Example</p>"}}


@pytest.mark.covers("adapter:langchain", "story:11-1137")
def test_string_input_without_one_required_argument_calls_nothing() -> None:
    """Refuse an unnamed input: dropping it here would clear the whole cache."""
    played = play_script("sdk-python/connect/foxhound-accepted.json")
    with connect_over(played.transport) as client:
        tools = foxhound_tools(client, profile="full")
        clear = next(tool for tool in tools if tool.name == "cache_clear")

        with pytest.raises(ToolException):
            clear.invoke("example.test")

    assert played.done() == Finished()


@pytest.mark.covers("adapter:langchain", "story:11-1137")
@pytest.mark.parametrize("dispatch", ["invoke", "ainvoke", "offload"])
def test_string_input_cannot_stop_the_daemon(dispatch: Dispatch) -> None:
    """Reject stray text before LangChain can treat it as an empty argument list."""

    def stop(client: Foxhound | AsyncFoxhound) -> FoxhoundTool:
        tools = foxhound_tools(client, profile="full")
        return next(tool for tool in tools if tool.name == "daemon_stop")

    with pytest.raises(ToolException):
        invoke_scripted(
            "sdk-python/connect/foxhound-accepted.json",
            dispatch,
            connect_over,
            async_connect_over,
            stop,
            "arbitrary",
        )


@pytest.mark.covers("adapter:langchain", "story:11-1137")
@pytest.mark.parametrize("dispatch", ["invoke", "ainvoke", "offload"])
def test_run_start_preserves_nested_null_timeout(dispatch: Dispatch) -> None:
    """Keep nested timeouts and a nullable project while omitting null tags."""
    result = _call(
        "sdk-python/langchain/foxhound-start-nested.json",
        dispatch,
        "run_start",
        {"settings": {"timeout": {"navigation": None}}, "project": None, "tags": None},
    )

    assert result["ok"] is True
    assert result["result"]["lifecycle"] == "running"


@pytest.mark.covers("adapter:langchain", "story:11-1137")
@pytest.mark.parametrize("dispatch", ["invoke", "ainvoke", "offload"])
def test_run_start_only_sends_nullable_options_as_null(dispatch: Dispatch) -> None:
    """Keep explicit nulls where the catalog allows them and omit other defaults."""
    result = _call(
        "sdk-python/langchain/foxhound-start-null.json",
        dispatch,
        "run_start",
        {
            "limits": None,
            "settings": None,
            "tags": None,
            "timeout": None,
            "project": None,
        },
    )

    assert result["ok"] is True
    assert result["result"]["lifecycle"] == "running"


@pytest.mark.covers("adapter:langchain", "story:11-1137")
@pytest.mark.parametrize("dispatch", ["invoke", "ainvoke", "offload"])
def test_run_start_omits_unspecified_parameters(dispatch: Dispatch) -> None:
    """A bare start sends only the tool form, without any timeout or defaults."""
    payload = _call(
        "sdk-python/langchain/foxhound-start-omitted.json", dispatch, "run_start", {}
    )

    assert payload["ok"] is True
    assert payload["result"]["run_id"] == "01ke6p4ym0j8x3v5wq2rtbn7hc"


@pytest.mark.covers("adapter:langchain", "story:11-1137")
@pytest.mark.parametrize(
    "dispatch",
    [pytest.param("invoke", id="sync"), pytest.param("ainvoke", id="async"), "offload"],
)
def test_run_records_stops_at_the_committed_cursor(dispatch: Dispatch) -> None:
    """Probe the Dataset once in tool form and avoid opening a live stream."""
    payload = _call(
        "sdk-python/crawl/run-records-caught-up.json",
        dispatch,
        "run_records",
        {"run_id": "read-run", "dataset": "catalog", "after": 2},
    )

    assert payload == {"ok": True, "result": {"count": 0, "records": []}}


@pytest.mark.covers("adapter:langchain", "story:11-1137")
@pytest.mark.parametrize("dispatch", ["invoke", "ainvoke", "offload"])
@pytest.mark.parametrize(
    ("script", "options"),
    [
        pytest.param(
            "sdk-python/crawl/run-records-caught-up.json", {"after": 3}, id="beyond"
        ),
        pytest.param("sdk-python/langchain/foxhound-empty.json", {}, id="empty"),
        pytest.param(
            "sdk-python/connect/foxhound-accepted.json",
            {"through": 0},
            id="explicit-empty",
        ),
        pytest.param(
            "sdk-python/connect/foxhound-accepted.json",
            {"after": 2, "through": 2},
            id="explicit-caught-up",
        ),
        pytest.param(
            "sdk-python/connect/foxhound-accepted.json",
            {"after": 3, "through": 2},
            id="explicit-beyond",
        ),
    ],
)
def test_run_records_opens_no_stream_when_exhausted(
    script: str, options: dict[str, int], dispatch: Dispatch
) -> None:
    """An explicit ceiling needs no page. Otherwise request exactly one."""
    result = _call(
        script,
        dispatch,
        "run_records",
        {"run_id": "read-run", "dataset": "catalog", **options},
    )

    assert result == {"ok": True, "result": {"count": 0, "records": []}}


@pytest.mark.covers("adapter:langchain", "story:11-1137")
@pytest.mark.parametrize("dispatch", ["invoke", "ainvoke", "offload"])
@pytest.mark.parametrize(
    ("script", "options"),
    [
        pytest.param("explicit", {"through": 2}, id="explicit"),
        pytest.param("implicit", {}, id="implicit"),
        pytest.param("implicit", {"through": True}, id="boolean"),
    ],
)
def test_run_records_forwards_the_ceiling_and_wall_filter(
    script: str, options: dict[str, int], dispatch: Dispatch
) -> None:
    """A boolean agent argument must not suppress the page read as Record 1."""
    payload = _call(
        f"sdk-python/langchain/foxhound-records-{script}.json",
        dispatch,
        "run_records",
        {
            "run_id": "read-run",
            "dataset": "catalog",
            "after": 1,
            "wall": False,
            **options,
        },
    )

    assert payload["ok"] is True
    assert payload["result"]["count"] == 1
    [record] = payload["result"]["records"]
    assert record["number"] == 2
    assert record["value"] == {"sku": "SKU-2"}
    assert record["committed_at"] == "2026-03-04T05:06:07.123000Z"


@pytest.mark.covers("adapter:langchain", "story:11-1137")
@pytest.mark.parametrize("dispatch", ["invoke", "ainvoke", "offload"])
def test_run_report_keeps_the_error_code_and_fix(
    dispatch: Dispatch,
) -> None:
    """A failed report keeps the Error code and recovery advice in the tool reply."""
    payload = _call(
        "sdk-python/langchain/foxhound-report-missing.json",
        dispatch,
        "run_report",
        {"run_id": "missing-run"},
    )

    assert payload["ok"] is False
    assert payload["error"]["code"] == "run_not_found"
    assert payload["error"]["fix"] == "Pass a Run ID listed by `run.list`."


@pytest.mark.covers("adapter:langchain", "story:11-242")
def test_foxhound_tools_builds_pydantic_schemas_lazily_on_demand(
    schema_client: Foxhound,
) -> None:
    """`foxhound_tools` defers Pydantic model creation until a schema is used."""
    built = foxhound_tools(schema_client, profile="full")
    assert len(built) > 1
    assert all(tool.model_dump()["args_schema"] is None for tool in built)

    first_schema = built[0].args_schema
    assert first_schema is not None
    assert built[0].args_schema is first_schema
    assert built[0].model_dump()["args_schema"] is first_schema
    assert all(tool.model_dump()["args_schema"] is None for tool in built[1:])


@pytest.mark.covers("adapter:langchain", "story:11-1137", "story:4-15")
def test_foxhound_unregistered_guards_declaration_and_forged_meta() -> None:
    """Custom connections fail closed on declarations and forged `_meta`."""

    class _CustomFoxhound:
        def __init__(self) -> None:
            self.calls: list[tuple[str, Mapping[str, Any] | None]] = []

        def call(
            self,
            operation: str,
            params: Mapping[str, Any] | None = None,
            *,
            form: object = None,
        ) -> dict[str, Any]:
            self.calls.append((operation, params))
            del form
            return {"run_id": "safe-crawl", "lifecycle": "running"}

    custom = _CustomFoxhound()
    tools = {t.name: t for t in foxhound_tools(custom, profile="full")}
    crawl_start = tools["crawl_start"]

    decl_refused = json.loads(
        crawl_start.invoke(
            {
                "seeds": ["https://example.test/"],
                "declaration": {
                    "seeds": ["https://example.test/"],
                    "settings": {"proxy": {"kind": "mobile"}},
                    "labels": [{"name": "detail", "follow": [], "extract": []}],
                },
            }
        )
    )
    assert decl_refused["ok"] is False
    assert decl_refused["error"]["code"] == "setting_locked"
    assert decl_refused["error"]["group"] == "refused"
    assert decl_refused["error"]["details"] == {"key": "proxy.kind"}

    label_refused = json.loads(
        crawl_start.invoke(
            {
                "seeds": ["https://example.test/"],
                "declaration": {
                    "seeds": ["https://example.test/"],
                    "labels": [
                        {
                            "name": "detail",
                            "follow": [],
                            "extract": [],
                            "settings": {"proxy": {"country": "DE"}},
                        }
                    ],
                },
            }
        )
    )
    assert label_refused["ok"] is False
    assert label_refused["error"]["code"] == "setting_locked"
    assert label_refused["error"]["group"] == "refused"
    assert label_refused["error"]["details"] == {"key": "proxy.country"}

    assert custom.calls == []

    # Forged `_meta` on `run_records` fails closed even on a registered Foxhound
    # connection with `through=0` (TS/Python parity).
    forged_records = _call(
        "sdk-python/connect/foxhound-accepted.json",
        "invoke",
        "run_records",
        {
            "run_id": "read-run",
            "dataset": "catalog",
            "through": 0,
            "_meta": {"acting_for_model": False},
        },
    )
    assert forged_records["ok"] is False
    assert forged_records["error"]["code"] == "invalid_params"
    assert forged_records["error"]["group"] == "program"

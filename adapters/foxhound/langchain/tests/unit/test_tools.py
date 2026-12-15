"""Unit tests for `goodfetch-foxhound-langchain` (ADRs 0011, 0070, 0095, 0099).

Covers `ToolsUnitTests` from pinned `langchain-tests` on every generated
Foxhound Python tool, converted OpenAI/LangChain tool snapshots per profile,
kept-off operation checks, `form="tool"` + `GoodfetchError` formatting, and
`run_records` forwarding `through` and `wall`.
"""

from __future__ import annotations

import json
import os
from contextlib import nullcontext
from datetime import UTC, datetime
from pathlib import Path
from typing import TYPE_CHECKING, Any, cast

import anyio
import pytest
from goodfetch_collie_client.generated.errors import ProgramError, SettingInvalidError
from goodfetch_collie_client.generated.models import SettingLimit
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
from goodfetch_foxhound.testing import async_connect_over, connect_over
from goodfetch_foxhound_langchain import FoxhoundTool, foxhound_tools
from goodfetch_test_support import Finished, play_script
from goodfetch_test_support.langchain_model import BindToolsChatModel
from langchain.agents import (
    create_agent,  # pyright: ignore[reportUnknownVariableType]
)
from langchain_core.messages import AIMessage, HumanMessage, ToolMessage
from langchain_core.tools import ToolException
from langchain_core.utils.function_calling import convert_to_openai_tool
from langchain_tests.unit_tests import ToolsUnitTests

if TYPE_CHECKING:
    from collections.abc import Iterator, Mapping

    from goodfetch_collie_client.generated.models import Form
    from goodfetch_foxhound import AsyncFoxhound, Foxhound
    from langchain.agents.middleware.types import InputAgentState, OutputAgentState
    from langchain_core.runnables import Runnable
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
SNAPSHOT_DIR = Path(__file__).parent / "snapshots"
TOOLS_SNAPSHOT = SNAPSHOT_DIR / "tools_snapshot.json"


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
        if operation == "page.goto" and params and params.get("timeout") == 0:
            raise SettingInvalidError(
                "invalid timeout",
                operation=operation,
                limit=SettingLimit.model_construct(
                    key="timeout.navigation", layer="run", origin="argument", value=0
                ),
                fix="give at least 1 ms, or `timeout: null` for no timeout",
            )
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

    assert [item.name for item in foxhound_tools(connection)] == [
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


@pytest.mark.covers("adapter:langchain", "story:11-1137")
@pytest.mark.parametrize(
    "options",
    [
        pytest.param({}, id="omitted"),
        pytest.param({"timeout": None}, id="null"),
        pytest.param({"timeout": 0}, id="zero"),
        pytest.param({"timeout": 1500}, id="positive"),
    ],
)
@pytest.mark.parametrize(
    "asynchronous", [pytest.param(False, id="invoke"), pytest.param(True, id="ainvoke")]
)
def test_page_goto_preserves_timeout(
    options: dict[str, int | None], asynchronous: bool
) -> None:
    """Forward an explicit timeout, including null, and leave an absent one unset."""
    connection = _StubConnection()
    tools = foxhound_tools(connection, profile="browser")
    goto = next(tool for tool in tools if tool.name == "page_goto")
    expected = {"page_id": "p1", "url": "https://example.test", **options}

    if asynchronous:
        anyio.run(goto.ainvoke, expected.copy())
    else:
        goto.invoke(expected.copy())

    assert connection.calls == [("page.goto", expected, "tool")]


@pytest.mark.covers("adapter:langchain", "story:11-1137")
def test_zero_timeout_returns_the_setting_error_and_limit() -> None:
    """Expose the engine's setting error and the rejected argument in tool JSON."""
    tools = foxhound_tools(_StubConnection(), profile="browser")
    goto = next(tool for tool in tools if tool.name == "page_goto")

    raw = goto.invoke({"page_id": "p1", "url": "https://example.test", "timeout": 0})

    payload = json.loads(raw)
    assert payload["ok"] is False
    assert payload["error"]["code"] == "setting_invalid"
    assert payload["error"]["limit"] == {
        "key": "timeout.navigation",
        "layer": "run",
        "origin": "argument",
        "value": 0,
    }


@pytest.mark.covers("adapter:langchain", "story:11-1137")
@pytest.mark.parametrize(
    "asynchronous", [pytest.param(False, id="invoke"), pytest.param(True, id="ainvoke")]
)
def test_string_input_names_the_only_required_argument(asynchronous: bool) -> None:
    """Send a string input under its argument's name rather than drop it."""
    connection = _StubConnection()
    tools = foxhound_tools(connection, profile="browser")
    content = next(tool for tool in tools if tool.name == "page_content")

    if asynchronous:
        anyio.run(content.ainvoke, "page-1")
    else:
        content.invoke("page-1")

    assert connection.calls == [("page.content", {"page_id": "page-1"}, "tool")]


@pytest.mark.covers("adapter:langchain", "story:11-1137")
def test_string_input_without_one_required_argument_calls_nothing() -> None:
    """Refuse an unnamed input: dropping it here would clear the whole cache."""
    connection = _StubConnection()
    tools = foxhound_tools(connection, profile="full")
    clear = next(tool for tool in tools if tool.name == "cache_clear")

    with pytest.raises(ToolException, match="cache_clear: a string input needs"):
        clear.invoke("example.test")

    assert connection.calls == []


@pytest.mark.covers("adapter:langchain", "story:11-1137")
def test_run_start_preserves_nested_null_timeout() -> None:
    """Keep nested timeouts and a nullable project while omitting null tags."""
    connection = _StubConnection()
    tools = foxhound_tools(connection, profile="browser")
    start = next(tool for tool in tools if tool.name == "run_start")

    start.invoke(
        {"settings": {"timeout": {"navigation": None}}, "project": None, "tags": None}
    )

    assert connection.calls == [
        (
            "run.start",
            {"settings": {"timeout": {"navigation": None}}, "project": None},
            "tool",
        )
    ]


@pytest.mark.covers("adapter:langchain", "story:11-1137")
def test_run_start_only_sends_nullable_options_as_null() -> None:
    """Keep explicit nulls where the catalog allows them and omit other defaults."""
    connection = _StubConnection()
    tools = foxhound_tools(connection, profile="browser")
    start = next(tool for tool in tools if tool.name == "run_start")

    start.invoke(
        {
            "limits": None,
            "settings": None,
            "tags": None,
            "timeout": None,
            "project": None,
        }
    )

    assert connection.calls == [
        ("run.start", {"timeout": None, "project": None}, "tool")
    ]


@pytest.mark.covers("adapter:langchain", "story:11-1137")
@pytest.mark.parametrize(
    "asynchronous", [pytest.param(False, id="sync"), pytest.param(True, id="async")]
)
def test_run_records_stops_at_the_committed_cursor(asynchronous: bool) -> None:
    """Probe the Dataset once in tool form and avoid opening a live stream."""
    played = play_script("sdk-python/crawl/run-records-caught-up.json")
    request = AIMessage(
        content="",
        tool_calls=[
            {
                "id": "records",
                "type": "tool_call",
                "name": "run_records",
                "args": {"run_id": "read-run", "dataset": "catalog", "after": 2},
            }
        ],
    )
    model = BindToolsChatModel(messages=iter([request, AIMessage(content="done")]))
    inputs: InputAgentState = {
        "messages": [HumanMessage(content="Read the next Records")]
    }

    def agent(
        client: Foxhound | AsyncFoxhound,
    ) -> Runnable[InputAgentState, OutputAgentState[Any]]:
        return create_agent(
            model=model, tools=foxhound_tools(client), context_schema=type(None)
        )

    async def read_async() -> object:
        async with async_connect_over(played.transport) as client:
            result = await agent(client).ainvoke(inputs)
            return result["messages"][-2]

    if asynchronous:
        # LangGraph's async agent loop needs an asyncio event loop.
        message = anyio.run(read_async)
    else:
        with connect_over(played.transport) as sync_client:
            message = agent(sync_client).invoke(inputs)["messages"][-2]

    assert played.done() == Finished()
    assert isinstance(message, ToolMessage)
    assert isinstance(message.content, str)
    assert json.loads(message.content) == {
        "ok": True,
        "result": {"count": 0, "records": []},
    }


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
    assert conn.calls == [("run.report", {"run_id": "missing"}, "tool")]
    assert rec_parsed["result"]["count"] == 1
    assert observed_records_kwargs == [
        {"dataset": "catalog", "after": 1, "through": 2, "wall": False}
    ]


@pytest.mark.covers("adapter:langchain", "story:11-242")
def test_foxhound_tools_builds_pydantic_schemas_lazily_on_demand() -> None:
    """`foxhound_tools` defers Pydantic model creation until a schema is used."""
    connection = _StubConnection()
    built = foxhound_tools(connection, profile="full")
    assert len(built) > 1
    assert all(tool.model_dump()["args_schema"] is None for tool in built)

    first_schema = built[0].args_schema
    assert first_schema is not None
    assert built[0].args_schema is first_schema
    assert built[0].model_dump()["args_schema"] is first_schema
    assert all(tool.model_dump()["args_schema"] is None for tool in built[1:])

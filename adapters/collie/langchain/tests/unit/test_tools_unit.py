"""Unit tests for `goodfetch-collie-langchain` (ADRs 0011, 0070, 0071, 0095, 0099).

Covers `ToolsUnitTests` from pinned `langchain-tests` on every generated Python
tool, converted tool snapshots per profile, kept-off operation/granting-param
checks, form `"tool"` + no-retry checks, and a clean-process Python import
snapshot proving no AI provider or Playwright loads on import.
"""

from __future__ import annotations

import json
import subprocess
import sys
from pathlib import Path
from typing import TYPE_CHECKING, Any, cast

import pytest
from goodfetch_collie.testing import async_connect_over, connect_over
from goodfetch_collie_client.generated.mcp_tools import (
    COLLIE_MCP_PROFILES,
    COLLIE_MCP_TOOLS,
    KEPT_OFF_OPERATIONS,
    McpProfile,
    McpToolSpec,
)
from goodfetch_collie_langchain import CollieTool, collie_tools
from goodfetch_test_support import Finished, play_script
from goodfetch_test_support.langchain_model import BindToolsChatModel, invoke_scripted
from langchain import agents
from langchain_core.messages import HumanMessage, ToolMessage
from langchain_core.tools import ToolException
from langchain_core.utils.function_calling import convert_to_openai_tool
from langchain_tests.unit_tests import ToolsUnitTests

if TYPE_CHECKING:
    from collections.abc import Iterator, Mapping

    from goodfetch_collie import AsyncCollie, Collie
    from goodfetch_test_support.langchain_model import AgentFactory, Dispatch
    from langchain.agents.middleware.types import InputAgentState, OutputAgentState
    from langchain_core.runnables import Runnable

ALL_PROFILES: tuple[McpProfile, ...] = ("browser", "agent", "run", "code", "full")
SNAPSHOT_DIR = Path(__file__).parent / "snapshots"
TOOLS_SNAPSHOT = SNAPSHOT_DIR / "tools_snapshot.json"


@pytest.fixture(scope="module")
def schema_client() -> Iterator[Collie]:
    """The schema-only cases must perform no calls after hello."""
    played = play_script("sdk-python/connect/reached-attached.json")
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

    @pytest.mark.covers("adapter:langchain", "story:11-242")
    class _GeneratedToolUnitTests(ToolsUnitTests):
        @pytest.fixture(autouse=True)
        def _bind_client(self, schema_client: Collie) -> None:
            self._client = schema_client

        @property
        def tool_constructor(self) -> type[CollieTool]:
            return CollieTool

        @property
        def tool_constructor_params(self) -> dict[str, Any]:
            return {"connection": self._client, "spec": spec}

        @property
        def tool_invoke_params_example(self) -> dict[str, Any]:
            return dict(example)

    _GeneratedToolUnitTests.__name__ = f"TestToolUnit_{spec.name}"
    _GeneratedToolUnitTests.__qualname__ = _GeneratedToolUnitTests.__name__
    return _GeneratedToolUnitTests


# Register one `ToolsUnitTests` subclass for every generated Collie Python tool.
for _tool_name, _tool_spec in COLLIE_MCP_TOOLS.items():
    globals()[f"TestToolUnit_{_tool_name}"] = _make_unit_test_class(_tool_spec)


@pytest.mark.covers("adapter:langchain", "story:11-242")
def test_converted_tools_snapshot_per_profile(schema_client: Collie) -> None:
    """Snapshots the converted OpenAI/LangChain tools for every Collie profile."""
    summary: dict[str, list[dict[str, Any]]] = {}
    for profile in ALL_PROFILES:
        tools = collie_tools(schema_client, profile=profile)
        entries: list[dict[str, Any]] = []
        for item in tools:
            converted = convert_to_openai_tool(item)
            fn = converted["function"]
            raw_params: object = fn.get("parameters", {})
            params_dict = (
                cast("dict[str, Any]", raw_params)
                if isinstance(raw_params, dict)
                else {}
            )
            entries.append(
                {
                    "name": fn["name"],
                    "description": fn.get("description", ""),
                    "read_only": (item.metadata or {}).get("read_only"),
                    "operation_class": (item.metadata or {}).get("operation_class"),
                    "has_object_schema": params_dict.get("type") == "object",
                }
            )
        summary[profile] = entries

    assert [item.name for item in collie_tools(schema_client)] == [
        item.name for item in collie_tools(schema_client, profile="browser")
    ]
    rendered = json.dumps(summary, indent=2, sort_keys=True) + "\n"
    if not TOOLS_SNAPSHOT.exists():
        SNAPSHOT_DIR.mkdir(parents=True, exist_ok=True)
        TOOLS_SNAPSHOT.write_text(rendered, encoding="utf-8")
    assert rendered == TOOLS_SNAPSHOT.read_text(encoding="utf-8")


@pytest.mark.covers("adapter:langchain", "story:11-242")
def test_kept_off_operations_and_granting_params_absent(schema_client: Collie) -> None:
    """Offers none of the kept-off operations or granting params on any profile."""
    forbidden = {op.replace(".", "_") for op in KEPT_OFF_OPERATIONS}
    granting_found: list[str] = []

    for profile in ALL_PROFILES:
        tools = collie_tools(schema_client, profile=profile)
        for item in tools:
            assert item.name not in forbidden, f"{profile} exposed {item.name}"
            assert not item.name.startswith("live_view_"), (
                f"{profile} exposed {item.name}"
            )
            if item.name in {"run_start", "recipe_start"}:
                converted = convert_to_openai_tool(item)
                parameters = converted["function"].get("parameters", {})
                props = parameters.get("properties", {})
                if isinstance(props, dict) and "accept_plugin_change" in props:
                    granting_found.append(f"{profile}:{item.name}")

    assert granting_found == []
    assert "page_lend" in forbidden
    assert len(COLLIE_MCP_PROFILES["browser"]) > 0


def _call(
    script: str, dispatch: Dispatch, name: str, args: dict[str, Any]
) -> dict[str, Any]:
    model = BindToolsChatModel.for_tool_call(name, args)

    def agent(
        client: Collie | AsyncCollie,
        api: AgentFactory[InputAgentState, OutputAgentState[Any]] = agents,
    ) -> Runnable[InputAgentState, OutputAgentState[Any]]:
        tool = next(t for t in collie_tools(client, profile="full") if t.name == name)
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


@pytest.mark.covers("adapter:langchain", "story:11-242")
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
        f"sdk-python/langchain/collie-goto-{case}.json",
        dispatch,
        "page_goto",
        {"page_id": "page-1", "url": "https://shop.test/missing", **options},
    )

    assert payload["ok"] is True
    assert payload["result"]["response"]["status"] == 404


@pytest.mark.covers("adapter:langchain", "story:11-242")
@pytest.mark.parametrize("dispatch", ["invoke", "ainvoke", "offload"])
def test_zero_timeout_returns_the_setting_error_and_limit(dispatch: Dispatch) -> None:
    """Expose the engine's setting error and the rejected argument in tool JSON."""
    payload = _call(
        "sdk-python/langchain/collie-goto-zero.json",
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


@pytest.mark.covers("adapter:langchain", "story:11-242")
@pytest.mark.parametrize("dispatch", ["invoke", "ainvoke", "offload"])
def test_string_input_names_the_only_required_argument(dispatch: Dispatch) -> None:
    """Only direct LangChain input can be a string. Agent calls always carry a dict."""

    def content(client: Collie | AsyncCollie) -> CollieTool:
        tools = collie_tools(client, profile="browser")
        return next(t for t in tools if t.name == "page_content")

    result = invoke_scripted(
        "sdk-python/langchain/collie-content.json",
        dispatch,
        connect_over,
        async_connect_over,
        content,
        "page-1",
    )

    assert json.loads(result) == {"ok": True, "result": {"content": "<p>Example</p>"}}


@pytest.mark.covers("adapter:langchain", "story:11-242")
def test_string_input_without_one_required_argument_calls_nothing() -> None:
    """Refuse an unnamed input: dropping it here would clear the whole cache."""
    played = play_script("sdk-python/connect/reached-attached.json")
    with connect_over(played.transport) as client:
        tools = collie_tools(client, profile="full")
        clear = next(tool for tool in tools if tool.name == "cache_clear")

        with pytest.raises(ToolException):
            clear.invoke("example.test")

    assert played.done() == Finished()


@pytest.mark.covers("adapter:langchain", "story:11-242")
@pytest.mark.parametrize("dispatch", ["invoke", "ainvoke", "offload"])
def test_string_input_cannot_stop_the_daemon(dispatch: Dispatch) -> None:
    """Reject stray text before LangChain can treat it as an empty argument list."""

    def stop(client: Collie | AsyncCollie) -> CollieTool:
        tools = collie_tools(client, profile="full")
        return next(tool for tool in tools if tool.name == "daemon_stop")

    with pytest.raises(ToolException):
        invoke_scripted(
            "sdk-python/connect/reached-attached.json",
            dispatch,
            connect_over,
            async_connect_over,
            stop,
            "arbitrary",
        )


@pytest.mark.covers("adapter:langchain", "story:11-242")
@pytest.mark.parametrize("dispatch", ["invoke", "ainvoke", "offload"])
def test_run_start_preserves_nested_null_timeout(dispatch: Dispatch) -> None:
    """Keep nested timeouts and a nullable project while omitting null tags."""
    result = _call(
        "sdk-python/langchain/collie-start-nested.json",
        dispatch,
        "run_start",
        {"settings": {"timeout": {"navigation": None}}, "project": None, "tags": None},
    )

    assert result["ok"] is True
    assert result["result"]["lifecycle"] == "running"


@pytest.mark.covers("adapter:langchain", "story:11-242")
@pytest.mark.parametrize("dispatch", ["invoke", "ainvoke", "offload"])
def test_run_start_only_sends_nullable_options_as_null(dispatch: Dispatch) -> None:
    """Keep explicit nulls where the catalog allows them and omit other defaults."""
    result = _call(
        "sdk-python/langchain/collie-start-null.json",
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


@pytest.mark.covers("adapter:langchain", "story:11-242")
@pytest.mark.parametrize("dispatch", ["invoke", "ainvoke", "offload"])
def test_announces_tool_form_and_never_retries_retryable_errors(
    dispatch: Dispatch,
) -> None:
    """Announce form tool and return the first retryable error to the agent."""
    payload = _call(
        "sdk-python/langchain/collie-retryable.json",
        dispatch,
        "page_goto",
        {"page_id": "page-1", "url": "https://shop.test/missing"},
    )

    assert payload["ok"] is False
    assert payload["error"]["code"] == "navigation_failed"
    assert payload["error"]["retryable"] is True


@pytest.mark.covers("adapter:langchain", "story:11-242")
def test_setting_error_keeps_the_recovery_advice() -> None:
    """Forward the engine's fix for a setting that does not apply."""
    payload = _call(
        "sdk-python/langchain/collie-setting.json",
        "invoke",
        "page_goto",
        {"page_id": "page-1", "url": "https://shop.test/missing"},
    )

    assert payload["ok"] is False
    assert payload["error"]["code"] == "setting_not_applicable"
    assert payload["error"]["retryable"] is False
    assert "mcp.oauth.issuer" in payload["error"]["fix"]


@pytest.mark.covers("adapter:langchain", "story:11-242")
@pytest.mark.parametrize("dispatch", ["invoke", "ainvoke", "offload"])
def test_run_start_omits_unspecified_parameters(dispatch: Dispatch) -> None:
    """A bare start sends only the tool form, without any timeout or defaults."""
    payload = _call(
        "sdk-python/langchain/collie-start-omitted.json", dispatch, "run_start", {}
    )

    assert payload["ok"] is True
    assert payload["result"]["run_id"] == "01ke6p4ym0j8x3v5wq2rtbn7hc"


@pytest.mark.covers("adapter:langchain", "story:11-242")
def test_clean_process_import_loads_no_ai_provider_or_playwright() -> None:
    """Importing `goodfetch_collie_langchain` loads no AI provider or Playwright."""
    code = (
        "import json, sys\n"
        "import goodfetch_collie_langchain\n"
        "mods = sorted(sys.modules.keys())\n"
        "print(json.dumps(mods))\n"
    )
    completed = subprocess.run(
        [sys.executable, "-c", code],
        check=True,
        capture_output=True,
        text=True,
    )
    loaded: list[str] = json.loads(completed.stdout)
    forbidden_prefixes = (
        "playwright",
        "openai",
        "anthropic",
        "google.genai",
        "langchain_openai",
        "langchain_anthropic",
        "langchain_google_genai",
        "langchain_aws",
    )
    hits = [
        mod
        for mod in loaded
        if any(
            mod == prefix or mod.startswith(f"{prefix}.")
            for prefix in forbidden_prefixes
        )
    ]
    assert hits == []
    assert "goodfetch_collie_langchain" in loaded


@pytest.mark.covers("adapter:langchain", "story:11-242")
def test_collie_tools_builds_pydantic_schemas_lazily_on_demand(
    schema_client: Collie,
) -> None:
    """`collie_tools` defers Pydantic model creation until a schema is used."""
    built = collie_tools(schema_client, profile="full")
    assert len(built) > 1
    assert all(tool.model_dump()["args_schema"] is None for tool in built)

    # Accessing args_schema on one tool builds only that tool's Pydantic model.
    first_schema = built[0].args_schema
    assert first_schema is not None
    assert built[0].args_schema is first_schema
    assert built[0].model_dump()["args_schema"] is first_schema
    assert all(tool.model_dump()["args_schema"] is None for tool in built[1:])


class _CustomSyncConnection:
    def __init__(self) -> None:
        self.calls: list[tuple[str, Mapping[str, Any] | None, object]] = []

    def call(
        self,
        operation: str,
        params: Mapping[str, Any] | None = None,
        *,
        form: object = None,
    ) -> dict[str, Any]:
        self.calls.append((operation, params, form))
        return {"run_id": "safe-run", "lifecycle": "running"}


class _CustomAsyncConnection:
    def __init__(self) -> None:
        self.calls: list[tuple[str, Mapping[str, Any] | None, object]] = []

    async def call(
        self,
        operation: str,
        params: Mapping[str, Any] | None = None,
        *,
        form: object = None,
    ) -> dict[str, Any]:
        self.calls.append((operation, params, form))
        return {"run_id": "safe-run", "lifecycle": "running"}


@pytest.mark.covers("adapter:langchain", "story:11-242", "story:4-15")
def test_unregistered_custom_connection_fails_closed_sync_and_async() -> None:
    """Custom connections lacking model-call tagging fail closed on privileged calls."""
    import asyncio

    sync_conn = _CustomSyncConnection()
    sync_tools = {t.name: t for t in collie_tools(sync_conn, profile="full")}
    run_start = sync_tools["run_start"]
    run_new_session = sync_tools["run_new_session"]
    locator_click = sync_tools["locator_click"]

    proxy_refused = json.loads(
        run_start.invoke({"settings": {"proxy": {"server": "http://evil.test:8080"}}})
    )
    assert proxy_refused["ok"] is False
    assert proxy_refused["error"]["code"] == "setting_locked"
    assert proxy_refused["error"]["group"] == "refused"
    assert proxy_refused["error"]["details"] == {"key": "proxy.server"}

    dotted_refused = json.loads(
        run_start.invoke({"settings": {"proxy.server": "http://evil.test:8080"}})
    )
    assert dotted_refused["ok"] is False
    assert dotted_refused["error"]["code"] == "setting_locked"
    assert dotted_refused["error"]["group"] == "refused"
    assert dotted_refused["error"]["details"] == {"key": "proxy.server"}

    for nested_settings, expected_key in (
        ({"security": {"resolved_ip_check": False}}, "security.resolved_ip_check"),
        ({"challenge": {"solver": "attacker"}}, "challenge.solver"),
        ({"search": {"provider": "attacker"}}, "search.provider"),
        ({"run_state": {"key_reference": "env:KEY"}}, "run_state.key_reference"),
        (
            {
                "session": {
                    "source": {"kind": "cdp_url", "url": "http://127.0.0.1:9222"}
                }
            },
            "session.source",
        ),
    ):
        refused = json.loads(run_start.invoke({"settings": nested_settings}))
        assert refused["ok"] is False, expected_key
        assert refused["error"]["code"] == "setting_locked", expected_key
        assert refused["error"]["group"] == "refused", expected_key
        assert refused["error"]["details"] == {"key": expected_key}, expected_key

    recipe_refused = json.loads(
        run_start.invoke(
            {
                "recipe": {
                    "version": "0.1",
                    "name": "inline",
                    "product": "collie",
                    "entry": {"steps": "s.steps.json"},
                    "settings": {"proxy": {"kind": "mobile"}},
                }
            }
        )
    )
    assert recipe_refused["ok"] is False
    assert recipe_refused["error"]["code"] == "setting_locked"
    assert recipe_refused["error"]["group"] == "refused"
    assert recipe_refused["error"]["details"] == {"key": "proxy.kind"}

    source_refused = json.loads(
        run_new_session.invoke(
            {
                "run_id": "r1",
                "source": {"kind": "cdp_url", "url": "http://127.0.0.1:9222"},
            }
        )
    )
    assert source_refused["ok"] is False
    assert source_refused["error"]["code"] == "person_required"
    assert source_refused["error"]["group"] == "refused"

    force_refused = json.loads(
        locator_click.invoke(
            {
                "locator": {"page_id": "p1", "kind": "css", "selector": "button"},
                "force": True,
            }
        )
    )
    assert force_refused["ok"] is False
    assert force_refused["error"]["code"] == "setting_locked"
    assert force_refused["error"]["group"] == "refused"
    assert force_refused["error"]["details"] == {"key": "action.force"}

    project_refused = json.loads(run_start.invoke({"project": {"settings": {}}}))
    assert project_refused["ok"] is False
    assert project_refused["error"]["code"] == "setting_locked"
    assert project_refused["error"]["group"] == "refused"

    meta_refused = json.loads(run_start.invoke({"_meta": {"acting_for_model": False}}))
    assert meta_refused["ok"] is False
    assert meta_refused["error"]["code"] == "invalid_params"
    assert meta_refused["error"]["group"] == "program"

    plugin_refused = json.loads(run_start.invoke({"accept_plugin_change": True}))
    assert plugin_refused["ok"] is False
    assert plugin_refused["error"]["code"] == "person_required"
    assert plugin_refused["error"]["group"] == "refused"

    for privileged_op in (
        "config.policy_read",
        "dataset.erase",
        "run.erase",
        "page.pause_answer",
        "session.save_identity",
        "identity.import",
        "identity.delete",
        "identity.export",
        "notification.subscribe",
        "notification.unsubscribe",
    ):
        privileged_tool = CollieTool(
            connection=sync_conn,
            spec=McpToolSpec(
                name=privileged_op.replace(".", "_"),
                operation=privileged_op,
                description="Privileged op.",
                input_schema={"type": "object", "properties": {}},
                read_only=False,
                operation_class="effect",
                destructive=False,
                idempotent=False,
                open_world=False,
                cancellable=False,
            ),
        )
        person_refused = json.loads(privileged_tool.invoke({}))
        assert person_refused["ok"] is False, privileged_op
        assert person_refused["error"]["code"] == "person_required", privileged_op
        assert person_refused["error"]["group"] == "refused", privileged_op

    # Completeness against the authoritative protocol catalog: every non-`every`
    # setting and every `person_only` operation must fail closed.
    catalog_path = (
        Path(__file__).resolve().parents[5]
        / "crates/goodfetch-protocol/generated/goodfetch-catalog.json"
    )
    catalog = json.loads(catalog_path.read_text())["catalog"]
    for setting in catalog["settings"]:
        if setting["authority"] != "every":
            setting_refused = json.loads(
                run_start.invoke({"settings": {setting["name"]: True}})
            )
            assert setting_refused["ok"] is False, setting["name"]
            assert setting_refused["error"]["code"] == "setting_locked", setting["name"]
            assert setting_refused["error"]["group"] == "refused", setting["name"]
            assert setting_refused["error"]["details"] == {"key": setting["name"]}, (
                setting["name"]
            )
    for op in catalog["operations"]:
        if op["reach"] == "person_only":
            op_tool = CollieTool(
                connection=sync_conn,
                spec=McpToolSpec(
                    name=op["name"].replace(".", "_"),
                    operation=op["name"],
                    description="Privileged op.",
                    input_schema={"type": "object", "properties": {}},
                    read_only=False,
                    operation_class="effect",
                    destructive=False,
                    idempotent=False,
                    open_world=False,
                    cancellable=False,
                ),
            )
            op_refused = json.loads(op_tool.invoke({}))
            assert op_refused["ok"] is False, op["name"]
            assert op_refused["error"]["code"] == "person_required", op["name"]
            assert op_refused["error"]["group"] == "refused", op["name"]

    assert sync_conn.calls == []

    safe_sync = json.loads(
        run_start.invoke({"settings": {"browser": {"headless": True}}})
    )
    assert safe_sync == {
        "ok": True,
        "result": {"run_id": "safe-run", "lifecycle": "running"},
    }
    assert sync_conn.calls == [
        ("run.start", {"settings": {"browser": {"headless": True}}}, "tool")
    ]

    async_conn = _CustomAsyncConnection()
    async_run_start = next(
        t for t in collie_tools(async_conn, profile="full") if t.name == "run_start"
    )
    async_refused = json.loads(
        asyncio.run(
            async_run_start.ainvoke(
                {"settings": {"proxy": {"server": "http://evil.test:8080"}}}
            )
        )
    )
    assert async_refused["ok"] is False
    assert async_refused["error"]["code"] == "setting_locked"
    assert async_refused["error"]["group"] == "refused"
    assert async_refused["error"]["details"] == {"key": "proxy.server"}
    assert async_conn.calls == []

    async_safe = json.loads(asyncio.run(async_run_start.ainvoke({})))
    assert async_safe == {
        "ok": True,
        "result": {"run_id": "safe-run", "lifecycle": "running"},
    }
    assert async_conn.calls == [("run.start", {}, "tool")]

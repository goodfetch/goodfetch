"""Integration tests for `goodfetch-foxhound-langchain` against Attached Foxhound.

Covers (ADRs 0011, 0070, 0095, 0099; ticket #1522):
- Driving an Effect (`crawl_start`, `run_finish`), a read (`run_records`), and
  a failing call (`dataset_unknown`) through Python LangChain's real
  `create_agent` loop with `BindToolsChatModel`.
- `ToolsIntegrationTests` from pinned `langchain-tests` on one tool per
  operation class (`read`, `idempotent_write`, `effect`) against a real
  Attached Foxhound engine.
"""

from __future__ import annotations

import json
import sys
from typing import TYPE_CHECKING, Any, cast

import pytest
from goodfetch_foxhound import Foxhound
from goodfetch_foxhound.generated.mcp_tools import FOXHOUND_MCP_TOOLS
from goodfetch_foxhound_langchain import FoxhoundTool, foxhound_tools
from goodfetch_test_support import Product
from goodfetch_test_support.langchain_model import BindToolsChatModel
from langchain.agents import (
    create_agent,  # pyright: ignore[reportUnknownVariableType]
)
from langchain_core.messages import AIMessage, BaseMessage, HumanMessage, ToolMessage
from langchain_core.outputs import ChatGeneration, ChatResult
from langchain_tests.integration_tests import ToolsIntegrationTests
from pydantic import PrivateAttr

if TYPE_CHECKING:
    from collections.abc import Callable, Generator, Mapping

    from goodfetch_test_support import ProvingGround
    from langchain_core.callbacks import CallbackManagerForLLMRun

if sys.version_info >= (3, 12):
    from typing import override
else:
    from typing_extensions import override


@pytest.fixture
def proving_ground_seed() -> int:
    """Seed for the Proving ground used by Foxhound adapter integration tests."""
    return 1522


@pytest.fixture
def product() -> Product:
    """Use Foxhound's executable for Foxhound adapter integration tests."""
    return Product.FOXHOUND


def _parse_last_tool_payload(
    messages: list[BaseMessage],
) -> dict[str, Any] | None:
    for message in reversed(messages):
        if isinstance(message, ToolMessage) and isinstance(message.content, str):
            parsed: object = json.loads(message.content)
            if isinstance(parsed, dict):
                return cast("dict[str, Any]", parsed)
    return None


class _DynamicBindToolsChatModel(BindToolsChatModel):
    """`BindToolsChatModel` driven by a stateful step function over tool outputs."""

    _decide: Callable[[list[BaseMessage]], AIMessage] = PrivateAttr()

    def __init__(self, decide: Callable[[list[BaseMessage]], AIMessage]) -> None:
        super().__init__(messages=iter(()))
        self._decide = decide

    @override
    def _generate(
        self,
        messages: list[BaseMessage],
        stop: list[str] | None = None,
        run_manager: CallbackManagerForLLMRun | None = None,
        **kwargs: object,
    ) -> ChatResult:
        del stop, run_manager, kwargs
        message = self._decide(messages)
        unbound = tuple(
            call["name"]
            for call in message.tool_calls
            if call["name"] not in self._bound_tools
        )
        if unbound:
            from goodfetch_test_support.langchain_model import UnboundToolCalled

            raise UnboundToolCalled(unbound, self._bound_tools)
        return ChatResult(generations=[ChatGeneration(message=message)])


@pytest.mark.covers("adapter:langchain", "story:11-1137")
def test_foxhound_langchain_agent_scripts_effect_read_and_failing_call(
    env: Mapping[str, str],
    proving_ground: ProvingGround,
) -> None:
    """Scripts an Effect, a read, and a failing call through LangChain create_agent."""
    host = "shop.test"
    seed_url = proving_ground.url(host, "/1")
    ip = proving_ground.resolve[host]

    with Foxhound.connect(env=env) as foxhound:
        tools = foxhound_tools(foxhound, profile="crawl")
        state: dict[str, Any] = {
            "step": 0,
            "run_id": "",
            "record_count": 0,
            "error_payload": None,
        }

        def decide(messages: list[BaseMessage]) -> AIMessage:
            state["step"] += 1
            step = state["step"]
            payload = _parse_last_tool_payload(messages)
            if step == 1:
                return AIMessage(
                    content="",
                    tool_calls=[
                        {
                            "id": "fh1",
                            "name": "crawl_start",
                            "args": {
                                "run_id": "langchain-py-crawl-1522",
                                "seeds": [{"url": seed_url, "label": "page"}],
                                "extraction": {
                                    "formats": {"markdown": True},
                                    "follow": "none",
                                },
                                "settings": {
                                    "fetch": {"tier": "http"},
                                    "network": {"resolve": {host: [ip]}},
                                    "egress": {"private_ranges": [host]},
                                    "site_preferences": {"respect_robots_txt": False},
                                },
                            },
                            "type": "tool_call",
                        }
                    ],
                )
            if step == 2:
                assert payload is not None and payload.get("ok") is True, payload
                state["run_id"] = str(payload["result"]["run_id"])
                return AIMessage(
                    content="",
                    tool_calls=[
                        {
                            "id": "fh2",
                            "name": "run_finish",
                            "args": {"run_id": state["run_id"]},
                            "type": "tool_call",
                        }
                    ],
                )
            if step == 3:
                return AIMessage(
                    content="",
                    tool_calls=[
                        {
                            "id": "fh3",
                            "name": "run_records",
                            "args": {
                                "run_id": state["run_id"],
                                "dataset": "pages",
                            },
                            "type": "tool_call",
                        }
                    ],
                )
            if step == 4:
                assert payload is not None and payload.get("ok") is True, payload
                state["record_count"] = len(payload["result"]["records"])
                return AIMessage(
                    content="",
                    tool_calls=[
                        {
                            "id": "fh4",
                            "name": "run_records",
                            "args": {
                                "run_id": state["run_id"],
                                "dataset": "nonexistent_dataset",
                            },
                            "type": "tool_call",
                        }
                    ],
                )
            state["error_payload"] = payload
            return AIMessage(content=f"langchain-py-read-{state['record_count']}")

        model = _DynamicBindToolsChatModel(decide)
        agent = create_agent(  # pyright: ignore[reportUnknownVariableType]
            model=model,
            tools=tools,
        )
        outcome = cast(
            "dict[str, Any]",
            agent.invoke(  # pyright: ignore[reportUnknownMemberType]
                {
                    "messages": [
                        HumanMessage(
                            content="Crawl the page, read Records, handle an error."
                        )
                    ]
                }
            ),
        )

    assert outcome["messages"][-1].content == "langchain-py-read-1"
    assert state["record_count"] == 1
    assert state["error_payload"] is not None
    assert state["error_payload"]["ok"] is False
    assert state["error_payload"]["error"]["code"] == "dataset_unknown"


@pytest.mark.asyncio
class _LiveFoxhoundToolIntegrationBase(ToolsIntegrationTests):
    """Base running `ToolsIntegrationTests` against a real Attached Foxhound engine."""

    _tool_name: str = ""

    @pytest.fixture
    def live_context(
        self,
        env: Mapping[str, str],
        proving_ground: ProvingGround,
    ) -> Generator[dict[str, Any], None, None]:
        """Opens a live Attached Foxhound engine with a completed crawl Run."""
        host = "shop.test"
        seed_url = proving_ground.url(host, "/1")
        ip = proving_ground.resolve[host]
        with Foxhound.connect(env=env) as foxhound:
            started = foxhound.call(
                "crawl.start",
                {
                    "seeds": [{"url": seed_url, "label": "page"}],
                    "extraction": {"formats": {"markdown": True}, "follow": "none"},
                    "settings": {
                        "fetch": {"tier": "http"},
                        "network": {"resolve": {host: [ip]}},
                        "egress": {"private_ranges": [host]},
                        "site_preferences": {"respect_robots_txt": False},
                    },
                },
                form="tool",
            )
            assert isinstance(started, dict)
            run_id = str(started["run_id"])
            foxhound.call("run.finish", {"run_id": run_id}, form="tool")
            yield {
                "foxhound": foxhound,
                "run_id": run_id,
                "seed_url": seed_url,
                "host": host,
                "ip": ip,
            }

    @pytest.fixture
    def tool(self, live_context: dict[str, Any]) -> FoxhoundTool:
        """Builds the FoxhoundTool under test backed by the live engine."""
        self._live_context = live_context
        return FoxhoundTool(
            connection=live_context["foxhound"],
            spec=FOXHOUND_MCP_TOOLS[self._tool_name],
        )

    @property
    def tool_constructor(self) -> type[FoxhoundTool]:
        """Tool class constructor."""
        return FoxhoundTool

    @property
    def tool_constructor_params(self) -> dict[str, Any]:
        """Constructor kwargs for the live tool."""
        return {
            "connection": self._live_context["foxhound"],
            "spec": FOXHOUND_MCP_TOOLS[self._tool_name],
        }


@pytest.mark.covers("adapter:langchain", "story:11-1137")
class TestIntegrationFoxhoundRunRecordsRead(_LiveFoxhoundToolIntegrationBase):
    """`ToolsIntegrationTests` for a `read` tool (`run_records`)."""

    _tool_name = "run_records"

    @property
    def tool_invoke_params_example(self) -> dict[str, Any]:
        """Example params for `run_records`."""
        return {"run_id": self._live_context["run_id"], "dataset": "pages"}


@pytest.mark.covers("adapter:langchain", "story:11-1137")
class TestIntegrationFoxhoundCacheClearIdempotentWrite(
    _LiveFoxhoundToolIntegrationBase
):
    """`ToolsIntegrationTests` for an `idempotent_write` tool (`cache_clear`)."""

    _tool_name = "cache_clear"

    @property
    def tool_invoke_params_example(self) -> dict[str, Any]:
        """Example params for `cache_clear`."""
        return {}


@pytest.mark.covers("adapter:langchain", "story:11-1137")
class TestIntegrationFoxhoundCrawlStartEffect(_LiveFoxhoundToolIntegrationBase):
    """`ToolsIntegrationTests` for an `effect` tool (`crawl_start`)."""

    _tool_name = "crawl_start"

    @property
    def tool_invoke_params_example(self) -> dict[str, Any]:
        """Example params for `crawl_start`."""
        host = self._live_context["host"]
        return {
            "seeds": [{"url": self._live_context["seed_url"], "label": "page"}],
            "extraction": {"formats": {"markdown": True}, "follow": "none"},
            "settings": {
                "fetch": {"tier": "http"},
                "network": {"resolve": {host: [self._live_context["ip"]]}},
                "egress": {"private_ranges": [host]},
                "site_preferences": {"respect_robots_txt": False},
            },
        }

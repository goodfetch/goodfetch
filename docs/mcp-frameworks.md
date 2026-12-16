---
title: Frameworks reached through MCP
description: Model-free examples connecting OpenAI Agents SDK, Pydantic AI, CrewAI, Google ADK, LlamaIndex and Strands to `goodfetch-collie mcp` over stdio.
products: [collie]
---

# Frameworks reached through MCP

Frameworks that do not ship a dedicated Goodfetch Collie adapter connect directly to Collie's MCP server over stdio using their own MCP client (ADRs 0011 and 0070).

## Install Collie

Install the Collie executable (see [Install](install.md) for all methods):

```sh
cargo binstall goodfetch-collie
```

## Profile

Every example below launches `goodfetch-collie mcp --profile browser`, which exposes Collie's `browser` MCP profile (run lifecycle, page navigation, inspection and effects, with no granting or person-only operations).

## OpenAI Agents SDK

```python no_run
"""Connect OpenAI Agents SDK's MCPServerStdio to `goodfetch-collie mcp`."""

import asyncio
import os

from agents.mcp import MCPServerStdio


async def main() -> None:
    executable = os.environ.get("GOODFETCH_COLLIE_BIN", "goodfetch-collie")
    server = MCPServerStdio(
        params={
            "command": executable,
            "args": ["mcp", "--profile", "browser"],
        }
    )
    async with server:
        tools = await server.list_tools()
        assert any(tool.name == "run_start" for tool in tools)
        started = await server.call_tool("run_start", {})
        assert started is not None


if __name__ == "__main__":
    asyncio.run(main())
```

## Pydantic AI

```python no_run
"""Connect Pydantic AI's MCPToolset to `goodfetch-collie mcp` without a model."""

import asyncio
import os

from fastmcp.client.transports import StdioTransport
from pydantic_ai.mcp import MCPToolset


async def main() -> None:
    executable = os.environ.get("GOODFETCH_COLLIE_BIN", "goodfetch-collie")
    toolset = MCPToolset(
        StdioTransport(command=executable, args=["mcp", "--profile", "browser"])
    )
    async with toolset:
        tools = await toolset.list_tools()
        assert any(tool.name == "run_start" for tool in tools)
        started = await toolset.direct_call_tool("run_start", {})
        assert started is not None


if __name__ == "__main__":
    asyncio.run(main())
```

## CrewAI

```python no_run
"""Connect CrewAI's MCPServerAdapter to `goodfetch-collie mcp` without a model."""

import os

from crewai_tools import MCPServerAdapter
from mcp import StdioServerParameters


def main() -> None:
    executable = os.environ.get("GOODFETCH_COLLIE_BIN", "goodfetch-collie")
    params = StdioServerParameters(
        command=executable,
        args=["mcp", "--profile", "browser"],
    )
    with MCPServerAdapter(params) as tools:
        by_name = {tool.name: tool for tool in tools}
        assert "run_start" in by_name
        started = by_name["run_start"].run()
        assert started is not None


if __name__ == "__main__":
    main()
```

## Google ADK

```python no_run
"""Connect Google ADK's MCPToolset to `goodfetch-collie mcp` without a model."""

import asyncio
import os

from google.adk.tools.mcp_tool import MCPToolset, StdioConnectionParams
from mcp import StdioServerParameters


async def main() -> None:
    executable = os.environ.get("GOODFETCH_COLLIE_BIN", "goodfetch-collie")
    toolset = MCPToolset(
        connection_params=StdioConnectionParams(
            server_params=StdioServerParameters(
                command=executable,
                args=["mcp", "--profile", "browser"],
            )
        )
    )
    try:
        tools = await toolset.get_tools()
        by_name = {tool.name: tool for tool in tools}
        assert "run_start" in by_name
        started = await by_name["run_start"].run_async(args={}, tool_context=None)
        assert started is not None
    finally:
        await toolset.close()


if __name__ == "__main__":
    asyncio.run(main())
```

## LlamaIndex

```python no_run
"""Connect LlamaIndex's BasicMCPClient to `goodfetch-collie mcp` without a model."""

import asyncio
import os

from llama_index.tools.mcp import BasicMCPClient


async def main() -> None:
    executable = os.environ.get("GOODFETCH_COLLIE_BIN", "goodfetch-collie")
    client = BasicMCPClient(executable, args=["mcp", "--profile", "browser"])
    tools = await client.list_tools()
    assert any(tool.name == "run_start" for tool in tools.tools)
    started = await client.call_tool("run_start", {})
    assert started is not None


if __name__ == "__main__":
    asyncio.run(main())
```

## Strands

```python no_run
"""Connect Strands' MCPClient to `goodfetch-collie mcp` without a model."""

import os

from mcp import StdioServerParameters
from mcp.client.stdio import stdio_client
from strands.tools.mcp import MCPClient


def main() -> None:
    executable = os.environ.get("GOODFETCH_COLLIE_BIN", "goodfetch-collie")
    params = StdioServerParameters(
        command=executable,
        args=["mcp", "--profile", "browser"],
    )
    client = MCPClient(lambda: stdio_client(params))
    with client:
        tools = client.list_tools_sync()
        assert any(tool.tool_name == "run_start" for tool in tools)
        started = client.call_tool_sync(
            tool_use_id="collie-1",
            name="run_start",
            arguments={},
        )
        assert started is not None


if __name__ == "__main__":
    main()
```

## Concurrency, queueing and deadlines

Each MCP server Connection to the engine follows the same admission and deadline rules as the Collie Client SDKs (ADRs 0038, 0079 and 0080):

- **Engine in-flight cap and Subscription sharing:** the MCP server reads `max_calls_in_flight` from the engine's `hello` answer, dispatches tool calls in send order up to that cap, accepts answers out of order, and keeps control traffic (`$/cancel` and `$/credit`) available even when the cap is full. When a tool call carries a progress token, the server's background `events.subscribe` Subscription shares the same cap; when `max_calls_in_flight` is `1`, the server skips opening the persistent Subscription so tool calls can proceed. When `hello` omits `max_calls_in_flight`, the server invents no cap.
- **Local admission bounds vs. engine refusal:** local Connection bounds are enforced synchronously before queueing and stay separate from the engine cap: `connection.max_pending_calls` (default `10,000`) and `connection.max_queued_write_bytes` (default `64 MiB`, admitting one larger message when no bytes wait). Excess calls fail unsent as `isError: true` with Error code `connection_overloaded` (`bound`: `pending_calls` or `queued_write_bytes`). A `too_many_calls` refusal from the engine is returned directly and never retried automatically.
- **Queued deadlines and Run lifetimes:** an explicit positive `timeout` on a call-wait tool counts from entry into the queue: if it expires before dispatch, the tool fails unsent with `deadline_exceeded` and `waited_for: "calls_in_flight"`; if dispatched while still eligible, the elapsed wait is subtracted down to a `1 ms` floor. When `timeout` is omitted, a matching resolved setting from `hello.timeouts` bounds the queue wait independently while letting the engine apply its own full setting on receipt. Passing `timeout: null` leaves the call unbounded, `0` or invalid values pass through for `setting_invalid`, and Run-lifetime openers (`run_start`, `crawl_start`) preserve their `timeout` argument unchanged rather than expiring in the queue.
- **Cancellation and link loss:** cancelling a queued tool withdraws it unsent with no `$/cancel`. Cancelling an in-flight tool sends `$/cancel` only when the catalog marks the operation cancellable and keeps its place occupied until the engine answers or the Connection ends, isolating sibling tool calls. An `engine_panicked` error releases the call's place for queued work, and Connection loss fails in-flight and queued calls with `connection_lost` without replaying prohibited operations such as `run_start`.

## Call continuation (opt-in)

When `mcp.continuation.enabled = true` and all five `mcp.continuation.*` Limit Settings (`retention_ms`, `max_concurrent_calls`, `max_retained_bytes`, `max_read_bytes`, `max_wait_ms`) are configured, the server advertises `capabilities.experimental["goodfetch/continuation"]` (naming `continuation_read`, `continuation_cancel`, `eligible_tools`, and configured Limits) and accepts an explicit `continuation` object on eligible bounded non-Run Page tools. Operations that already return a `Run ID` (such as `run_start`, `recipe_start`, `catalog_run_start`, and `crawl_start`) keep their existing `Run ID` and Recipe/Preset retrieval paths.

### Stdio continuation example

```json
// 1. Start a delayed bounded Page call with explicit opt-in wait_ms:
{"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"page_goto","arguments":{"page_id":"p1","url":"https://example.test/slow","timeout":20000,"continuation":{"wait_ms":500}}}}

// 2. Repeat continuation_read with the same cursor safely (idempotent, never replays the Effect):
{"jsonrpc":"2.0","id":11,"method":"tools/call","params":{"name":"continuation_read","arguments":{"continuation_id":"<64-hex-handle>","cursor":0,"wait_ms":5000}}}

// 3. Explicitly cancel the underlying invocation (separate from cancelling a waiting read):
{"jsonrpc":"2.0","id":12,"method":"tools/call","params":{"name":"continuation_cancel","arguments":{"continuation_id":"<64-hex-handle>","wait_ms":2000}}}
```

### Streamable HTTP continuation example

Over stateful Streamable HTTP (`Mcp-Session-Id`) or stateless `2026-07-28` HTTP with an OAuth 2.1 bearer token carrying a non-empty `sub` claim, every `continuation_read` and `continuation_cancel` POST re-verifies caller identity, token expiry/revocation, profile, and handle ownership before returning retained items (stateless `2026-07-28` HTTP with a shared launch token or a `sub`-less OAuth token refuses continuation before execution with `continuation_unsupported`):

```bash
# Start a continued call on a stateful HTTP session (or OAuth 2.1 stateless POST):
curl -sS -X POST "$MCP_URL" \
  -H "Authorization: Bearer $MCP_TOKEN" \
  -H "Mcp-Session-Id: $MCP_SESSION_ID" \
  -H "Content-Type: application/json" \
  -H "Accept: application/json, text/event-stream" \
  -d '{"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"page_goto","arguments":{"page_id":"p1","url":"https://example.test/slow","timeout":20000,"continuation":{"wait_ms":500}}}}'

# Read progress or terminal output idempotently until status != "running":
curl -sS -X POST "$MCP_URL" \
  -H "Authorization: Bearer $MCP_TOKEN" \
  -H "Mcp-Session-Id: $MCP_SESSION_ID" \
  -H "Content-Type: application/json" \
  -H "Accept: application/json, text/event-stream" \
  -d '{"jsonrpc":"2.0","id":11,"method":"tools/call","params":{"name":"continuation_read","arguments":{"continuation_id":"'"$CONT_ID"'","cursor":0,"wait_ms":5000}}}'
```

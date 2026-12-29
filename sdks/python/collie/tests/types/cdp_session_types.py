"""CDPSession type-level guarantees (ADRs 0085 and 0099; issue 1304).

Checked by pyright strict and mypy strict: `page.new_cdp_session()` returns
`AsyncCDPSession` / `CDPSession`, `send(method, params=...)` accepts positional
or keyword JSON mappings and returns `JSONValue`, `on(event, listener)` takes a
listener of `JSONValue` and returns `Subscription`, and `close()` returns `None`
with context-manager support. TypeScript's `cdp-session.test-d.ts` is its twin.
Covers: story:11-88
"""

from typing import assert_type

from goodfetch_collie import (
    AsyncCDPSession,
    AsyncPage,
    CDPSession,
    JSONValue,
    Page,
    Subscription,
)


async def valid_async_cdp_session_api(page: AsyncPage) -> None:
    """Async CDPSession send, on, close and async context manager type-check."""
    async with await page.new_cdp_session() as cdp:
        assert_type(cdp, AsyncCDPSession)
        a = await cdp.send("Page.getLayoutMetrics")
        assert_type(a, JSONValue)
        b = await cdp.send("Emulation.setCPUThrottlingRate", {"rate": 4})
        assert_type(b, JSONValue)
        typed_args: dict[str, int] = {"rate": 4}
        c = await cdp.send("Emulation.setCPUThrottlingRate", typed_args)
        assert_type(c, JSONValue)
        d = await cdp.send("Page.printToPDF", params={"landscape": True})
        assert_type(d, JSONValue)

        async def on_event(params: JSONValue) -> None:
            assert_type(params, JSONValue)

        sub = cdp.on("Page.frameNavigated", on_event)
        assert_type(sub, Subscription)
        sub.close()
        await cdp.close()


def valid_sync_cdp_session_api(page: Page) -> None:
    """Sync CDPSession send, on, close and context manager type-check."""
    with page.new_cdp_session() as cdp:
        assert_type(cdp, CDPSession)
        a = cdp.send("Page.getLayoutMetrics")
        assert_type(a, JSONValue)
        b = cdp.send("Emulation.setCPUThrottlingRate", {"rate": 4})
        assert_type(b, JSONValue)
        typed_args: dict[str, int] = {"rate": 4}
        c = cdp.send("Emulation.setCPUThrottlingRate", typed_args)
        assert_type(c, JSONValue)
        d = cdp.send("Page.printToPDF", params={"landscape": True})
        assert_type(d, JSONValue)

        def on_event(params: JSONValue) -> None:
            assert_type(params, JSONValue)

        sub = cdp.on("Page.frameNavigated", on_event)
        assert_type(sub, Subscription)
        sub.close()
        cdp.close()

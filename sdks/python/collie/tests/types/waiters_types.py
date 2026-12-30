"""Waiter type-level guarantees (ADRs 0080 and 0081), checked by pyright and mypy.

Promoted optional URL and LoadState parameters, `URLMatcherInput` and `CountInput`
ergonomics, `AsyncExchange`/`Exchange` wrapping `AsyncResponse`/`Response`,
armed `expect_*` blocks with `info.value`, typed `wait_for_event`/`expect_event`,
`ElementState` staying keyword-only on `locator.wait_for`, no `off`/`once`, and
the `wait_for_timeout` `Never` tombstone are each checked. TypeScript's
`waiters.test-d.ts` and Rust's `tests/ui/waiters/` are its twins.
Covers: story:11-44, story:11-45, story:11-46, story:11-177
"""

from __future__ import annotations

import re
from datetime import timedelta
from typing import assert_type

from goodfetch_collie import (
    AsyncExchange,
    AsyncLocator,
    AsyncPage,
    AsyncResponse,
    CountBounds,
    CountInput,
    Exchange,
    Locator,
    Page,
    Response,
    URLMatcherInput,
)
from goodfetch_collie_client.generated import models
from goodfetch_collie_client.generated.handles import AsyncWebSocket, WebSocket


async def valid_async_waiters(page: AsyncPage, locator: AsyncLocator) -> None:
    """Async waiters, expect_* blocks, and event waits type-check."""
    glob: URLMatcherInput = "**/api/items"
    regex: URLMatcherInput = re.compile(r"/api/items", re.IGNORECASE)
    exact: CountInput = 3
    bounds: CountBounds = {"min": 1, "max": 5}
    range_input: CountInput = bounds

    await page.wait_for_url(glob)
    await page.wait_for_url(
        regex, wait_until="networkidle", timeout=timedelta(seconds=5)
    )

    req_any = await page.wait_for_request()
    assert_type(req_any, models.PageRequest)
    req_url = await page.wait_for_request(glob, timeout=None)
    assert_type(req_url, models.PageRequest)

    res_any = await page.wait_for_response()
    assert_type(res_any, AsyncExchange)
    res_url = await page.wait_for_response(regex, timeout=timedelta(seconds=1))
    assert_type(res_url.response, AsyncResponse)
    assert_type(res_url.request, models.PageRequest)

    fin = await page.wait_for_request_finished(glob, timeout=timedelta(seconds=2))
    assert_type(fin, AsyncExchange)
    assert_type(await fin.response.body(), bytes)

    await page.wait_for_load_state()
    await page.wait_for_load_state("networkidle", timeout=timedelta(seconds=5))
    await page.wait_for_function(
        "() => true", polling_interval=20, timeout=timedelta(seconds=1)
    )

    await locator.wait_for()
    await locator.wait_for(state="visible", timeout=timedelta(seconds=2))
    assert_type(await locator.wait_for_count(exact, timeout=timedelta(seconds=2)), int)
    assert_type(await locator.wait_for_count(range_input), int)
    assert_type(await locator.wait_for_count({"min": 2}), int)
    await locator.wait_for_function("(el) => Boolean(el)", timeout=timedelta(seconds=2))

    async with page.expect_response(glob, timeout=timedelta(seconds=2)) as res_info:
        pass
    assert_type(await res_info.value, AsyncExchange)

    async with page.expect_request(regex, timeout=None) as req_info:
        pass
    assert_type(await req_info.value, models.PageRequest)

    async with page.expect_request_finished(glob) as fin_info:
        pass
    assert_type(await fin_info.value, AsyncExchange)

    async with page.expect_event(
        "console", predicate=lambda m: len(m.text) > 0, timeout=timedelta(seconds=2)
    ) as console_info:
        pass
    assert_type(await console_info.value, models.ConsoleMessage)

    msg = await page.wait_for_event(
        "console", predicate=lambda m: len(m.text) > 0, timeout=timedelta(seconds=2)
    )
    assert_type(msg, models.ConsoleMessage)
    ws = await page.wait_for_event("websocket", timeout=None)
    assert_type(ws, AsyncWebSocket)


def valid_sync_waiters(page: Page, locator: Locator) -> None:
    """Sync waiters, expect_* blocks, and event waits type-check."""
    glob: URLMatcherInput = "**/api/items"
    regex: URLMatcherInput = re.compile(r"/api/items", re.IGNORECASE)
    exact: CountInput = 3
    range_input: CountInput = {"min": 1, "max": 5}

    page.wait_for_url(glob)
    page.wait_for_url(regex, wait_until="networkidle", timeout=timedelta(seconds=5))

    assert_type(page.wait_for_request(), models.PageRequest)
    assert_type(page.wait_for_request(glob, timeout=None), models.PageRequest)

    res = page.wait_for_response(regex, timeout=timedelta(seconds=1))
    assert_type(res, Exchange)
    assert_type(res.response, Response)
    assert_type(res.request, models.PageRequest)

    fin = page.wait_for_request_finished(glob)
    assert_type(fin, Exchange)
    assert_type(fin.response.body(), bytes)

    page.wait_for_load_state()
    page.wait_for_load_state("networkidle", timeout=timedelta(seconds=5))

    locator.wait_for()
    locator.wait_for(state="visible", timeout=timedelta(seconds=2))
    assert_type(locator.wait_for_count(exact, timeout=timedelta(seconds=2)), int)
    assert_type(locator.wait_for_count(range_input), int)

    with page.expect_response(glob, timeout=timedelta(seconds=2)) as res_info:
        pass
    assert_type(res_info.value, Exchange)

    with page.expect_request(regex, timeout=None) as req_info:
        pass
    assert_type(req_info.value, models.PageRequest)

    with page.expect_request_finished(glob) as fin_info:
        pass
    assert_type(fin_info.value, Exchange)

    with page.expect_event(
        "console", predicate=lambda m: len(m.text) > 0, timeout=timedelta(seconds=2)
    ) as console_info:
        pass
    assert_type(console_info.value, models.ConsoleMessage)

    msg = page.wait_for_event(
        "console", predicate=lambda m: len(m.text) > 0, timeout=timedelta(seconds=2)
    )
    assert_type(msg, models.ConsoleMessage)
    ws = page.wait_for_event("websocket", timeout=None)
    assert_type(ws, WebSocket)


async def invalid_async_waiter_calls_fail_typecheck(
    page: AsyncPage, locator: AsyncLocator
) -> None:
    """Tombstone, absent off/once, keyword-only ElementState, and bad events fail."""
    page.off("console", lambda _m: None)  # type: ignore[attr-defined]
    page.once("console", lambda _m: None)  # type: ignore[attr-defined]
    await locator.wait_for("visible")  # type: ignore[call-arg]
    await page.wait_for_event("not_an_event")  # type: ignore[call-overload]
    page.expect_event("not_an_event")  # type: ignore[call-overload]
    await page.wait_for_timeout(100)  # type: ignore[arg-type]


def invalid_sync_waiter_calls_fail_typecheck(page: Page, locator: Locator) -> None:
    """Sync API enforces the same compile-time exclusions."""
    page.off("console", lambda _m: None)  # type: ignore[attr-defined]
    page.once("console", lambda _m: None)  # type: ignore[attr-defined]
    locator.wait_for("visible")  # type: ignore[call-arg]
    page.wait_for_event("not_an_event")  # type: ignore[call-overload]
    page.expect_event("not_an_event")  # type: ignore[call-overload]
    page.wait_for_timeout(100)  # type: ignore[arg-type]

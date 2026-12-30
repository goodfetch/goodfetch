"""Isolated runner executing real Playwright & Browser Use lending scenarios.

Invoked by `sdks/python/collie/tests/integration/test_lending_helpers.py` via
`uv run --frozen --offline --directory .../lending-libraries python _runner.py`.
Drives a real `goodfetch-collie` engine on Proving ground URLs passed over stdin.
"""

from __future__ import annotations

import asyncio
import json
import sys
from typing import Any, Protocol, cast

from goodfetch_collie import (
    AsyncCollie,
    Collie,
    SessionReservedError,
    lend_to_browser_use,
    lend_to_playwright,
)


def _run_sync_playwright(payload: dict[str, Any]) -> dict[str, Any]:
    from playwright.sync_api import Page as SyncPlaywrightPage
    from playwright.sync_api import sync_playwright

    collie_env: dict[str, str] = payload["env"]
    form_url: str = payload["form_url"]
    status_url: str = payload["status_url"]

    with Collie.connect(env=collie_env) as collie, collie.start() as run:
        lent_page = run.new_page()
        other_session = run.new_session()
        other_page = other_session.new_page()

        lent_page.goto(form_url)
        other_page.goto(status_url)

        with sync_playwright() as pw:
            pw_page = lend_to_playwright(lent_page, pw.chromium)
            assert isinstance(pw_page, SyncPlaywrightPage)
            browser = pw_page.context.browser
            assert browser is not None
            assert len(browser.contexts) == 1
            assert len(pw_page.context.pages) == 1

            # Second lend on the same Session fails with session_reserved.
            reserved_code: str | None = None
            try:
                lent_page.lend()
            except SessionReservedError as err:
                reserved_code = err.code
            assert reserved_code == "session_reserved"

            # Drive the lent Proving ground page and open a library-created tab.
            pw_page.locator("#name").fill("SyncPlaywright")
            pw_read = pw_page.locator("#name").input_value()
            assert pw_read == "SyncPlaywright"

            extra_tab = pw_page.context.new_page()
            extra_tab.goto(status_url)
            assert len(pw_page.context.pages) == 2

            # Closing the returned Playwright page ends the attach without
            # closing the browser or the lent page, and closes extra_tab.
            pw_page.close()
            pw_page.close()

            collie_read_1 = lent_page.evaluate("document.querySelector('#name').value")
            assert collie_read_1 == "SyncPlaywright"
            assert other_page.evaluate("location.href") == status_url

            # Session is Open again; context manager form works and extra_tab is gone.
            with lend_to_playwright(lent_page, pw.chromium) as pw_page2:
                assert len(pw_page2.context.pages) == 1
                pw_page2.locator("#name").fill("SyncPlaywrightScoped")

            collie_read_2 = lent_page.evaluate("document.querySelector('#name').value")
            assert collie_read_2 == "SyncPlaywrightScoped"

            # Closing the underlying Playwright Browser directly also ends attach.
            pw_page3 = lend_to_playwright(lent_page, pw.chromium)
            browser3 = pw_page3.context.browser
            assert browser3 is not None
            browser3.close()

            with lent_page.lend() as ep_after:
                assert ep_after.url.startswith("ws://")

        run.finish()

    return {
        "ok": True,
        "collie_read_1": collie_read_1,
        "collie_read_2": collie_read_2,
        "reserved_code": reserved_code,
    }


async def _run_async_playwright(payload: dict[str, Any]) -> dict[str, Any]:
    from playwright.async_api import Page as AsyncPlaywrightPage
    from playwright.async_api import async_playwright

    collie_env: dict[str, str] = payload["env"]
    form_url: str = payload["form_url"]
    status_url: str = payload["status_url"]

    async with (
        await AsyncCollie.connect(env=collie_env) as collie,
        await collie.start() as run,
    ):
        lent_page = await run.new_page()
        other_session = await run.new_session()
        other_page = await other_session.new_page()

        await lent_page.goto(form_url)
        await other_page.goto(status_url)

        async with async_playwright() as pw:
            pw_page = await lend_to_playwright(lent_page, pw.chromium)
            assert isinstance(pw_page, AsyncPlaywrightPage)
            browser = pw_page.context.browser
            assert browser is not None
            assert len(browser.contexts) == 1
            assert len(pw_page.context.pages) == 1

            reserved_code: str | None = None
            try:
                await lent_page.lend()
            except SessionReservedError as err:
                reserved_code = err.code
            assert reserved_code == "session_reserved"

            await pw_page.locator("#name").fill("AsyncPlaywright")
            pw_read = await pw_page.locator("#name").input_value()
            assert pw_read == "AsyncPlaywright"

            extra_tab = await pw_page.context.new_page()
            await extra_tab.goto(status_url)
            assert len(pw_page.context.pages) == 2

            await pw_page.close()
            await pw_page.close()

            collie_read_1 = await lent_page.evaluate(
                "document.querySelector('#name').value"
            )
            assert collie_read_1 == "AsyncPlaywright"
            assert await other_page.evaluate("location.href") == status_url

            async with await lend_to_playwright(lent_page, pw.chromium) as pw_page2:
                assert len(pw_page2.context.pages) == 1
                await pw_page2.locator("#name").fill("AsyncPlaywrightScoped")

            collie_read_2 = await lent_page.evaluate(
                "document.querySelector('#name').value"
            )
            assert collie_read_2 == "AsyncPlaywrightScoped"

            pw_page3 = await lend_to_playwright(lent_page, pw.chromium)
            browser3 = pw_page3.context.browser
            assert browser3 is not None
            await browser3.close()

            async with await lent_page.lend() as ep_after:
                assert ep_after.url.startswith("ws://")

        await run.finish()

    return {
        "ok": True,
        "collie_read_1": collie_read_1,
        "collie_read_2": collie_read_2,
        "reserved_code": reserved_code,
    }


class _BrowserUsePage(Protocol):
    async def get_url(self) -> str: ...
    async def evaluate(self, page_function: str) -> str: ...


async def _run_browser_use(payload: dict[str, Any]) -> dict[str, Any]:
    from browser_use import BrowserSession

    collie_env: dict[str, str] = payload["env"]
    form_url: str = payload["form_url"]
    status_url: str = payload["status_url"]

    async with (
        await AsyncCollie.connect(env=collie_env) as collie,
        await collie.start() as run,
    ):
        lent_page = await run.new_page()
        other_session = await run.new_session()
        other_page = await other_session.new_page()

        await lent_page.goto(form_url)
        await other_page.goto(status_url)

        session = await lend_to_browser_use(lent_page, BrowserSession)
        assert isinstance(session, BrowserSession)
        permissions = list(session.browser_profile.permissions)
        assert permissions == []

        reserved_code: str | None = None
        try:
            await lent_page.lend()
        except SessionReservedError as err:
            reserved_code = err.code
        assert reserved_code == "session_reserved"

        try:
            raw_bu_page = await session.get_current_page()
            assert raw_bu_page is not None
            bu_page = cast("_BrowserUsePage", raw_bu_page)
            bu_url = await bu_page.get_url()
            assert bu_url == form_url
            bu_written = await bu_page.evaluate(
                "() => { const el = document.querySelector('#name'); "
                "el.value = 'BrowserUseLent'; return el.value; }"
            )
            assert bu_written == "BrowserUseLent"
        finally:
            await session.close()
            await session.close()

        # Closing BrowserSession ended the attach and left the browser open.
        collie_read = await lent_page.evaluate("document.querySelector('#name').value")
        assert collie_read == "BrowserUseLent"
        assert await other_page.evaluate("location.href") == status_url

        async with await lent_page.lend() as ep_after:
            assert ep_after.url.startswith("ws://")

        await run.finish()

    return {
        "ok": True,
        "permissions": permissions,
        "collie_read": collie_read,
        "reserved_code": reserved_code,
    }


def main() -> None:
    """Dispatches the requested lending helper scenario and writes JSON to stdout."""
    command = sys.argv[1]
    payload: dict[str, Any] = json.loads(sys.stdin.read() or "{}")
    if command == "sync-playwright":
        result = _run_sync_playwright(payload)
    elif command == "async-playwright":
        result = asyncio.run(_run_async_playwright(payload))
    elif command == "browser-use":
        result = asyncio.run(_run_browser_use(payload))
    else:
        msg = f"unknown lending runner command: {command!r}"
        raise ValueError(msg)
    sys.stdout.write(json.dumps(result) + "\n")


if __name__ == "__main__":
    main()

"""Real-library type tests for `lend_to_playwright` and `lend_to_browser_use`.

Checked inside the isolated `lending-libraries` virtual environment by both
strict `pyright` and `mypy --strict` against the pinned `playwright` and
`browser-use` packages (ADRs 0089, 0099).
Covers: story:11-140
"""

from __future__ import annotations

from typing import assert_type

from browser_use import BrowserSession
from goodfetch_collie import (
    AsyncPage,
    Page,
    lend_to_browser_use,
    lend_to_playwright,
)
from playwright.async_api import BrowserType as AsyncBrowserType
from playwright.async_api import Page as AsyncPlaywrightPage
from playwright.sync_api import BrowserType as SyncBrowserType
from playwright.sync_api import Page as SyncPlaywrightPage


def real_sync_playwright_overload(page: Page, chromium: SyncBrowserType) -> None:
    """Sync `Page` + real sync Playwright `chromium` returns sync Playwright `Page`."""
    lent = lend_to_playwright(page, chromium)
    assert_type(lent, SyncPlaywrightPage)


async def real_async_playwright_overload(
    page: AsyncPage, chromium: AsyncBrowserType
) -> None:
    """`AsyncPage` + real async Playwright `chromium` returns async Playwright Page."""
    lent = await lend_to_playwright(page, chromium)
    assert_type(lent, AsyncPlaywrightPage)


async def real_browser_use_helper(page: AsyncPage) -> None:
    """`AsyncPage` + real `BrowserSession` class returns a `BrowserSession`."""
    session = await lend_to_browser_use(page, BrowserSession)
    assert_type(session, BrowserSession)


async def real_mismatched_calls_fail(
    sync_page: Page,
    async_page: AsyncPage,
    sync_chromium: SyncBrowserType,
    async_chromium: AsyncBrowserType,
) -> None:
    """Mismatched sync/async Playwright pairs and sync Browser Use fail checks."""
    lend_to_playwright(sync_page, async_chromium)  # type: ignore[call-overload]
    lend_to_playwright(async_page, sync_chromium)  # type: ignore[call-overload]
    await lend_to_browser_use(sync_page, BrowserSession)  # type: ignore[arg-type]

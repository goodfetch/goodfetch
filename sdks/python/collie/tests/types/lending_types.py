"""Lending helper type-level guarantees (ADRs 0089, 0099), checked by pyright and mypy.

Verifies `lend_to_playwright(page, chromium)` selects the sync or async overload
strictly from `Page` vs `AsyncPage` and matching `chromium`, rejects mismatched
sync/async pairs, and verifies `lend_to_browser_use(page, BrowserSession)` is
async-only (`AsyncPage`) and rejects sync `Page`; mypy's `--strict` and
pyright's `reportUnnecessaryTypeIgnoreComment` fail if any ignore stops firing.
Covers: story:11-140
"""

from __future__ import annotations

from typing import Protocol, assert_type

from goodfetch_collie import (
    AsyncPage,
    Page,
    lend_to_browser_use,
    lend_to_playwright,
)
from goodfetch_foxhound import (
    lend_to_browser_use as foxhound_lend_to_browser_use,
)
from goodfetch_foxhound import (
    lend_to_playwright as foxhound_lend_to_playwright,
)


class _SyncPWPage(Protocol):
    def close(self) -> None: ...


class _SyncPWContext(Protocol):
    @property
    def pages(self) -> list[_SyncPWPage]: ...


class _SyncPWBrowser(Protocol):
    @property
    def contexts(self) -> list[_SyncPWContext]: ...

    def close(self, *, reason: str | None = None) -> None: ...


class _SyncPWChromium(Protocol):
    def connect_over_cdp(
        self,
        endpoint_url: str,
        *,
        headers: dict[str, str] | None = None,
        no_defaults: bool | None = None,
    ) -> _SyncPWBrowser: ...


class _AsyncPWPage(Protocol):
    async def close(self) -> None: ...


class _AsyncPWContext(Protocol):
    @property
    def pages(self) -> list[_AsyncPWPage]: ...


class _AsyncPWBrowser(Protocol):
    @property
    def contexts(self) -> list[_AsyncPWContext]: ...

    async def close(self, *, reason: str | None = None) -> None: ...


class _AsyncPWChromium(Protocol):
    async def connect_over_cdp(
        self,
        endpoint_url: str,
        *,
        headers: dict[str, str] | None = None,
        no_defaults: bool | None = None,
    ) -> _AsyncPWBrowser: ...


class _BrowserSession:
    def __init__(
        self,
        *,
        cdp_url: str | None = None,
        headers: dict[str, str] | None = None,
        permissions: list[str] | None = None,
    ) -> None: ...

    async def start(self) -> None: ...

    async def stop(self) -> None: ...

    async def close(self) -> None: ...


def sync_playwright_overload_resolves(page: Page, chromium: _SyncPWChromium) -> None:
    """Sync `Page` + sync `chromium` yields a sync Playwright page directly."""
    assert_type(lend_to_playwright(page, chromium), _SyncPWPage)
    assert_type(foxhound_lend_to_playwright(page, chromium), _SyncPWPage)


async def async_playwright_overload_resolves(
    page: AsyncPage, chromium: _AsyncPWChromium
) -> None:
    """`AsyncPage` + async `chromium` yields an awaitable async Playwright page."""
    assert_type(await lend_to_playwright(page, chromium), _AsyncPWPage)
    assert_type(await foxhound_lend_to_playwright(page, chromium), _AsyncPWPage)


async def async_browser_use_resolves(page: AsyncPage) -> None:
    """`lend_to_browser_use` accepts `AsyncPage` and returns `BrowserSession`."""
    assert_type(await lend_to_browser_use(page, _BrowserSession), _BrowserSession)
    assert_type(
        await foxhound_lend_to_browser_use(page, _BrowserSession),
        _BrowserSession,
    )


async def mismatched_lending_calls_fail_typecheck(
    sync_page: Page,
    async_page: AsyncPage,
    sync_chromium: _SyncPWChromium,
    async_chromium: _AsyncPWChromium,
) -> None:
    """Mismatched sync/async Playwright pairs and sync Browser Use fail checks."""
    lend_to_playwright(sync_page, async_chromium)  # type: ignore[call-overload]
    lend_to_playwright(async_page, sync_chromium)  # type: ignore[call-overload]
    await lend_to_browser_use(sync_page, _BrowserSession)  # type: ignore[arg-type]

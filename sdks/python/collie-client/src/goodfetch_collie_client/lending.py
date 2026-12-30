"""Third-party lending helpers for Playwright and Browser Use (ADRs 0089, 0099).

Each helper lends a page through `page.lend()`, connects the caller's own
library object with its safe options, and returns that library's object for the
lent page so neither `goodfetch-collie` nor `goodfetch-foxhound` depends on
Playwright or Browser Use (ADR 0077, G7):

- `lend_to_playwright(page, chromium)` connects Playwright over CDP with
  `no_defaults=True` and the per-attach token in `headers`, choosing the sync
  or async path by overload on `Page` vs `AsyncPage`.
- `lend_to_browser_use(page, BrowserSession)` is async-only (`AsyncPage`),
  instantiates the caller's `BrowserSession` class with `cdp_url`, `headers`,
  and an empty `permissions=[]` list (skipping Browser Use's global permission
  grant in 0.13.x), and starts it.

Closing the returned library object ends the attach and revokes its token
without closing the browser or the lent page.
"""

from __future__ import annotations

import logging
from typing import TYPE_CHECKING, Protocol, TypeVar, cast, overload

from goodfetch_collie_client.generated.errors import AttachEndedError
from goodfetch_collie_client.generated.handles import AsyncPage, Page
from goodfetch_collie_client.host_logging import CLIENT_LOGGER

if TYPE_CHECKING:
    from collections.abc import Awaitable, Callable, Sequence

__all__ = [
    "AsyncPlaywrightBrowser",
    "AsyncPlaywrightChromium",
    "AsyncPlaywrightContext",
    "BrowserUseSession",
    "BrowserUseSessionFactory",
    "SyncPlaywrightBrowser",
    "SyncPlaywrightChromium",
    "SyncPlaywrightContext",
    "lend_to_browser_use",
    "lend_to_playwright",
]

_SyncPageT = TypeVar("_SyncPageT")
_SyncPageT_co = TypeVar("_SyncPageT_co", covariant=True)
_AsyncPageT = TypeVar("_AsyncPageT")
_AsyncPageT_co = TypeVar("_AsyncPageT_co", covariant=True)
_BrowserSessionT = TypeVar("_BrowserSessionT", bound="BrowserUseSession")
_BrowserSessionT_co = TypeVar(
    "_BrowserSessionT_co", bound="BrowserUseSession", covariant=True
)


class SyncPlaywrightContext(Protocol[_SyncPageT_co]):
    """Minimal structural shape of a sync Playwright `BrowserContext`."""

    @property
    def pages(self) -> Sequence[_SyncPageT_co]:
        """Pages open inside this browser context."""
        ...


class SyncPlaywrightBrowser(Protocol[_SyncPageT_co]):
    """Minimal structural shape of a sync Playwright `Browser`."""

    @property
    def contexts(self) -> Sequence[SyncPlaywrightContext[_SyncPageT_co]]:
        """Browser contexts exposed by this CDP connection."""
        ...

    def close(self) -> None:
        """Disconnects Playwright from the lent CDP endpoint."""
        ...


class SyncPlaywrightChromium(Protocol[_SyncPageT_co]):
    """Minimal structural shape of Playwright's sync `chromium` `BrowserType`."""

    def connect_over_cdp(
        self,
        endpoint_url: str,
        *,
        headers: dict[str, str],
        no_defaults: bool,
    ) -> SyncPlaywrightBrowser[_SyncPageT_co]:
        """Connects Playwright over CDP to the lent endpoint."""
        ...


class AsyncPlaywrightContext(Protocol[_AsyncPageT_co]):
    """Minimal structural shape of an async Playwright `BrowserContext`."""

    @property
    def pages(self) -> Sequence[_AsyncPageT_co]:
        """Pages open inside this browser context."""
        ...


class AsyncPlaywrightBrowser(Protocol[_AsyncPageT_co]):
    """Minimal structural shape of an async Playwright `Browser`."""

    @property
    def contexts(self) -> Sequence[AsyncPlaywrightContext[_AsyncPageT_co]]:
        """Browser contexts exposed by this CDP connection."""
        ...

    def close(self) -> Awaitable[None]:
        """Disconnects Playwright from the lent CDP endpoint."""
        ...


class AsyncPlaywrightChromium(Protocol[_AsyncPageT_co]):
    """Minimal structural shape of Playwright's async `chromium` `BrowserType`."""

    def connect_over_cdp(
        self,
        endpoint_url: str,
        *,
        headers: dict[str, str],
        no_defaults: bool,
    ) -> Awaitable[AsyncPlaywrightBrowser[_AsyncPageT_co]]:
        """Connects Playwright over CDP to the lent endpoint."""
        ...


class BrowserUseSession(Protocol):
    """Minimal structural shape of a Browser Use `BrowserSession` instance."""

    def start(self) -> Awaitable[object]:
        """Starts and connects the Browser Use session over CDP."""
        ...

    def stop(self) -> Awaitable[object]:
        """Stops the Browser Use session without closing the browser."""
        ...

    def close(self) -> Awaitable[object]:
        """Closes the Browser Use session without closing the browser."""
        ...


class BrowserUseSessionFactory(Protocol[_BrowserSessionT_co]):
    """Minimal structural shape of Browser Use's `BrowserSession` class."""

    def __call__(
        self,
        *,
        cdp_url: str,
        headers: dict[str, str],
        permissions: list[str],
    ) -> _BrowserSessionT_co:
        """Constructs a Browser Use session attached to the lent CDP endpoint."""
        ...


def _first_lent_page(
    contexts: Sequence[SyncPlaywrightContext[_SyncPageT]]
    | Sequence[AsyncPlaywrightContext[_SyncPageT]],
) -> _SyncPageT:
    for context in contexts:
        pages = context.pages
        if pages:
            return pages[0]
    raise AttachEndedError(
        "The lent page was no longer available when Playwright connected.",
        details={"reason": "page_closed"},
    )


def _bind_method(target: object, name: str, replacement: object) -> None:
    """Rebinds a lifecycle method on `target`, including strict Pydantic models."""
    object.__setattr__(target, name, replacement)


def _close_sync_quietly(browser: SyncPlaywrightBrowser[object] | None) -> None:
    if browser is None:
        return
    try:
        browser.close()
    except Exception as exc:
        logging.getLogger(CLIENT_LOGGER).debug(
            "ignoring Playwright browser close error during failed lend cleanup: %s",
            exc,
        )


async def _close_async_quietly(browser: AsyncPlaywrightBrowser[object] | None) -> None:
    if browser is None:
        return
    try:
        await browser.close()
    except Exception as exc:
        logging.getLogger(CLIENT_LOGGER).debug(
            "ignoring async Playwright browser close error during failed lend "
            "cleanup: %s",
            exc,
        )


async def _stop_session_quietly(session: BrowserUseSession | None) -> None:
    if session is None:
        return
    try:
        await session.stop()
    except Exception as exc:
        logging.getLogger(CLIENT_LOGGER).debug(
            "ignoring Browser Use stop error during failed lend cleanup: %s",
            exc,
        )


def _lend_to_playwright_sync(
    page: Page,
    chromium: SyncPlaywrightChromium[_SyncPageT],
) -> _SyncPageT:
    endpoint = page.lend()
    browser: SyncPlaywrightBrowser[_SyncPageT] | None = None
    try:
        browser = chromium.connect_over_cdp(
            endpoint.url,
            headers=endpoint.headers,
            no_defaults=True,
        )
        pw_page = _first_lent_page(browser.contexts)
    except BaseException:
        _close_sync_quietly(browser)
        endpoint.close()
        raise

    original_browser_close = browser.close
    closed = False

    def _end_attach(*_args: object, **_kwargs: object) -> None:
        nonlocal closed
        if closed:
            return
        closed = True
        try:
            original_browser_close()
        finally:
            endpoint.close()

    _bind_method(pw_page, "close", _end_attach)
    _bind_method(browser, "close", _end_attach)
    return pw_page


async def _lend_to_playwright_async(
    page: AsyncPage,
    chromium: AsyncPlaywrightChromium[_AsyncPageT],
) -> _AsyncPageT:
    endpoint = await page.lend()
    browser: AsyncPlaywrightBrowser[_AsyncPageT] | None = None
    try:
        browser = await chromium.connect_over_cdp(
            endpoint.url,
            headers=endpoint.headers,
            no_defaults=True,
        )
        pw_page = _first_lent_page(browser.contexts)
    except BaseException:
        await _close_async_quietly(browser)
        await endpoint.close()
        raise

    original_browser_close = browser.close
    closed = False

    async def _end_attach(*_args: object, **_kwargs: object) -> None:
        nonlocal closed
        if closed:
            return
        closed = True
        try:
            await original_browser_close()
        finally:
            await endpoint.close()

    _bind_method(pw_page, "close", _end_attach)
    _bind_method(browser, "close", _end_attach)
    return pw_page


def _wrap_browser_use_closer(
    original: Callable[..., Awaitable[object]],
    close_endpoint: Callable[[], Awaitable[None]],
) -> Callable[..., Awaitable[object]]:
    async def _wrapped(*args: object, **kwargs: object) -> object:
        try:
            return await original(*args, **kwargs)
        finally:
            await close_endpoint()

    return _wrapped


def _require_playwright_page(value: object) -> Page | AsyncPage:
    if isinstance(value, AsyncPage | Page):
        return value
    msg = (
        "lend_to_playwright expects a Goodfetch Page or AsyncPage, "
        f"got {type(value).__name__}"
    )
    raise TypeError(msg)


def _require_async_page(value: object) -> AsyncPage:
    if isinstance(value, AsyncPage):
        return value
    msg = (
        "lend_to_browser_use requires an AsyncPage (Browser Use is async-only), "
        f"got {type(value).__name__}"
    )
    raise TypeError(msg)


@overload
def lend_to_playwright(
    page: Page,
    chromium: SyncPlaywrightChromium[_SyncPageT],
) -> _SyncPageT: ...


@overload
def lend_to_playwright(
    page: AsyncPage,
    chromium: AsyncPlaywrightChromium[_AsyncPageT],
) -> Awaitable[_AsyncPageT]: ...


def lend_to_playwright(
    page: Page | AsyncPage,
    chromium: SyncPlaywrightChromium[_SyncPageT] | AsyncPlaywrightChromium[_AsyncPageT],
) -> _SyncPageT | Awaitable[_AsyncPageT]:
    """Lends `page` to Playwright over CDP with `no_defaults=True` (ADRs 0089, 0099).

    Await the call when passing an `AsyncPage` with Playwright's async
    `chromium`, or call it directly when passing a sync `Page` with
    Playwright's sync `chromium`. Connects with the per-attach header token and
    `no_defaults=True`, returns Playwright's `Page` for the lent page, and ends
    the attach when that page (or its Playwright `Browser`) closes without
    closing the browser or the lent page.

    Experimental: outside semver until it is promoted (ADR 0030).
    """
    validated = _require_playwright_page(page)
    if isinstance(validated, AsyncPage):
        return _lend_to_playwright_async(
            validated,
            cast("AsyncPlaywrightChromium[_AsyncPageT]", chromium),
        )
    return _lend_to_playwright_sync(
        validated,
        cast("SyncPlaywrightChromium[_SyncPageT]", chromium),
    )


async def lend_to_browser_use(
    page: AsyncPage,
    browser_session: BrowserUseSessionFactory[_BrowserSessionT],
) -> _BrowserSessionT:
    """Lends `page` to Browser Use with an empty `permissions` list (ADRs 0089, 0099).

    Async-only: takes an `AsyncPage` and the caller's `BrowserSession` class,
    lends the page, instantiates `BrowserSession` with `cdp_url`, `headers`,
    and `permissions=[]`, starts it, and returns the started `BrowserSession`.
    Calling `close()`, `stop()`, or `kill()` on the returned session ends the
    attach and revokes its token without closing the browser.

    Experimental: outside semver until it is promoted (ADR 0030).
    """
    async_page = _require_async_page(page)
    endpoint = await async_page.lend()
    session: _BrowserSessionT | None = None
    try:
        session = browser_session(
            cdp_url=endpoint.url,
            headers=endpoint.headers,
            permissions=[],
        )
        await session.start()
    except BaseException:
        await _stop_session_quietly(session)
        await endpoint.close()
        raise

    closed = False

    async def _close_endpoint() -> None:
        nonlocal closed
        if closed:
            return
        closed = True
        await endpoint.close()

    for method_name in ("stop", "close", "kill"):
        original = getattr(session, method_name, None)
        if callable(original):
            _bind_method(
                session,
                method_name,
                _wrap_browser_use_closer(
                    cast("Callable[..., Awaitable[object]]", original),
                    _close_endpoint,
                ),
            )

    return session

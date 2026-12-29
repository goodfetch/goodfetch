"""Type checks for `AsyncRun.borrow()` and sync `Run.borrow()` (ADRs 0056, 0078, 0089).

Checked by pyright and mypy `--strict`. Verifies Playwright-shaped and
Puppeteer-shaped pages narrow to `AsyncPage`/`Page`, browsers narrow to
`AsyncSession`/`Session`, `exclusive` is refused, and non-borrowable values
are rejected at type-check time without importing Playwright or Puppeteer.
TypeScript's `borrow.test-d.ts` is its twin.
"""

from __future__ import annotations

from typing import Any, assert_type

from goodfetch_collie import (
    AsyncBorrowableBrowser,
    AsyncBorrowablePage,
    AsyncPage,
    AsyncRun,
    BorrowableBrowser,
    BorrowablePage,
    Page,
    Run,
)
from goodfetch_collie_client.generated.handles import AsyncSession, Session


class _AsyncCdp:
    async def send(
        self, method: str, params: dict[str, Any] | None = None
    ) -> dict[str, Any]:
        del method, params
        return {}

    async def detach(self) -> None:
        return None


class _AsyncPwBrowser:
    async def new_browser_cdp_session(self) -> _AsyncCdp:
        return _AsyncCdp()


class _AsyncPwContext:
    @property
    def browser(self) -> _AsyncPwBrowser | None:
        return _AsyncPwBrowser()

    async def new_cdp_session(self, page: object) -> _AsyncCdp:
        del page
        return _AsyncCdp()


class _AsyncPwPage:
    @property
    def context(self) -> _AsyncPwContext:
        return _AsyncPwContext()


class _AsyncPupTarget:
    async def create_cdp_session(self) -> _AsyncCdp:
        return _AsyncCdp()


class _AsyncPupBrowser:
    @property
    def target(self) -> _AsyncPupTarget:
        return _AsyncPupTarget()


class _AsyncPupPage:
    async def create_cdp_session(self) -> _AsyncCdp:
        return _AsyncCdp()


class _SyncCdp:
    def send(self, method: str, params: dict[str, Any] | None = None) -> dict[str, Any]:
        del method, params
        return {}

    def detach(self) -> None:
        return None


class _SyncPwBrowser:
    def new_browser_cdp_session(self) -> _SyncCdp:
        return _SyncCdp()


class _SyncPwContext:
    @property
    def browser(self) -> _SyncPwBrowser | None:
        return _SyncPwBrowser()

    def new_cdp_session(self, page: object) -> _SyncCdp:
        del page
        return _SyncCdp()


class _SyncPwPage:
    @property
    def context(self) -> _SyncPwContext:
        return _SyncPwContext()


class _SyncPupTarget:
    def create_cdp_session(self) -> _SyncCdp:
        return _SyncCdp()


class _SyncPupBrowser:
    @property
    def target(self) -> _SyncPupTarget:
        return _SyncPupTarget()


class _SyncPupPage:
    def create_cdp_session(self) -> _SyncCdp:
        return _SyncCdp()


class _AsyncPwContextNoBrowser:
    async def new_cdp_session(self, page: object) -> _AsyncCdp:
        del page
        return _AsyncCdp()


class _AsyncPwPageNoBrowser:
    @property
    def context(self) -> _AsyncPwContextNoBrowser:
        return _AsyncPwContextNoBrowser()


class _SyncPwContextNoBrowser:
    def new_cdp_session(self, page: object) -> _SyncCdp:
        del page
        return _SyncCdp()


class _SyncPwPageNoBrowser:
    @property
    def context(self) -> _SyncPwContextNoBrowser:
        return _SyncPwContextNoBrowser()


async def check_async_borrow(
    run: AsyncRun,
    pw_page: _AsyncPwPage,
    pw_page_no_browser: _AsyncPwPageNoBrowser,
    pup_page: _AsyncPupPage,
    pw_browser: _AsyncPwBrowser,
    pup_browser: _AsyncPupBrowser,
    any_page: AsyncBorrowablePage,
    any_browser: AsyncBorrowableBrowser,
) -> None:
    """AsyncRun.borrow narrows pages to AsyncPage and browsers to AsyncSession."""
    assert_type(await run.borrow(pw_page), AsyncPage)
    assert_type(await run.borrow(pw_page_no_browser), AsyncPage)
    assert_type(await run.borrow(pup_page), AsyncPage)
    assert_type(await run.borrow(any_page), AsyncPage)
    assert_type(await run.borrow(pw_browser), AsyncSession)
    assert_type(await run.borrow(pup_browser), AsyncSession)
    assert_type(await run.borrow(any_browser), AsyncSession)
    await run.borrow(pw_page, exclusive=True)  # type: ignore[call-overload]
    await run.borrow("not-a-page")  # type: ignore[call-overload]


def check_sync_borrow(
    run: Run,
    pw_page: _SyncPwPage,
    pw_page_no_browser: _SyncPwPageNoBrowser,
    pup_page: _SyncPupPage,
    pw_browser: _SyncPwBrowser,
    pup_browser: _SyncPupBrowser,
    any_page: BorrowablePage,
    any_browser: BorrowableBrowser,
) -> None:
    """Sync Run.borrow narrows pages to Page and browsers to Session."""
    assert_type(run.borrow(pw_page), Page)
    assert_type(run.borrow(pw_page_no_browser), Page)
    assert_type(run.borrow(pup_page), Page)
    assert_type(run.borrow(any_page), Page)
    assert_type(run.borrow(pw_browser), Session)
    assert_type(run.borrow(pup_browser), Session)
    assert_type(run.borrow(any_browser), Session)
    run.borrow(pw_page, exclusive=True)  # type: ignore[call-overload]
    run.borrow("not-a-page")  # type: ignore[call-overload]

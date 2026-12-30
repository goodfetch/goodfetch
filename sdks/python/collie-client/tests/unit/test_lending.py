"""Unit tests for `lend_to_playwright` and `lend_to_browser_use` (ADRs 0089, 0099)."""

from __future__ import annotations

import tomllib
from typing import TYPE_CHECKING, Any, cast

import pytest
from goodfetch_collie import (
    AttachEndedError,
    lend_to_browser_use,
    lend_to_playwright,
)
from goodfetch_collie_client.generated import models
from goodfetch_collie_client.generated.handles import (
    AsyncPage,
    AsyncSession,
    Page,
    Session,
)
from goodfetch_collie_client.lending import (
    lend_to_browser_use as client_lend_to_browser_use,
)
from goodfetch_collie_client.lending import (
    lend_to_playwright as client_lend_to_playwright,
)
from goodfetch_foxhound import (
    lend_to_browser_use as foxhound_lend_to_browser_use,
)
from goodfetch_foxhound import (
    lend_to_playwright as foxhound_lend_to_playwright,
)
from goodfetch_test_support import WORKSPACE
from pydantic import BaseModel, ConfigDict

if TYPE_CHECKING:
    from typing import Self

    from goodfetch_collie_client.handle import AsyncHandleHost, HandleHost

CANARY_TOKEN = "lend-helper-canary-4a9b7c2d1e3f"
LEND_URL = "ws://127.0.0.1:49200/devtools/browser/page-1.lend-1"


class _FakeSyncEndpointHost:
    def __init__(
        self, endpoint_id: models.CdpEndpointId, closes: list[tuple[str, BaseModel]]
    ) -> None:
        self.id = endpoint_id
        self._closed = False
        self._closes = closes

    def close(self, operation: str, params: BaseModel) -> None:
        if self._closed:
            return
        self._closed = True
        self._closes.append((operation, params))


class _FakeSyncPageHost:
    def __init__(self) -> None:
        self.id = models.PageId("page-1")
        self.calls: list[tuple[str, BaseModel]] = []
        self.endpoint_closes: list[tuple[str, BaseModel]] = []

    def call(
        self, operation: str, params: BaseModel, *, timeout_setting: str | None = None
    ) -> object:
        _ = timeout_setting
        self.calls.append((operation, params))
        return {
            "cdp_endpoint_id": "page-1.lend-1",
            "url": LEND_URL,
            "headers": {"Authorization": f"Bearer {CANARY_TOKEN}"},
        }

    def child(self, id: models.CdpEndpointId) -> _FakeSyncEndpointHost:
        return _FakeSyncEndpointHost(id, self.endpoint_closes)


class _FakeAsyncEndpointHost:
    def __init__(
        self, endpoint_id: models.CdpEndpointId, closes: list[tuple[str, BaseModel]]
    ) -> None:
        self.id = endpoint_id
        self._closed = False
        self._closes = closes

    async def close(self, operation: str, params: BaseModel) -> None:
        if self._closed:
            return
        self._closed = True
        self._closes.append((operation, params))


class _FakeAsyncPageHost:
    def __init__(self) -> None:
        self.id = models.PageId("page-1")
        self.calls: list[tuple[str, BaseModel]] = []
        self.endpoint_closes: list[tuple[str, BaseModel]] = []

    async def call(
        self, operation: str, params: BaseModel, *, timeout_setting: str | None = None
    ) -> object:
        _ = timeout_setting
        self.calls.append((operation, params))
        return {
            "cdp_endpoint_id": "page-1.lend-1",
            "url": LEND_URL,
            "headers": {"Authorization": f"Bearer {CANARY_TOKEN}"},
        }

    def child(self, id: models.CdpEndpointId) -> _FakeAsyncEndpointHost:
        return _FakeAsyncEndpointHost(id, self.endpoint_closes)


def _make_sync_page() -> tuple[Page, _FakeSyncPageHost]:
    host = _FakeSyncPageHost()
    page = Page(
        cast("HandleHost[models.PageId]", host),
        cast("Session", object()),
    )
    return page, host


def _make_async_page() -> tuple[AsyncPage, _FakeAsyncPageHost]:
    host = _FakeAsyncPageHost()
    page = AsyncPage(
        cast("AsyncHandleHost[models.PageId]", host),
        cast("AsyncSession", object()),
    )
    return page, host


class _FakeSyncPlaywrightPage:
    def __init__(self) -> None:
        self.native_close_calls = 0

    def close(
        self, *, run_before_unload: bool | None = None, reason: str | None = None
    ) -> None:
        _ = (run_before_unload, reason)
        self.native_close_calls += 1

    def __enter__(self) -> Self:
        return self

    def __exit__(self, *_: object) -> None:
        self.close()


class _FakeSyncPlaywrightContext:
    def __init__(self, pages: list[_FakeSyncPlaywrightPage]) -> None:
        self._pages = pages

    @property
    def pages(self) -> list[_FakeSyncPlaywrightPage]:
        return list(self._pages)


class _FakeSyncPlaywrightBrowser:
    def __init__(self, contexts: list[_FakeSyncPlaywrightContext]) -> None:
        self._contexts = contexts
        self.close_calls = 0

    @property
    def contexts(self) -> list[_FakeSyncPlaywrightContext]:
        return list(self._contexts)

    def close(self, *, reason: str | None = None) -> None:
        _ = reason
        self.close_calls += 1


class _FakeSyncChromium:
    def __init__(
        self,
        browser: _FakeSyncPlaywrightBrowser | None = None,
        *,
        fail_with: BaseException | None = None,
    ) -> None:
        self._browser = browser
        self._fail_with = fail_with
        self.connect_calls: list[tuple[str, dict[str, str] | None, bool | None]] = []

    def connect_over_cdp(
        self,
        endpoint_url: str,
        *,
        headers: dict[str, str] | None = None,
        no_defaults: bool | None = None,
    ) -> _FakeSyncPlaywrightBrowser:
        self.connect_calls.append((endpoint_url, headers, no_defaults))
        if self._fail_with is not None:
            raise self._fail_with
        assert self._browser is not None
        return self._browser


class _FakeAsyncPlaywrightPage:
    def __init__(self) -> None:
        self.native_close_calls = 0

    async def close(
        self, *, run_before_unload: bool | None = None, reason: str | None = None
    ) -> None:
        _ = (run_before_unload, reason)
        self.native_close_calls += 1

    async def __aenter__(self) -> Self:
        return self

    async def __aexit__(self, *_: object) -> None:
        await self.close()


class _FakeAsyncPlaywrightContext:
    def __init__(self, pages: list[_FakeAsyncPlaywrightPage]) -> None:
        self._pages = pages

    @property
    def pages(self) -> list[_FakeAsyncPlaywrightPage]:
        return list(self._pages)


class _FakeAsyncPlaywrightBrowser:
    def __init__(self, contexts: list[_FakeAsyncPlaywrightContext]) -> None:
        self._contexts = contexts
        self.close_calls = 0

    @property
    def contexts(self) -> list[_FakeAsyncPlaywrightContext]:
        return list(self._contexts)

    async def close(self, *, reason: str | None = None) -> None:
        _ = reason
        self.close_calls += 1


class _FakeAsyncChromium:
    def __init__(
        self,
        browser: _FakeAsyncPlaywrightBrowser | None = None,
        *,
        fail_with: BaseException | None = None,
    ) -> None:
        self._browser = browser
        self._fail_with = fail_with
        self.connect_calls: list[tuple[str, dict[str, str] | None, bool | None]] = []

    async def connect_over_cdp(
        self,
        endpoint_url: str,
        *,
        headers: dict[str, str] | None = None,
        no_defaults: bool | None = None,
    ) -> _FakeAsyncPlaywrightBrowser:
        self.connect_calls.append((endpoint_url, headers, no_defaults))
        if self._fail_with is not None:
            raise self._fail_with
        assert self._browser is not None
        return self._browser


class _StrictPydanticBrowserSession(BaseModel):
    """Mimics Browser Use 0.13.x `BrowserSession` (`extra='forbid'`)."""

    model_config = ConfigDict(
        arbitrary_types_allowed=True,
        validate_assignment=True,
        extra="forbid",
    )

    cdp_url: str | None = None
    headers: dict[str, str] | None = None
    permissions: list[str] | None = None
    started: int = 0
    stopped: int = 0
    killed: int = 0
    fail_on_start: bool = False

    async def start(self) -> None:
        self.started += 1
        if self.fail_on_start:
            msg = "cdp handshake refused"
            raise RuntimeError(msg)

    async def stop(self) -> None:
        self.stopped += 1

    async def close(self) -> None:
        await self.stop()

    async def kill(self) -> None:
        self.killed += 1


def test_sync_lend_to_playwright_sets_no_defaults_and_ends_attach_on_close() -> None:
    """Sync helper passes headers + no_defaults=True and closes browser + endpoint."""
    page, host = _make_sync_page()
    pw_page_impl = _FakeSyncPlaywrightPage()
    browser = _FakeSyncPlaywrightBrowser([_FakeSyncPlaywrightContext([pw_page_impl])])
    chromium = _FakeSyncChromium(browser)

    lent = lend_to_playwright(page, chromium)

    assert lent is pw_page_impl
    assert chromium.connect_calls == [
        (LEND_URL, {"Authorization": f"Bearer {CANARY_TOKEN}"}, True)
    ]
    assert host.endpoint_closes == []

    with lent as entered:
        assert entered is pw_page_impl

    assert pw_page_impl.native_close_calls == 0
    assert browser.close_calls == 1
    assert len(host.endpoint_closes) == 1
    assert host.endpoint_closes[0][0] == "cdp_endpoint.close"

    # Idempotent second close and browser close send nothing more.
    lent.close()
    browser.close()
    assert browser.close_calls == 1
    assert len(host.endpoint_closes) == 1


def test_sync_lend_to_playwright_closes_endpoint_when_browser_closes_directly() -> None:
    """Closing the Playwright Browser directly also ends the attach idempotently."""
    page, host = _make_sync_page()
    pw_page_impl = _FakeSyncPlaywrightPage()
    browser = _FakeSyncPlaywrightBrowser([_FakeSyncPlaywrightContext([pw_page_impl])])
    chromium = _FakeSyncChromium(browser)

    lent = lend_to_playwright(page, chromium)
    browser.close()
    lent.close()

    assert pw_page_impl.native_close_calls == 0
    assert browser.close_calls == 1
    assert len(host.endpoint_closes) == 1


def test_sync_lend_to_playwright_cleans_up_endpoint_when_connect_fails() -> None:
    """A failed connect_over_cdp closes the endpoint so the Session is not leaked."""
    page, host = _make_sync_page()
    chromium = _FakeSyncChromium(fail_with=RuntimeError("connect failed"))

    with pytest.raises(RuntimeError, match="connect failed"):
        lend_to_playwright(page, chromium)

    assert len(host.endpoint_closes) == 1


def test_sync_lend_to_playwright_raises_attach_ended_when_no_page_found() -> None:
    """Missing lent page closes browser + endpoint and raises AttachEndedError."""
    page, host = _make_sync_page()
    browser = _FakeSyncPlaywrightBrowser([])
    chromium = _FakeSyncChromium(browser)

    with pytest.raises(AttachEndedError) as exc_info:
        lend_to_playwright(page, chromium)

    assert exc_info.value.code == "attach_ended"
    assert browser.close_calls == 1
    assert len(host.endpoint_closes) == 1


@pytest.mark.anyio
async def test_async_lend_to_playwright_connects_with_no_defaults_and_ends_attach() -> (
    None
):
    """Async helper passes headers + no_defaults=True on asyncio and trio."""
    page, host = _make_async_page()
    pw_page_impl = _FakeAsyncPlaywrightPage()
    browser = _FakeAsyncPlaywrightBrowser([_FakeAsyncPlaywrightContext([pw_page_impl])])
    chromium = _FakeAsyncChromium(browser)

    lent = await lend_to_playwright(page, chromium)

    assert lent is pw_page_impl
    assert chromium.connect_calls == [
        (LEND_URL, {"Authorization": f"Bearer {CANARY_TOKEN}"}, True)
    ]
    assert host.endpoint_closes == []

    async with lent as entered:
        assert entered is pw_page_impl

    assert pw_page_impl.native_close_calls == 0
    assert browser.close_calls == 1
    assert len(host.endpoint_closes) == 1
    assert host.endpoint_closes[0][0] == "cdp_endpoint.close"

    await lent.close()
    await browser.close()
    assert browser.close_calls == 1
    assert len(host.endpoint_closes) == 1


@pytest.mark.anyio
async def test_async_lend_to_playwright_cleans_up_on_error_and_empty_pages() -> None:
    """Async helper closes endpoint on connect error and empty page list."""
    page1, host1 = _make_async_page()
    failing = _FakeAsyncChromium(fail_with=RuntimeError("async connect failed"))
    with pytest.raises(RuntimeError, match="async connect failed"):
        await lend_to_playwright(page1, failing)
    assert len(host1.endpoint_closes) == 1

    page2, host2 = _make_async_page()
    empty_browser = _FakeAsyncPlaywrightBrowser([_FakeAsyncPlaywrightContext([])])
    empty_chromium = _FakeAsyncChromium(empty_browser)
    with pytest.raises(AttachEndedError) as exc_info:
        await lend_to_playwright(page2, empty_chromium)
    assert exc_info.value.code == "attach_ended"
    assert empty_browser.close_calls == 1
    assert len(host2.endpoint_closes) == 1


@pytest.mark.anyio
@pytest.mark.parametrize(
    ("method", "expected_stop", "expected_kill"),
    [
        pytest.param("close", 1, 0, id="close"),
        pytest.param("stop", 1, 0, id="stop"),
        pytest.param("kill", 0, 1, id="kill"),
    ],
)
async def test_lend_to_browser_use_passes_empty_permissions_and_ends_attach(
    method: str,
    expected_stop: int,
    expected_kill: int,
) -> None:
    """Async Browser Use helper starts with permissions=[] and ends attach on close."""
    page, host = _make_async_page()

    session = await lend_to_browser_use(page, _StrictPydanticBrowserSession)

    assert isinstance(session, _StrictPydanticBrowserSession)
    assert session.cdp_url == LEND_URL
    assert session.headers == {"Authorization": f"Bearer {CANARY_TOKEN}"}
    assert session.permissions == []
    assert session.started == 1
    assert host.endpoint_closes == []

    await getattr(session, method)()
    assert session.stopped == expected_stop
    assert session.killed == expected_kill
    assert len(host.endpoint_closes) == 1
    assert host.endpoint_closes[0][0] == "cdp_endpoint.close"

    # Closing again is idempotent for the Goodfetch endpoint.
    await session.close()
    assert len(host.endpoint_closes) == 1


@pytest.mark.anyio
async def test_lend_to_browser_use_cleans_up_endpoint_when_start_fails() -> None:
    """If BrowserSession.start() raises, the lent endpoint is closed immediately."""
    page, host = _make_async_page()

    def _failing_session(
        *,
        cdp_url: str,
        headers: dict[str, str],
        permissions: list[str],
    ) -> _StrictPydanticBrowserSession:
        return _StrictPydanticBrowserSession(
            cdp_url=cdp_url,
            headers=headers,
            permissions=permissions,
            fail_on_start=True,
        )

    with pytest.raises(RuntimeError, match="cdp handshake refused"):
        await lend_to_browser_use(page, _failing_session)

    assert len(host.endpoint_closes) == 1


@pytest.mark.anyio
async def test_lending_helpers_reject_wrong_page_types_at_runtime() -> None:
    """Sync Page is rejected by lend_to_browser_use; non-Page is rejected by both."""
    sync_page, sync_host = _make_sync_page()

    with pytest.raises(TypeError, match="AsyncPage"):
        await lend_to_browser_use(cast("Any", sync_page), _StrictPydanticBrowserSession)
    assert sync_host.calls == []

    with pytest.raises(TypeError, match="Page"):
        lend_to_playwright(cast("Any", object()), cast("Any", _FakeSyncChromium()))


def test_lending_helpers_reexported_and_wheels_do_not_depend_on_libraries() -> None:
    """Both Products re-export both helpers; no Python SDK wheel depends on them."""
    assert lend_to_playwright is client_lend_to_playwright
    assert foxhound_lend_to_playwright is client_lend_to_playwright
    assert lend_to_browser_use is client_lend_to_browser_use
    assert foxhound_lend_to_browser_use is client_lend_to_browser_use

    for rel in (
        "sdks/python/collie-client/pyproject.toml",
        "sdks/python/collie/pyproject.toml",
        "sdks/python/foxhound/pyproject.toml",
    ):
        data = tomllib.loads((WORKSPACE / rel).read_text(encoding="utf-8"))
        project = data["project"]
        reqs: list[str] = list(project.get("dependencies", []))
        for extra_reqs in project.get("optional-dependencies", {}).values():
            reqs.extend(extra_reqs)
        lowered = [r.lower() for r in reqs]
        assert not any("playwright" in r for r in lowered), (
            f"{rel} depends on playwright"
        )
        assert not any("browser-use" in r or "browser_use" in r for r in lowered), (
            f"{rel} depends on browser-use"
        )

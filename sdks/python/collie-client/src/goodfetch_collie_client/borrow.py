"""Borrowing the program's own Playwright or Puppeteer page or browser (`run.borrow()`).

Implements ADRs 0056, 0078, 0089, and 0114:
- Structural `Protocol` types match Playwright Python and Puppeteer-shaped
  pages and browsers so no SDK package depends on Playwright or Puppeteer (G7).
- Relays CDP frames in both directions over the SDK's JSON-RPC connection
  (`$/borrow_command`, `$/borrow_frame`, `$/borrow_ready`) under `$/credit`
  without opening a listening port, on both asyncio and Trio.
- When a browser-level CDP session is available (`new_browser_cdp_session()`
  or Puppeteer's `target.create_cdp_session()`), routes target commands via
  `Target.attachToTarget` (`flatten=False`) and `Target.sendMessageToTarget` /
  `Target.receivedMessageFromTarget`, answering browser-level
  `Target.setAutoAttach` directly because Chromium rejects `flatten=False` at
  browser level and routes `flatten=True` sessions only over flat `sessionId`.
- Ending the borrow sends `$/cancel`, waits for `BorrowEnded`, and detaches
  the CDP session without closing the caller's page or browser.

TypeScript's `borrow.ts` is its twin.
"""

from __future__ import annotations

import contextlib
import json
import logging
import math
from dataclasses import dataclass
from typing import (
    TYPE_CHECKING,
    Any,
    Literal,
    Never,
    Protocol,
    TypeAlias,
    cast,
)

import anyio

from goodfetch_collie_client._framing import object_members
from goodfetch_collie_client.generated.errors import (
    BorrowRequiresCDPError,
    CallCancelledError,
    ClosedError,
    SettingInvalidError,
)
from goodfetch_collie_client.goodfetch_error import runtime_message
from goodfetch_collie_client.host_logging import CLIENT_LOGGER
from goodfetch_collie_client.listeners import Streams, spawner

if TYPE_CHECKING:
    from collections.abc import Awaitable, Callable, Mapping

    from goodfetch_collie_client._relink import ResumableStream

__all__ = [
    "ActiveBorrow",
    "AsyncBorrowableBrowser",
    "AsyncBorrowableCDPSession",
    "AsyncBorrowableContext",
    "AsyncBorrowablePage",
    "AsyncBorrowablePlaywrightBrowser",
    "AsyncBorrowablePlaywrightPage",
    "AsyncBorrowablePuppeteerBrowser",
    "AsyncBorrowablePuppeteerPage",
    "AsyncBorrowablePuppeteerTarget",
    "BorrowStreams",
    "BorrowableBrowser",
    "BorrowableCDPSession",
    "BorrowableContext",
    "BorrowablePage",
    "BorrowablePlaywrightBrowser",
    "BorrowablePlaywrightPage",
    "BorrowablePuppeteerBrowser",
    "BorrowablePuppeteerPage",
    "BorrowablePuppeteerTarget",
    "start_borrow",
]

_logger = logging.getLogger(CLIENT_LOGGER)

_INITIAL_COMMAND_CREDITS = 64
"""How many `$/borrow_command` notifications the engine may send ahead."""

_PAGE_ONLY_SESSION_ID = "goodfetch-borrowed-page"
"""Synthetic CDP session ID used when only a page-level CDP session is available."""

_BROWSER_TARGET_EVENTS: tuple[str, ...] = (
    "Target.targetCreated",
    "Target.targetDestroyed",
    "Target.targetInfoChanged",
    "Target.targetCrashed",
    "Target.attachedToTarget",
    "Target.detachedFromTarget",
)

_PAGE_FALLBACK_EVENTS: tuple[str, ...] = (
    "Page.loadEventFired",
    "Page.domContentEventFired",
    "Page.frameNavigated",
    "Page.frameStartedLoading",
    "Page.frameStoppedLoading",
    "Page.frameAttached",
    "Page.frameDetached",
    "Page.javascriptDialogOpening",
    "Page.javascriptDialogClosed",
    "Page.lifecycleEvent",
    "Page.windowOpen",
    "Fetch.requestPaused",
    "Fetch.authRequired",
    "Network.requestWillBeSent",
    "Network.responseReceived",
    "Network.loadingFinished",
    "Network.loadingFailed",
    "Runtime.consoleAPICalled",
    "Runtime.exceptionThrown",
    "Runtime.executionContextCreated",
    "Runtime.executionContextDestroyed",
    "Runtime.executionContextsCleared",
    "DOM.documentUpdated",
    "Inspector.detached",
    "Inspector.targetCrashed",
    "Target.detachedFromTarget",
)


# ── Structural Protocols (no Playwright / Puppeteer dependency; G7) ──────────


class AsyncBorrowableCDPSession(Protocol):
    """Minimal async CDP session shape accepted by `AsyncRun.borrow()`.

    Matched structurally by Playwright Python's async `CDPSession` and
    Puppeteer-shaped async CDP sessions without importing either package.
    """

    def send(
        self, method: str, params: dict[str, Any] | None = None
    ) -> Awaitable[object]:
        """Sends one CDP command and awaits its result object."""
        ...

    def detach(self) -> Awaitable[None]:
        """Detaches the CDP session without closing the underlying page or browser."""
        ...


class BorrowableCDPSession(Protocol):
    """Minimal sync CDP session shape accepted by `Run.borrow()`.

    Matched structurally by Playwright Python's sync `CDPSession` without
    importing Playwright.
    """

    def send(self, method: str, params: dict[str, Any] | None = None) -> object:
        """Sends one CDP command and returns its result object."""
        ...

    def detach(self) -> None:
        """Detaches the CDP session without closing the underlying page or browser."""
        ...


class AsyncBorrowableContext(Protocol):
    """Minimal async Playwright browser-context shape for `AsyncRun.borrow(page)`."""

    def new_cdp_session(self, page: Never) -> Awaitable[AsyncBorrowableCDPSession]:
        """Opens a CDP session attached to `page`."""
        ...


class BorrowableContext(Protocol):
    """Minimal sync Playwright browser-context shape for `Run.borrow(page)`."""

    def new_cdp_session(self, page: Never) -> BorrowableCDPSession:
        """Opens a CDP session attached to `page`."""
        ...


class AsyncBorrowablePlaywrightPage(Protocol):
    """Minimal async Playwright `Page` shape accepted by `AsyncRun.borrow(page)`."""

    @property
    def context(self) -> AsyncBorrowableContext:
        """Browser context owning this page."""
        ...


class BorrowablePlaywrightPage(Protocol):
    """Minimal sync Playwright `Page` shape accepted by `Run.borrow(page)`."""

    @property
    def context(self) -> BorrowableContext:
        """Browser context owning this page."""
        ...


class AsyncBorrowablePuppeteerPage(Protocol):
    """Minimal Puppeteer-shaped async page accepted by `AsyncRun.borrow(page)`."""

    def create_cdp_session(self) -> Awaitable[AsyncBorrowableCDPSession]:
        """Opens a CDP session attached to this page."""
        ...


class BorrowablePuppeteerPage(Protocol):
    """Minimal Puppeteer-shaped sync page accepted by `Run.borrow(page)`."""

    def create_cdp_session(self) -> BorrowableCDPSession:
        """Opens a CDP session attached to this page."""
        ...


class AsyncBorrowablePlaywrightBrowser(Protocol):
    """Minimal async Playwright `Browser` shape for `AsyncRun.borrow(browser)`."""

    def new_browser_cdp_session(self) -> Awaitable[AsyncBorrowableCDPSession]:
        """Opens a browser-level CDP session on this browser."""
        ...


class BorrowablePlaywrightBrowser(Protocol):
    """Minimal sync Playwright `Browser` shape for `Run.borrow(browser)`."""

    def new_browser_cdp_session(self) -> BorrowableCDPSession:
        """Opens a browser-level CDP session on this browser."""
        ...


class AsyncBorrowablePuppeteerTarget(Protocol):
    """Browser target exposing an async CDP session."""

    def create_cdp_session(self) -> Awaitable[AsyncBorrowableCDPSession]:
        """Opens a browser-level CDP session."""
        ...


class BorrowablePuppeteerTarget(Protocol):
    """Browser target exposing a sync CDP session."""

    def create_cdp_session(self) -> BorrowableCDPSession:
        """Opens a browser-level CDP session."""
        ...


class AsyncBorrowablePuppeteerBrowser(Protocol):
    """Minimal Puppeteer-shaped async browser for `AsyncRun.borrow(browser)`."""

    @property
    def target(self) -> AsyncBorrowablePuppeteerTarget:
        """Browser target whose `create_cdp_session()` opens a CDP session."""
        ...


class BorrowablePuppeteerBrowser(Protocol):
    """Minimal Puppeteer-shaped sync browser for `Run.borrow(browser)`."""

    @property
    def target(self) -> BorrowablePuppeteerTarget:
        """Browser target whose `create_cdp_session()` opens a CDP session."""
        ...


AsyncBorrowablePage: TypeAlias = (
    AsyncBorrowablePlaywrightPage | AsyncBorrowablePuppeteerPage
)
"""An async Playwright or Puppeteer-shaped page for `AsyncRun.borrow(page)`."""

BorrowablePage: TypeAlias = BorrowablePlaywrightPage | BorrowablePuppeteerPage
"""A sync Playwright or Puppeteer-shaped page for `Run.borrow(page)`."""

AsyncBorrowableBrowser: TypeAlias = (
    AsyncBorrowablePlaywrightBrowser | AsyncBorrowablePuppeteerBrowser
)
"""An async Playwright or Puppeteer-shaped browser for `AsyncRun.borrow(browser)`."""

BorrowableBrowser: TypeAlias = BorrowablePlaywrightBrowser | BorrowablePuppeteerBrowser
"""A sync Playwright or Puppeteer-shaped browser accepted by `Run.borrow(browser)`."""


# ── Runtime target inspection and CDP session adaptation ─────────────────────


class _EventSource:
    """Normalizes `on` / `remove_listener` / `off` across pyee and custom wrappers."""

    def __init__(self, target: object) -> None:
        on_fn = getattr(target, "on", None)
        off_fn = getattr(target, "remove_listener", None) or getattr(
            target, "off", None
        )
        self._on: Callable[[str, Callable[..., Any]], Any] | None = (
            on_fn if callable(on_fn) else None
        )
        self._off: Callable[[str, Callable[..., Any]], Any] | None = (
            off_fn if callable(off_fn) else None
        )

    def on(self, event: str, listener: Callable[..., Any]) -> Callable[[], None]:
        if self._on is None:
            return lambda: None
        self._on(event, listener)

        def _unsubscribe() -> None:
            if self._off is not None:
                with contextlib.suppress(Exception):
                    self._off(event, listener)

        return _unsubscribe


@dataclass(frozen=True)
class _RuntimeCdpSession:
    send: Callable[[str, dict[str, Any] | None], Awaitable[object]]
    detach: Callable[[], Awaitable[None]]
    events: _EventSource


def _invalid_borrow_target(reason: str) -> SettingInvalidError:
    fix = "Pass a Playwright or Puppeteer Chromium Page or Browser to `run.borrow()`."
    message = runtime_message(
        f"`run.borrow()` expects a Playwright or Puppeteer Page or Browser ({reason})",
        operation="run.borrow",
        fix=fix,
    )
    return SettingInvalidError(
        message,
        operation="run.borrow",
        fix=fix,
        details={"key": "run.borrow", "layer": "run", "reason": reason},
    )


def _as_runtime_cdp_session(raw: object) -> _RuntimeCdpSession:
    send_fn = getattr(raw, "send", None)
    detach_fn = getattr(raw, "detach", None)
    if not callable(send_fn) or not callable(detach_fn):
        raise _invalid_borrow_target("invalid CDP session shape")

    async def _send(method: str, params: dict[str, Any] | None = None) -> object:
        result = send_fn(method) if params is None else send_fn(method, params)
        if hasattr(result, "__await__"):
            return await cast("Awaitable[object]", result)
        return result

    async def _detach() -> None:
        result = detach_fn()
        if hasattr(result, "__await__"):
            await cast("Awaitable[None]", result)

    return _RuntimeCdpSession(
        send=_send,
        detach=_detach,
        events=_EventSource(raw),
    )


def _browser_type_name(browser: object) -> str:
    if browser is None:
        return "chromium"
    bt = getattr(browser, "browser_type", None)
    if bt is None:
        bt_fn = getattr(browser, "browserType", None)
        if callable(bt_fn):
            with contextlib.suppress(Exception):
                bt = bt_fn()
    if bt is None:
        return "chromium"
    name = getattr(bt, "name", None)
    if callable(name):
        with contextlib.suppress(Exception):
            name = name()
    if isinstance(name, str) and name.strip():
        return name.strip().lower()
    return "chromium"


def _is_chromium_family(browser_name: str) -> bool:
    return browser_name in {
        "chromium",
        "chrome",
        "msedge",
        "edge",
        "brave",
        "chromium-headless-shell",
    }


def _looks_like_non_chromium_cdp_error(error: BaseException) -> bool:
    msg = str(error).lower()
    return (
        "only available in chromium" in msg
        or "cdp session is only available" in msg
        or "not supported on firefox" in msg
        or "not supported on webkit" in msg
    )


def _get_optional_attr(obj: object, *names: str) -> object:
    for name in names:
        val = getattr(obj, name, None)
        if val is not None:
            return val
    return None


@dataclass(frozen=True)
class _ParsedTarget:
    kind: Literal[
        "playwright-page",
        "puppeteer-page",
        "playwright-browser",
        "puppeteer-browser",
    ]
    raw: object
    browser_name: str
    context: object | None = None
    browser: object | None = None
    target: object | None = None


def _parse_target(target: object) -> _ParsedTarget:
    if target is None:
        raise _invalid_borrow_target("target is None")

    # 1. Playwright page: `page.context` property (or `page.context()` method).
    ctx = getattr(target, "context", None)
    if callable(ctx):
        ctx = ctx()
    if ctx is not None and callable(
        _get_optional_attr(ctx, "new_cdp_session", "newCDPSession")
    ):
        browser = getattr(ctx, "browser", None)
        if callable(browser):
            browser = browser()
        return _ParsedTarget(
            kind="playwright-page",
            raw=target,
            browser_name=_browser_type_name(browser),
            context=ctx,
            browser=browser,
        )

    # 2. Puppeteer-shaped page: `create_cdp_session()` / `createCDPSession()`.
    if callable(_get_optional_attr(target, "create_cdp_session", "createCDPSession")):
        browser = getattr(target, "browser", None)
        if callable(browser):
            browser = browser()
        return _ParsedTarget(
            kind="puppeteer-page",
            raw=target,
            browser_name=_browser_type_name(browser),
            browser=browser,
        )

    # 3. Playwright browser: `new_browser_cdp_session()` / `newBrowserCDPSession()`.
    if callable(
        _get_optional_attr(target, "new_browser_cdp_session", "newBrowserCDPSession")
    ):
        return _ParsedTarget(
            kind="playwright-browser",
            raw=target,
            browser_name=_browser_type_name(target),
            browser=target,
        )

    # 4. Puppeteer-shaped browser: `target.create_cdp_session()` / `createCDPSession()`.
    browser_target = getattr(target, "target", None)
    if callable(browser_target):
        browser_target = browser_target()
    if browser_target is not None and callable(
        _get_optional_attr(browser_target, "create_cdp_session", "createCDPSession")
    ):
        return _ParsedTarget(
            kind="puppeteer-browser",
            raw=target,
            browser_name=_browser_type_name(target),
            browser=target,
            target=browser_target,
        )

    raise _invalid_borrow_target(
        "expected a page with `context.new_cdp_session` or `create_cdp_session()`, "
        "or a browser with `new_browser_cdp_session()` or `target.create_cdp_session()`"
    )


async def _await_if_needed(value: object) -> object:
    if hasattr(value, "__await__"):
        return await cast("Awaitable[object]", value)
    return value


async def _try_open_browser_cdp_session(browser: object) -> _RuntimeCdpSession | None:
    if browser is None:
        return None
    open_pw = _get_optional_attr(
        browser, "new_browser_cdp_session", "newBrowserCDPSession"
    )
    if callable(open_pw):
        try:
            raw = await _await_if_needed(open_pw())
            return _as_runtime_cdp_session(raw)
        except Exception as error:
            if _looks_like_non_chromium_cdp_error(error):
                raise
            return None
    browser_target = getattr(browser, "target", None)
    if callable(browser_target):
        with contextlib.suppress(Exception):
            browser_target = browser_target()
    if browser_target is not None:
        open_pup = _get_optional_attr(
            browser_target, "create_cdp_session", "createCDPSession"
        )
        if callable(open_pup):
            try:
                raw = await _await_if_needed(open_pup())
                return _as_runtime_cdp_session(raw)
            except Exception as error:
                if _looks_like_non_chromium_cdp_error(error):
                    raise
                return None
    return None


@dataclass(frozen=True)
class _TargetInfo:
    target_id: str
    browser_context_id: str | None
    raw: dict[str, Any]


async def _read_target_info(session: _RuntimeCdpSession) -> _TargetInfo:
    response = await session.send("Target.getTargetInfo", None)
    members = object_members(response)
    info = object_members(members.get("targetInfo")) if members is not None else None
    if (
        info is None
        or not isinstance(info.get("targetId"), str)
        or not info["targetId"]
    ):
        fix = (
            "Ensure the page belongs to a Chromium-family browser supporting"
            " Target.getTargetInfo."
        )
        message = runtime_message(
            "`run.borrow()` could not resolve the borrowed page's target ID via"
            " Target.getTargetInfo",
            operation="run.borrow",
            fix=fix,
        )
        raise SettingInvalidError(
            message,
            operation="run.borrow",
            fix=fix,
            details={"key": "run.borrow", "layer": "run", "reason": "missing targetId"},
        )
    ctx_id = info.get("browserContextId")
    return _TargetInfo(
        target_id=cast("str", info["targetId"]),
        browser_context_id=ctx_id if isinstance(ctx_id, str) and ctx_id else None,
        raw=dict(info),
    )


async def _detach_quietly(session: _RuntimeCdpSession) -> None:
    with contextlib.suppress(Exception):
        await session.detach()


@dataclass(frozen=True)
class _OpenedCdp:
    mode: Literal["browser", "page-only"]
    session: _RuntimeCdpSession
    target_info: _TargetInfo | None
    page_events: _EventSource | None
    browser_events: _EventSource | None


async def _open_cdp_for_target(parsed: _ParsedTarget) -> _OpenedCdp:
    if parsed.kind == "playwright-page":
        open_fn = _get_optional_attr(parsed.context, "new_cdp_session", "newCDPSession")
        assert callable(open_fn)
        page_session = _as_runtime_cdp_session(
            await _await_if_needed(open_fn(parsed.raw))
        )
        try:
            target_info = await _read_target_info(page_session)
        except BaseException:
            await _detach_quietly(page_session)
            raise
        browser_session = await _try_open_browser_cdp_session(parsed.browser)
        if browser_session is not None:
            await _detach_quietly(page_session)
            return _OpenedCdp(
                mode="browser",
                session=browser_session,
                target_info=target_info,
                page_events=_EventSource(parsed.raw),
                browser_events=(
                    _EventSource(parsed.browser) if parsed.browser is not None else None
                ),
            )
        return _OpenedCdp(
            mode="page-only",
            session=page_session,
            target_info=target_info,
            page_events=_EventSource(parsed.raw),
            browser_events=(
                _EventSource(parsed.browser) if parsed.browser is not None else None
            ),
        )

    if parsed.kind == "puppeteer-page":
        open_fn = _get_optional_attr(
            parsed.raw, "create_cdp_session", "createCDPSession"
        )
        assert callable(open_fn)
        page_session = _as_runtime_cdp_session(await _await_if_needed(open_fn()))
        try:
            target_info = await _read_target_info(page_session)
        except BaseException:
            await _detach_quietly(page_session)
            raise
        browser_session = await _try_open_browser_cdp_session(parsed.browser)
        if browser_session is not None:
            await _detach_quietly(page_session)
            return _OpenedCdp(
                mode="browser",
                session=browser_session,
                target_info=target_info,
                page_events=_EventSource(parsed.raw),
                browser_events=(
                    _EventSource(parsed.browser) if parsed.browser is not None else None
                ),
            )
        return _OpenedCdp(
            mode="page-only",
            session=page_session,
            target_info=target_info,
            page_events=_EventSource(parsed.raw),
            browser_events=(
                _EventSource(parsed.browser) if parsed.browser is not None else None
            ),
        )

    if parsed.kind == "playwright-browser":
        open_fn = _get_optional_attr(
            parsed.raw, "new_browser_cdp_session", "newBrowserCDPSession"
        )
        assert callable(open_fn)
        browser_session = _as_runtime_cdp_session(await _await_if_needed(open_fn()))
        return _OpenedCdp(
            mode="browser",
            session=browser_session,
            target_info=None,
            page_events=None,
            browser_events=_EventSource(parsed.raw),
        )

    # puppeteer-browser
    open_fn = _get_optional_attr(
        parsed.target, "create_cdp_session", "createCDPSession"
    )
    assert callable(open_fn)
    browser_session = _as_runtime_cdp_session(await _await_if_needed(open_fn()))
    return _OpenedCdp(
        mode="browser",
        session=browser_session,
        target_info=None,
        page_events=None,
        browser_events=_EventSource(parsed.raw),
    )


def _cdp_error_object(error: BaseException) -> dict[str, Any]:
    return {"code": -32000, "message": str(error) or type(error).__name__}


def _attach_session_id(message: str, session_id: str) -> str:
    try:
        parsed = json.loads(message)
    except ValueError:
        return message
    if isinstance(parsed, dict) and "sessionId" not in parsed:
        parsed["sessionId"] = session_id
        return json.dumps(parsed)
    return message


class ActiveBorrow:
    """An active `run.borrow()` relay managed by `AsyncRun`."""

    def __init__(
        self,
        *,
        session_id: str,
        page_id: str | None,
        browser_context_id: str,
        end_fn: Callable[[], Awaitable[None]],
        on_ended_fn: Callable[[Callable[[], None]], None],
    ) -> None:
        """Stores the engine-assigned identifiers and lifecycle callbacks."""
        self.session_id = session_id
        self.page_id = page_id
        self.browser_context_id = browser_context_id
        self._end_fn = end_fn
        self._on_ended_fn = on_ended_fn

    async def end(self) -> None:
        """Ends the borrow cleanly without closing the caller's page or browser."""
        await self._end_fn()

    def on_ended(self, listener: Callable[[], None]) -> None:
        """Registers a callback run when the relay ends (e.g. crawler closed page)."""
        self._on_ended_fn(listener)


class BorrowStreams(Streams, Protocol):
    """Connection surface required by `start_borrow`, adding `before_write`."""

    async def stream(
        self,
        method: str,
        params: Mapping[str, object],
        notified: Callable[[str, object], None] | None,
        *,
        sent: Callable[[int], None] | None = None,
        resume: ResumableStream | None = None,
        before_write: Callable[[int], bool] | None = None,
    ) -> object:
        """Sends `method`, checking `before_write` atomically before writing."""
        ...


async def start_borrow(
    connection: BorrowStreams,
    run_id: str,
    target: AsyncBorrowablePage | AsyncBorrowableBrowser,
) -> ActiveBorrow:
    """Starts a credit-controlled bidirectional `run.borrow` relay over `connection`.

    Resolves once the engine announces `$/borrow_ready`. Raises the engine's
    error (such as `borrow_requires_cdp` or `browser_borrowed`) if setup fails.
    """
    parsed = _parse_target(target)

    # Non-Chromium Playwright browsers (Firefox, WebKit) expose no CDP: send
    # `run.borrow` with `browser` so the engine returns its canonical
    # `borrow_requires_cdp` error (ADRs 0056 and 0089).
    if not _is_chromium_family(parsed.browser_name):
        await connection.stream(
            "run.borrow",
            {"run_id": run_id, "browser": parsed.browser_name},
            None,
        )
        fix = (
            "Borrow a Chromium-family browser (Chrome, Edge, Brave, or"
            " Playwright Chromium), or use `cdp_url`."
        )
        message = runtime_message(
            f"`run.borrow()` requires a Chromium-family browser speaking CDP;"
            f" `{parsed.browser_name}` exposes no CDP.",
            operation="run.borrow",
            fix=fix,
        )
        raise BorrowRequiresCDPError(
            message,
            operation="run.borrow",
            fix=fix,
            details={"browser": parsed.browser_name, "fix": fix},
        )

    try:
        opened = await _open_cdp_for_target(parsed)
    except Exception as error:
        if _looks_like_non_chromium_cdp_error(error):
            await connection.stream(
                "run.borrow",
                {"run_id": run_id, "browser": "non-chromium"},
                None,
            )
        raise

    wire_params: dict[str, object] = {
        "run_id": run_id,
        "browser": parsed.browser_name,
    }
    if opened.target_info is not None:
        if opened.target_info.target_id:
            wire_params["target_id"] = opened.target_info.target_id
        if opened.target_info.browser_context_id is not None:
            wire_params["browser_context_id"] = opened.target_info.browser_context_id

    spawn = spawner()

    frame_send, frame_recv = anyio.create_memory_object_stream[
        tuple[Literal["frame", "end"], str]
    ](math.inf)
    cmd_send, cmd_recv = anyio.create_memory_object_stream[str](math.inf)
    credit_send, credit_recv = anyio.create_memory_object_stream[int](math.inf)

    sent_event = anyio.Event()
    ready_event = anyio.Event()
    cancel_requested = anyio.Event()
    done_event = anyio.Event()

    call_id_box: list[int | None] = [None]
    ready_info: list[tuple[str, str | None, str]] = []
    setup_error: list[BaseException] = []
    relay_ended = False
    end_queued = False
    committed = False
    end_listeners: list[Callable[[], None]] = []
    unsubscribes: list[Callable[[], None]] = []
    attached_targets: dict[str, str] = {}
    parent_sessions: dict[str, str] = {}
    synthetic_nested_ids: set[int] = set()
    next_nested_id = 1_000_000_000
    borrowed_page_session_id: str | None = None
    borrowed_page_session_confirmed = False
    driver_started = anyio.Event()
    stream_scope_box: list[anyio.CancelScope | None] = [None]

    def _before_write(call_id: int) -> bool:
        nonlocal committed
        if committed:
            return True
        scope = stream_scope_box[0]
        if (
            cancel_requested.is_set()
            or end_queued
            or (scope is not None and scope.cancel_called)
        ):
            return False
        committed = True
        call_id_box[0] = call_id
        return True

    def _enqueue_frame(frame: str) -> None:
        if relay_ended or end_queued:
            return
        with contextlib.suppress(anyio.BrokenResourceError, anyio.ClosedResourceError):
            frame_send.send_nowait(("frame", frame))

    def _enqueue_end() -> None:
        nonlocal end_queued
        if relay_ended or end_queued:
            return
        end_queued = True
        if not committed:
            scope = stream_scope_box[0]
            if scope is not None:
                scope.cancel()
            return
        with contextlib.suppress(anyio.BrokenResourceError, anyio.ClosedResourceError):
            frame_send.send_nowait(("end", ""))

    async def _send_nested_command(target_session_id: str, payload: str) -> None:
        nonlocal next_nested_id
        parent = parent_sessions.get(target_session_id)
        if parent is not None:
            wrapper_id = next_nested_id
            next_nested_id += 1
            synthetic_nested_ids.add(wrapper_id)
            wrapped = json.dumps(
                {
                    "id": wrapper_id,
                    "method": "Target.sendMessageToTarget",
                    "params": {"sessionId": target_session_id, "message": payload},
                }
            )
            await _send_nested_command(parent, wrapped)
            return
        await opened.session.send(
            "Target.sendMessageToTarget",
            {"sessionId": target_session_id, "message": payload},
        )

    async def _handle_browser_command(
        cdp_id: object,
        method: str,
        params: dict[str, Any] | None,
        session_id: str | None,
    ) -> None:
        nonlocal borrowed_page_session_confirmed, borrowed_page_session_id
        if session_id is not None:
            rewritten = (
                {**params, "flatten": False}
                if method in {"Target.attachToTarget", "Target.setAutoAttach"}
                and params is not None
                else params
            )
            inner_obj: dict[str, Any] = {
                "method": method,
                "params": rewritten if rewritten is not None else {},
            }
            if cdp_id is not None:
                inner_obj["id"] = cdp_id
            try:
                await _send_nested_command(session_id, json.dumps(inner_obj))
            except Exception as error:
                if cdp_id is not None:
                    _enqueue_frame(
                        json.dumps(
                            {
                                "id": cdp_id,
                                "sessionId": session_id,
                                "error": _cdp_error_object(error),
                            }
                        )
                    )
            return

        if method == "Target.setAutoAttach":
            # Chromium refuses `flatten: False` at browser-level `Target.setAutoAttach`,
            # while `flatten: True` creates flat sessions unreachable via
            # `Target.sendMessageToTarget`.
            if cdp_id is not None:
                _enqueue_frame(json.dumps({"id": cdp_id, "result": {}}))
            return

        effective_params = (
            {**params, "flatten": False}
            if method == "Target.attachToTarget" and params is not None
            else params
        )
        try:
            result = await opened.session.send(method, effective_params)
            result_members = object_members(result)
            if (
                method == "Target.attachToTarget"
                and result_members is not None
                and isinstance(result_members.get("sessionId"), str)
                and params is not None
                and isinstance(params.get("targetId"), str)
            ):
                sid = cast("str", result_members["sessionId"])
                tid = cast("str", params["targetId"])
                attached_targets[sid] = tid
                if (
                    not borrowed_page_session_confirmed
                    and opened.target_info is not None
                    and tid == opened.target_info.target_id
                ):
                    borrowed_page_session_id = sid
                    borrowed_page_session_confirmed = True
            if cdp_id is not None:
                _enqueue_frame(
                    json.dumps(
                        {"id": cdp_id, "result": result if result is not None else {}}
                    )
                )
        except Exception as error:
            if cdp_id is not None:
                _enqueue_frame(
                    json.dumps({"id": cdp_id, "error": _cdp_error_object(error)})
                )

    async def _handle_page_only_command(
        cdp_id: object,
        method: str,
        params: dict[str, Any] | None,
        session_id: str | None,
    ) -> None:
        nonlocal borrowed_page_session_confirmed, borrowed_page_session_id
        fallback_ctx = (
            opened.target_info.browser_context_id
            if opened.target_info is not None
            and opened.target_info.browser_context_id is not None
            else "borrowed-context"
        )
        if session_id is None:
            try:
                result: object
                if method == "Browser.getVersion":
                    try:
                        result = await opened.session.send("Browser.getVersion", None)
                    except Exception:
                        result = {
                            "protocolVersion": "1.3",
                            "product": "Chrome/0.0.0.0",
                            "revision": "@borrowed",
                            "userAgent": "",
                            "jsVersion": "",
                        }
                elif method == "Target.getBrowserContexts":
                    result = {
                        "browserContextIds": [],
                        "defaultBrowserContextId": fallback_ctx,
                    }
                elif method == "Target.getTargetInfo":
                    try:
                        result = await opened.session.send("Target.getTargetInfo", None)
                    except Exception:
                        result = {
                            "targetInfo": (
                                opened.target_info.raw
                                if opened.target_info is not None
                                else {}
                            )
                        }
                elif method in {"Target.setAutoAttach", "Target.detachFromTarget"}:
                    result = {}
                elif method == "Target.attachToTarget":
                    borrowed_page_session_id = _PAGE_ONLY_SESSION_ID
                    borrowed_page_session_confirmed = True
                    result = {"sessionId": _PAGE_ONLY_SESSION_ID}
                else:
                    result = await opened.session.send(method, params)
                if cdp_id is not None:
                    _enqueue_frame(
                        json.dumps(
                            {
                                "id": cdp_id,
                                "result": result if result is not None else {},
                            }
                        )
                    )
            except Exception as error:
                if cdp_id is not None:
                    _enqueue_frame(
                        json.dumps({"id": cdp_id, "error": _cdp_error_object(error)})
                    )
            return

        try:
            result = await opened.session.send(method, params)
            if cdp_id is not None:
                _enqueue_frame(
                    json.dumps(
                        {
                            "id": cdp_id,
                            "sessionId": session_id,
                            "result": result if result is not None else {},
                        }
                    )
                )
        except Exception as error:
            if cdp_id is not None:
                _enqueue_frame(
                    json.dumps(
                        {
                            "id": cdp_id,
                            "sessionId": session_id,
                            "error": _cdp_error_object(error),
                        }
                    )
                )

    def _register_cdp_listeners() -> None:
        if opened.mode == "browser":

            def _forward_target_message(sid: str, message: str) -> None:
                with contextlib.suppress(ValueError):
                    parsed_msg = object_members(json.loads(message))
                    if parsed_msg is not None:
                        response_id = parsed_msg.get("id")
                        if (
                            isinstance(response_id, int)
                            and not isinstance(response_id, bool)
                            and parsed_msg.get("method") is None
                            and response_id in synthetic_nested_ids
                        ):
                            synthetic_nested_ids.discard(response_id)
                            return
                        inner_method = parsed_msg.get("method")
                        inner_params = object_members(parsed_msg.get("params"))
                        if (
                            inner_method == "Target.attachedToTarget"
                            and inner_params is not None
                            and isinstance(inner_params.get("sessionId"), str)
                        ):
                            parent_sessions[cast("str", inner_params["sessionId"])] = (
                                sid
                            )
                        elif (
                            inner_method == "Target.detachedFromTarget"
                            and inner_params is not None
                            and isinstance(inner_params.get("sessionId"), str)
                        ):
                            parent_sessions.pop(
                                cast("str", inner_params["sessionId"]), None
                            )
                        elif (
                            inner_method == "Target.receivedMessageFromTarget"
                            and inner_params is not None
                            and isinstance(inner_params.get("sessionId"), str)
                            and isinstance(inner_params.get("message"), str)
                        ):
                            _forward_target_message(
                                cast("str", inner_params["sessionId"]),
                                cast("str", inner_params["message"]),
                            )
                            return
                _enqueue_frame(_attach_session_id(message, sid))

            def _on_target_message(payload: object = None) -> None:
                members = object_members(payload)
                if members is None:
                    return
                sid = members.get("sessionId")
                message = members.get("message")
                if not isinstance(sid, str) or not isinstance(message, str):
                    return
                _forward_target_message(sid, message)

            unsubscribes.append(
                opened.session.events.on(
                    "Target.receivedMessageFromTarget", _on_target_message
                )
            )

            for event_name in _BROWSER_TARGET_EVENTS:

                def _make_target_listener(
                    name: str,
                ) -> Callable[[object], None]:
                    def _listener(payload: object = None) -> None:
                        nonlocal borrowed_page_session_id
                        _enqueue_frame(
                            json.dumps(
                                {
                                    "method": name,
                                    "params": payload if payload is not None else {},
                                }
                            )
                        )
                        members = object_members(payload)
                        if members is None:
                            return
                        if name == "Target.attachedToTarget":
                            sid = members.get("sessionId")
                            info = object_members(members.get("targetInfo"))
                            tid = info.get("targetId") if info is not None else None
                            if isinstance(sid, str) and isinstance(tid, str):
                                attached_targets[sid] = tid
                                if (
                                    not borrowed_page_session_confirmed
                                    and borrowed_page_session_id is None
                                    and opened.target_info is not None
                                    and tid == opened.target_info.target_id
                                ):
                                    borrowed_page_session_id = sid
                        elif name == "Target.detachedFromTarget":
                            sid_raw = members.get("sessionId")
                            sid = sid_raw if isinstance(sid_raw, str) else None
                            tid_raw = members.get("targetId")
                            tid = tid_raw if isinstance(tid_raw, str) else None
                            if sid is not None:
                                attached_targets.pop(sid, None)
                                parent_sessions.pop(sid, None)
                            if (
                                not borrowed_page_session_confirmed
                                and sid is not None
                                and sid == borrowed_page_session_id
                            ):
                                borrowed_page_session_id = None
                            detached_borrowed = opened.target_info is not None and (
                                borrowed_page_session_confirmed
                                and sid == borrowed_page_session_id
                                if sid is not None
                                else (
                                    tid is not None
                                    and tid == opened.target_info.target_id
                                )
                            )
                            if detached_borrowed:
                                borrowed_page_session_id = None
                                _enqueue_end()

                    return _listener

                unsubscribes.append(
                    opened.session.events.on(
                        event_name, _make_target_listener(event_name)
                    )
                )
        else:
            for event_name in _PAGE_FALLBACK_EVENTS:

                def _make_page_listener(
                    name: str,
                ) -> Callable[[object], None]:
                    def _listener(payload: object = None) -> None:
                        _enqueue_frame(
                            json.dumps(
                                {
                                    "method": name,
                                    "sessionId": _PAGE_ONLY_SESSION_ID,
                                    "params": payload if payload is not None else {},
                                }
                            )
                        )

                    return _listener

                unsubscribes.append(
                    opened.session.events.on(
                        event_name, _make_page_listener(event_name)
                    )
                )

        if opened.page_events is not None:

            def _on_page_close(*_args: object) -> None:
                nonlocal borrowed_page_session_id
                if (
                    borrowed_page_session_id is not None
                    and opened.target_info is not None
                ):
                    sid = borrowed_page_session_id
                    borrowed_page_session_id = None
                    _enqueue_frame(
                        json.dumps(
                            {
                                "method": "Target.detachedFromTarget",
                                "params": {
                                    "sessionId": sid,
                                    "targetId": opened.target_info.target_id,
                                },
                            }
                        )
                    )
                _enqueue_end()

            unsubscribes.append(opened.page_events.on("close", _on_page_close))

        if opened.browser_events is not None:

            def _on_browser_disconnected(*_args: object) -> None:
                _enqueue_end()

            unsubscribes.append(
                opened.browser_events.on("disconnected", _on_browser_disconnected)
            )

    def _on_sent(call_id: int) -> None:
        call_id_box[0] = call_id
        sent_event.set()

    def _on_notified(note_method: str, note_params: object) -> None:
        members = object_members(note_params)
        if members is None:
            return
        if note_method == "$/credit":
            granted = members.get("credits")
            if (
                isinstance(granted, int)
                and not isinstance(granted, bool)
                and granted > 0
            ):
                with contextlib.suppress(
                    anyio.BrokenResourceError, anyio.ClosedResourceError
                ):
                    credit_send.send_nowait(granted)
            return
        if note_method == "$/borrow_command":
            frame = members.get("frame")
            if isinstance(frame, str):
                with contextlib.suppress(
                    anyio.BrokenResourceError, anyio.ClosedResourceError
                ):
                    cmd_send.send_nowait(frame)
            return
        if note_method == "$/borrow_ready":
            sid = members.get("session_id")
            pid = members.get("page_id")
            ctx = members.get("browser_context_id")
            if isinstance(sid, str) and isinstance(ctx, str):
                ready_info.append((sid, pid if isinstance(pid, str) else None, ctx))
                ready_event.set()

    async def _grant_one() -> None:
        call_id = call_id_box[0]
        if call_id is None or relay_ended:
            return
        with contextlib.suppress(Exception):
            await connection.notify("$/credit", {"id": call_id, "credits": 1})

    async def _handle_and_regrant(raw_frame: str) -> None:
        try:
            parsed_frame = object_members(json.loads(raw_frame))
        except ValueError:
            await _grant_one()
            return
        if parsed_frame is None or not isinstance(parsed_frame.get("method"), str):
            await _grant_one()
            return
        cdp_id = parsed_frame.get("id")
        method = cast("str", parsed_frame["method"])
        raw_params = parsed_frame.get("params")
        params = (
            cast("dict[str, Any]", raw_params) if isinstance(raw_params, dict) else None
        )
        raw_sid = parsed_frame.get("sessionId")
        session_id = raw_sid if isinstance(raw_sid, str) else None
        try:
            if opened.mode == "browser":
                await _handle_browser_command(cdp_id, method, params, session_id)
            else:
                await _handle_page_only_command(cdp_id, method, params, session_id)
        finally:
            await _grant_one()

    async def _frame_pump() -> None:
        await sent_event.wait()
        if cancel_requested.is_set() or relay_ended:
            return
        call_id = call_id_box[0]
        if call_id is None:
            return
        await connection.notify(
            "$/credit", {"id": call_id, "credits": _INITIAL_COMMAND_CREDITS}
        )
        engine_credits = 0
        async with frame_recv:
            async for kind, payload in frame_recv:
                while engine_credits <= 0:
                    engine_credits += await credit_recv.receive()
                engine_credits -= 1
                if kind == "end":
                    await connection.notify(
                        "$/borrow_frame", {"id": call_id, "end": True}
                    )
                else:
                    await connection.notify(
                        "$/borrow_frame", {"id": call_id, "frame": payload}
                    )

    async def _command_pump(tg: anyio.abc.TaskGroup) -> None:
        await sent_event.wait()
        async with cmd_recv:
            async for raw_frame in cmd_recv:
                tg.start_soon(_handle_and_regrant, raw_frame)

    async def _cancel_pump() -> None:
        await cancel_requested.wait()
        if not committed:
            # Request has not crossed the wire-commit gate yet: cancel the
            # `connection.stream()` scope directly so `_rpc.Channel.stream`
            # unqueues it unsent instead of waiting forever on `sent_event`.
            scope = stream_scope_box[0]
            if scope is not None:
                scope.cancel()
            return
        await sent_event.wait()
        call_id = call_id_box[0]
        if call_id is not None and not relay_ended:
            with contextlib.suppress(Exception):
                await connection.notify("$/cancel", {"id": call_id})

    async def _driver() -> None:
        nonlocal relay_ended
        _register_cdp_listeners()
        driver_started.set()
        try:
            async with anyio.create_task_group() as tg:
                tg.start_soon(_frame_pump)
                tg.start_soon(_command_pump, tg)
                tg.start_soon(_cancel_pump)
                try:
                    with anyio.CancelScope() as stream_scope:
                        stream_scope_box[0] = stream_scope
                        if (cancel_requested.is_set() or end_queued) and not committed:
                            stream_scope.cancel()
                        await connection.stream(
                            "run.borrow",
                            wire_params,
                            _on_notified,
                            sent=_on_sent,
                            before_write=_before_write,
                        )
                except BaseException as error:
                    if not ready_event.is_set():
                        if not (
                            end_queued
                            and not cancel_requested.is_set()
                            and isinstance(error, CallCancelledError)
                        ):
                            setup_error.append(error)
                            ready_event.set()
                    else:
                        _logger.debug("run.borrow stream ended with error: %s", error)
                finally:
                    stream_scope_box[0] = None
                    if not ready_event.is_set():
                        fix = (
                            "Borrow an open page or browser and keep it open"
                            " until `run.borrow()` resolves."
                        )
                        setup_error.append(
                            ClosedError(
                                runtime_message(
                                    "the borrowed page or browser closed before"
                                    " the borrow attached",
                                    operation="run.borrow",
                                    fix=fix,
                                ),
                                operation="run.borrow",
                                fix=fix,
                            )
                        )
                        ready_event.set()
                    tg.cancel_scope.cancel()
        except BaseException as error:
            if not ready_event.is_set():
                setup_error.append(error)
                ready_event.set()
        finally:
            with anyio.CancelScope(shield=True):
                relay_ended = True
                for undo in unsubscribes:
                    undo()
                unsubscribes.clear()
                frame_send.close()
                frame_recv.close()
                cmd_send.close()
                cmd_recv.close()
                credit_send.close()
                credit_recv.close()
                await _detach_quietly(opened.session)
                for listener in tuple(end_listeners):
                    with contextlib.suppress(Exception):
                        listener()
                end_listeners.clear()
                done_event.set()

    spawn(_driver)

    try:
        await ready_event.wait()
    except BaseException:
        cancel_requested.set()
        with anyio.CancelScope(shield=True):
            await driver_started.wait()
            if not committed:
                scope = stream_scope_box[0]
                if scope is not None:
                    scope.cancel()
            await done_event.wait()
        raise

    if setup_error:
        with anyio.CancelScope(shield=True):
            await done_event.wait()
        raise setup_error[0]

    session_id, page_id, browser_context_id = ready_info[0]

    async def _end() -> None:
        if done_event.is_set():
            return
        cancel_requested.set()
        await done_event.wait()

    def _on_ended(listener: Callable[[], None]) -> None:
        if relay_ended:
            listener()
            return
        end_listeners.append(listener)

    return ActiveBorrow(
        session_id=session_id,
        page_id=page_id,
        browser_context_id=browser_context_id,
        end_fn=_end,
        on_ended_fn=_on_ended,
    )

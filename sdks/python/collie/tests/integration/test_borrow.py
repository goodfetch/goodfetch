"""Borrowing the program's own Playwright or Puppeteer page or browser (`run.borrow()`).

Real Attached `goodfetch-collie` engine + real Chrome for Testing (ADRs 0056,
0078, 0089, and 0114; ticket #1329), on both asyncio and Trio, plus sync
`Collie`'s `CapabilityUnavailableError` check (#1331):
- borrows a real Chrome Playwright-shaped page and Puppeteer-shaped page into
  Collie `AsyncPage`s, runs Collie operations (`formats`, `evaluate`, `locator`,
  `read`, `content`), refuses typed Secrets (`secret_input_refused`) and
  `save_identity` (`session_not_savable`), and ends cleanly on `async with`
  without closing the browser or tab;
- two browser contexts borrowed in one Run become two distinct `AsyncSession`s,
  two pages in one context share one `AsyncSession`, `run.borrow(browser)`
  returns an `AsyncSession`, and `AsyncCollie.close()` ends every borrow
  without closing the browser or tabs;
- closing a tab on the crawler's side makes the Collie `AsyncPage` report
  `ClosedError`;
- a second Run borrowing the same browser raises `BrowserBorrowedError`, and
  a Firefox or WebKit page raises `BorrowRequiresCDPError`.

TypeScript's `borrow.test.ts` is its twin.
"""

from __future__ import annotations

import contextlib
import http.server
import json
import logging
import shutil
import subprocess
import tempfile
import threading
from pathlib import Path
from typing import TYPE_CHECKING, Any, cast
from urllib.parse import quote, urlparse

import anyio
import anyio.to_thread
import pytest
from goodfetch_collie import (
    AsyncBorrowablePage,
    AsyncCollie,
    BorrowRequiresCDPError,
    BrowserBorrowedError,
    CapabilityUnavailableError,
    ClosedError,
    Collie,
    SecretInputRefusedError,
    SessionNotSavableError,
    secret,
)
from goodfetch_collie_client._framing import object_members
from goodfetch_collie_client.generated.models import FormatsRequest, PageField
from websockets.client import ClientProtocol
from websockets.frames import Frame, Opcode
from websockets.protocol import State
from websockets.uri import parse_uri

if TYPE_CHECKING:
    from collections.abc import Callable, Mapping

    from goodfetch_test_support import ClientCaseRecord, TestEnv

_UNLOGGED = logging.Logger("goodfetch-test-cdp")
_UNLOGGED.disabled = True

BORROW_HTML = (
    "<!doctype html>"
    "<html><head><title>Borrowed Crawler Page</title></head>"
    "<body><main><h1>Borrowed Form</h1>"
    '<input id="name" type="text" />'
    '<input id="password" type="password" />'
    '<button id="submit" type="button" '
    "onclick=\"document.getElementById('status').textContent = "
    "'saved:' + document.getElementById('name').value\">Save</button>"
    '<p id="status">idle</p>'
    "</main></body></html>"
)

BORROW_DATA_URL = f"data:text/html,{quote(BORROW_HTML)}"


@pytest.fixture
def with_browser() -> bool:
    """Lays out the pinned Chrome for Testing build inside the test home."""
    return True


def _find_chrome_executable(home: Path) -> Path:
    browsers_dir = home / "browsers"
    linked = browsers_dir / "installed-browser"
    if linked.is_file():
        return linked
    for candidate_name in ("chrome", "chrome.exe", "Google Chrome for Testing"):
        for match in browsers_dir.rglob(candidate_name):
            if match.is_file():
                return match
    msg = f"no Chrome executable found under {browsers_dir}"
    raise RuntimeError(msg)


class _DebuggedChrome:
    """Real headless Chrome for Testing process listening on a loopback CDP port."""

    def __init__(
        self, proc: subprocess.Popen[bytes], user_data_dir: Path, ws_url: str
    ) -> None:
        self._proc = proc
        self._user_data_dir = user_data_dir
        self.ws_url = ws_url

    @classmethod
    async def launch(cls, executable: Path) -> _DebuggedChrome:
        user_data_dir = Path(tempfile.mkdtemp(prefix="gf-py-borrow-"))

        def _spawn() -> subprocess.Popen[bytes]:
            return subprocess.Popen(
                [
                    str(executable),
                    "--headless=new",
                    "--no-sandbox",
                    "--disable-gpu",
                    "--no-first-run",
                    "--no-default-browser-check",
                    "--remote-debugging-port=0",
                    f"--user-data-dir={user_data_dir}",
                    "about:blank",
                ],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )

        proc = await anyio.to_thread.run_sync(_spawn)
        port_file = user_data_dir / "DevToolsActivePort"
        ws_url: str | None = None
        for _ in range(300):
            if port_file.is_file():
                lines = port_file.read_text(encoding="utf-8").strip().splitlines()
                if len(lines) >= 2 and lines[0] and lines[1]:
                    ws_url = f"ws://127.0.0.1:{lines[0]}{lines[1]}"
                    break
            await anyio.sleep(0.05)
        if ws_url is None:
            proc.kill()
            proc.wait(timeout=5)
            shutil.rmtree(user_data_dir, ignore_errors=True)
            msg = "Chrome did not write DevToolsActivePort within 15s"
            raise RuntimeError(msg)
        return cls(proc, user_data_dir, ws_url)

    async def close(self) -> None:
        if self._proc.poll() is None:
            self._proc.terminate()
            try:
                await anyio.to_thread.run_sync(self._proc.wait, 5)
            except subprocess.TimeoutExpired:
                self._proc.kill()
                await anyio.to_thread.run_sync(self._proc.wait, 5)
        shutil.rmtree(self._user_data_dir, ignore_errors=True)


class _RealCdpSession:
    """AnyIO + websockets Sans-I/O CDP WebSocket client working on asyncio AND Trio."""

    def __init__(
        self,
        stream: anyio.abc.ByteStream,
        protocol: ClientProtocol,
    ) -> None:
        self._stream = stream
        self._protocol = protocol
        self._next_id = 1
        self._pending: dict[int, tuple[anyio.Event, list[object], list[Exception]]] = {}
        self._listeners: dict[str, list[Callable[..., Any]]] = {}
        self._send_lock = anyio.Lock()
        self._closed = False
        self._reader_scope: anyio.CancelScope | None = None

    @classmethod
    async def connect(cls, ws_url: str, tg: anyio.abc.TaskGroup) -> _RealCdpSession:
        parsed = urlparse(ws_url)
        host = parsed.hostname or "127.0.0.1"
        port = parsed.port or 80
        stream = await anyio.connect_tcp(host, port)
        protocol = ClientProtocol(
            parse_uri(ws_url),
            max_size=16 * 1024 * 1024,
            logger=_UNLOGGED,
        )
        protocol.send_request(protocol.connect())
        for chunk in protocol.data_to_send():
            if chunk:
                await stream.send(chunk)
        while protocol.state is State.CONNECTING and protocol.handshake_exc is None:
            data = await stream.receive()
            protocol.receive_data(data)
        if protocol.handshake_exc is not None or protocol.state is not State.OPEN:
            await stream.aclose()
            msg = f"WebSocket handshake failed for {ws_url}"
            raise RuntimeError(msg)
        session = cls(stream, protocol)
        # Drain any trailing frames buffered during handshake.
        session._process_events()
        tg.start_soon(session._read_loop)
        return session

    def _process_events(self) -> None:
        buf = bytearray()
        for event in self._protocol.events_received():
            if not isinstance(event, Frame):
                continue
            if event.opcode in {Opcode.TEXT, Opcode.CONT}:
                buf.extend(event.data)
                if event.fin:
                    text = buf.decode("utf-8", "replace")
                    buf.clear()
                    self._handle_message(text)

    def _handle_message(self, text: str) -> None:
        try:
            msg = object_members(json.loads(text))
        except ValueError:
            return
        if msg is None:
            return
        msg_id = msg.get("id")
        if isinstance(msg_id, int):
            waiter = self._pending.pop(msg_id, None)
            if waiter is not None:
                ev, res_box, err_box = waiter
                err_obj = object_members(msg.get("error"))
                if err_obj is not None:
                    err_box.append(
                        RuntimeError(str(err_obj.get("message", "CDP error")))
                    )
                else:
                    res_box.append(msg.get("result", {}))
                ev.set()
            return
        method = msg.get("method")
        if isinstance(method, str):
            params = msg.get("params", {})
            for listener in tuple(self._listeners.get(method, ())):
                listener(params)

    async def _read_loop(self) -> None:
        buf = bytearray()
        with anyio.CancelScope() as scope:
            self._reader_scope = scope
            try:
                while not self._closed:
                    try:
                        data = await self._stream.receive()
                    except (anyio.EndOfStream, anyio.ClosedResourceError, OSError):
                        break
                    self._protocol.receive_data(data)
                    for event in self._protocol.events_received():
                        if not isinstance(event, Frame):
                            continue
                        if event.opcode is Opcode.PING:
                            self._protocol.send_pong(event.data)
                            await self._flush()
                        elif event.opcode is Opcode.CLOSE:
                            self._closed = True
                            break
                        elif event.opcode in {Opcode.TEXT, Opcode.CONT}:
                            buf.extend(event.data)
                            if event.fin:
                                text = buf.decode("utf-8", "replace")
                                buf.clear()
                                self._handle_message(text)
            finally:
                for ev, _res, err_box in list(self._pending.values()):
                    err_box.append(RuntimeError("CDP session closed"))
                    ev.set()
                self._pending.clear()

    async def _flush(self) -> None:
        chunks = [c for c in self._protocol.data_to_send() if c]
        if chunks:
            async with self._send_lock:
                for chunk in chunks:
                    await self._stream.send(chunk)

    async def send(self, method: str, params: dict[str, Any] | None = None) -> object:
        msg_id = self._next_id
        self._next_id += 1
        ev = anyio.Event()
        res_box: list[object] = []
        err_box: list[Exception] = []
        self._pending[msg_id] = (ev, res_box, err_box)
        payload = json.dumps({"id": msg_id, "method": method, "params": params or {}})
        async with self._send_lock:
            self._protocol.send_text(payload.encode("utf-8"))
            for chunk in self._protocol.data_to_send():
                if chunk:
                    await self._stream.send(chunk)
        await ev.wait()
        if err_box:
            raise err_box[0]
        return res_box[0] if res_box else {}

    def on(self, event: str, listener: Callable[..., Any]) -> None:
        self._listeners.setdefault(event, []).append(listener)

    def remove_listener(self, event: str, listener: Callable[..., Any]) -> None:
        bucket = self._listeners.get(event)
        if bucket is not None and listener in bucket:
            bucket.remove(listener)

    async def detach(self) -> None:
        if self._closed:
            return
        self._closed = True
        if self._reader_scope is not None:
            self._reader_scope.cancel()
        with contextlib.suppress(Exception):
            await self._stream.aclose()


class _RealPwBrowserType:
    def __init__(self, name: str) -> None:
        self._name = name

    @property
    def name(self) -> str:
        return self._name


class _RealPwBrowser:
    """Real Chrome wrapped in Playwright Python's async Browser shape."""

    def __init__(
        self, ws_url: str, tg: anyio.abc.TaskGroup, control: _RealCdpSession
    ) -> None:
        self.ws_url = ws_url
        self.tg = tg
        self.control = control
        self._browser_type = _RealPwBrowserType("chromium")

    @property
    def browser_type(self) -> _RealPwBrowserType:
        return self._browser_type

    async def new_browser_cdp_session(self) -> _RealCdpSession:
        return await _RealCdpSession.connect(self.ws_url, self.tg)

    async def new_context(self) -> _RealPwContext:
        res = cast(
            "dict[str, Any]",
            await self.control.send("Target.createBrowserContext"),
        )
        return _RealPwContext(self, str(res["browserContextId"]))


class _RealPwContext:
    """Real Chrome context wrapped in Playwright Python's async context shape."""

    def __init__(self, browser: _RealPwBrowser, context_id: str) -> None:
        self._browser = browser
        self._context_id = context_id

    @property
    def browser(self) -> _RealPwBrowser:
        return self._browser

    async def new_page(self, url: str = BORROW_DATA_URL) -> _RealPwPage:
        res = cast(
            "dict[str, Any]",
            await self._browser.control.send(
                "Target.createTarget",
                {"url": url, "browserContextId": self._context_id},
            ),
        )
        target_id = str(res["targetId"])
        page = _RealPwPage(self, target_id)
        await page.wait_title("Borrowed Crawler Page")
        return page

    async def new_cdp_session(self, page: object) -> _RealCdpSession:
        pw_page = cast("_RealPwPage", page)
        return await _RealCdpSession.connect(pw_page.ws_url, self._browser.tg)


class _RealPwPage:
    """Real Chrome tab wrapped in Playwright Python's async Page shape."""

    def __init__(self, context: _RealPwContext, target_id: str) -> None:
        self._context = context
        self.target_id = target_id
        self.ws_url = (
            context.browser.ws_url.split("/devtools/browser/")[0]
            + f"/devtools/page/{target_id}"
        )
        self._close_listeners: list[Callable[[], Any]] = []

    @property
    def context(self) -> _RealPwContext:
        return self._context

    def on(self, event: str, listener: Callable[..., Any]) -> None:
        if event == "close":
            self._close_listeners.append(listener)

    def remove_listener(self, event: str, listener: Callable[..., Any]) -> None:
        if event == "close" and listener in self._close_listeners:
            self._close_listeners.remove(listener)

    async def wait_title(self, expected: str) -> None:
        session = await _RealCdpSession.connect(self.ws_url, self._context.browser.tg)
        try:
            for _ in range(100):
                res = cast(
                    "dict[str, Any]",
                    await session.send(
                        "Runtime.evaluate",
                        {"expression": "document.title", "returnByValue": True},
                    ),
                )
                inner = object_members(res.get("result"))
                if inner is not None and inner.get("value") == expected:
                    return
                await anyio.sleep(0.05)
        finally:
            await session.detach()

    async def evaluate_text(self, expression: str) -> str:
        session = await _RealCdpSession.connect(self.ws_url, self._context.browser.tg)
        try:
            res = cast(
                "dict[str, Any]",
                await session.send(
                    "Runtime.evaluate",
                    {"expression": expression, "returnByValue": True},
                ),
            )
            inner = object_members(res.get("result")) or {}
            return str(inner.get("value", ""))
        finally:
            await session.detach()

    async def close(self) -> None:
        await self._context.browser.control.send(
            "Target.closeTarget", {"targetId": self.target_id}
        )
        for listener in tuple(self._close_listeners):
            listener()


class _RealPupTarget:
    def __init__(self, ws_url: str, tg: anyio.abc.TaskGroup) -> None:
        self._ws_url = ws_url
        self._tg = tg

    async def create_cdp_session(self) -> _RealCdpSession:
        return await _RealCdpSession.connect(self._ws_url, self._tg)


class _RealPupBrowser:
    """Real Chrome wrapped in Puppeteer's async Browser shape."""

    def __init__(self, ws_url: str, tg: anyio.abc.TaskGroup) -> None:
        self._target = _RealPupTarget(ws_url, tg)

    @property
    def target(self) -> _RealPupTarget:
        return self._target


class _RealPupPage:
    """Real Chrome tab wrapped in Puppeteer's async Page shape."""

    def __init__(
        self, page_ws_url: str, browser: _RealPupBrowser, tg: anyio.abc.TaskGroup
    ) -> None:
        self._page_ws_url = page_ws_url
        self._browser = browser
        self._tg = tg

    @property
    def browser(self) -> _RealPupBrowser:
        return self._browser

    async def create_cdp_session(self) -> _RealCdpSession:
        return await _RealCdpSession.connect(self._page_ws_url, self._tg)


def _non_chromium_page(browser_name: str) -> AsyncBorrowablePage:
    class _Browser:
        @property
        def browser_type(self) -> _RealPwBrowserType:
            return _RealPwBrowserType(browser_name)

        async def new_browser_cdp_session(self) -> _RealCdpSession:
            raise RuntimeError("CDP session is only available in Chromium")

    class _Ctx:
        @property
        def browser(self) -> _Browser:
            return _Browser()

        async def new_cdp_session(self, page: object) -> _RealCdpSession:
            del page
            raise RuntimeError("CDP session is only available in Chromium")

    class _Page:
        @property
        def context(self) -> _Ctx:
            return _Ctx()

    return cast("AsyncBorrowablePage", _Page())


async def _target_exists(control: _RealCdpSession, target_id: str) -> bool:
    res = cast("dict[str, Any]", await control.send("Target.getTargets"))
    infos = cast("list[dict[str, Any]]", res.get("targetInfos", []))
    return any(info.get("targetId") == target_id for info in infos)


@pytest.mark.covers(
    "story:11-148",
    "story:11-149",
    "story:11-150",
    "operation:run.borrow",
    "error:browser_borrowed",
    "error:borrow_requires_cdp",
)
@pytest.mark.client_case(id="borrowed-page-and-browser", mode="attached")
@pytest.mark.anyio
async def test_borrows_playwright_and_puppeteer_pages_and_browsers_on_attached_engine(
    env: Mapping[str, str],
    test_env: TestEnv,
    client_case: ClientCaseRecord,
) -> None:
    """Real Attached engine borrows Chrome Playwright & Puppeteer pages/browsers."""
    executable = _find_chrome_executable(test_env.home)
    chrome_pw = await _DebuggedChrome.launch(executable)
    chrome_pup = await _DebuggedChrome.launch(executable)

    try:
        async with anyio.create_task_group() as cdp_tg:
            pw_control = await _RealCdpSession.connect(chrome_pw.ws_url, cdp_tg)
            pup_control = await _RealCdpSession.connect(chrome_pup.ws_url, cdp_tg)
            try:
                pw_browser = _RealPwBrowser(chrome_pw.ws_url, cdp_tg, pw_control)
                ctx_a = await pw_browser.new_context()
                ctx_b = await pw_browser.new_context()
                pw_page_a1 = await ctx_a.new_page()
                pw_page_a2 = await ctx_a.new_page()
                pw_page_b = await ctx_b.new_page()

                collie = await AsyncCollie.connect(env=env)
                try:
                    run = await collie.start(
                        settings={
                            "secrets": {
                                "placeholders": {
                                    "demo": {
                                        "reference": "env:BORROW_TEST_SECRET",
                                        "domains": ["*"],
                                    }
                                }
                            }
                        }
                    )

                    # 1. Playwright-shaped page borrow + Collie ops + scoped exit.
                    async with await run.borrow(pw_page_a1) as collie_page:
                        await collie_page.locator("#name").fill("Goodfetch")
                        await collie_page.locator("#submit").click()
                        formatted = await collie_page.formats(
                            FormatsRequest.model_validate(
                                {"markdown": {"content": "full"}}
                            )
                        )
                        form_markdown = formatted.markdown or ""
                        evaluated_status = await collie_page.evaluate(
                            "() => document.getElementById('status').textContent"
                        )
                        secret_err: BaseException | None = None
                        try:
                            await collie_page.locator("#password").fill(secret("demo"))
                        except BaseException as err:
                            secret_err = err
                        save_err: BaseException | None = None
                        try:
                            await collie_page.session.save_identity(
                                "borrowed-not-allowed"
                            )
                        except BaseException as err:
                            save_err = err

                    tab_still_open = await _target_exists(
                        pw_control, pw_page_a1.target_id
                    )
                    crawler_sees = await pw_page_a1.evaluate_text(
                        "document.getElementById('status').textContent"
                    )
                    after_scoped_err: BaseException | None = None
                    try:
                        await collie_page.content()
                    except BaseException as err:
                        after_scoped_err = err

                    with client_case.check(
                        "borrowing a Playwright-shaped page runs Collie operations,"
                        " refuses typed secrets and save_identity, and ends cleanly"
                        " on async with without closing the tab"
                    ):
                        assert "Borrowed Form" in form_markdown
                        assert evaluated_status == "saved:Goodfetch"
                        assert isinstance(secret_err, SecretInputRefusedError)
                        assert isinstance(save_err, SessionNotSavableError)
                        assert tab_still_open is True
                        assert crawler_sees == "saved:Goodfetch"
                        assert isinstance(after_scoped_err, ClosedError)

                    # 2. Puppeteer-shaped page borrow on real Chromium.
                    pup_created = cast(
                        "dict[str, Any]",
                        await pup_control.send(
                            "Target.createTarget", {"url": BORROW_DATA_URL}
                        ),
                    )
                    pup_target_id = str(pup_created["targetId"])
                    pup_page_ws = (
                        chrome_pup.ws_url.split("/devtools/browser/")[0]
                        + f"/devtools/page/{pup_target_id}"
                    )
                    pup_browser = _RealPupBrowser(chrome_pup.ws_url, cdp_tg)
                    pup_page = _RealPupPage(pup_page_ws, pup_browser, cdp_tg)
                    # Wait for document title on Puppeteer tab.
                    probe_sess = await _RealCdpSession.connect(pup_page_ws, cdp_tg)
                    try:
                        for _ in range(100):
                            ev_res = cast(
                                "dict[str, Any]",
                                await probe_sess.send(
                                    "Runtime.evaluate",
                                    {
                                        "expression": "document.title",
                                        "returnByValue": True,
                                    },
                                ),
                            )
                            if (
                                isinstance(ev_res.get("result"), dict)
                                and ev_res["result"].get("value")
                                == "Borrowed Crawler Page"
                            ):
                                break
                            await anyio.sleep(0.05)
                    finally:
                        await probe_sess.detach()

                    async with await run.borrow(pup_page) as pup_collie_page:
                        pup_title = await pup_collie_page.evaluate(
                            "() => document.title"
                        )
                        await pup_collie_page.locator("#name").fill("PuppeteerPy")
                        await pup_collie_page.locator("#submit").click()
                        read_res = await pup_collie_page.read(
                            {
                                "status": PageField.model_validate(
                                    {"locator": {"kind": "css", "selector": "#status"}}
                                )
                            }
                        )
                        pup_status = str(read_res.values.get("status", ""))

                    pup_tab_still_open = await _target_exists(
                        pup_control, pup_target_id
                    )
                    pup_after_err: BaseException | None = None
                    try:
                        await pup_collie_page.content()
                    except BaseException as err:
                        pup_after_err = err

                    with client_case.check(
                        "borrowing a Puppeteer-shaped page runs Collie operations"
                        " and ends cleanly without closing the Chromium tab"
                    ):
                        assert pup_title == "Borrowed Crawler Page"
                        assert pup_status == "saved:PuppeteerPy"
                        assert pup_tab_still_open is True
                        assert isinstance(pup_after_err, ClosedError)

                    # 3. Context->Session mapping, browser borrow, browser_borrowed,
                    #    borrow_requires_cdp, crawler page close, and close().
                    borrowed_a1 = await run.borrow(pw_page_a1)
                    borrowed_a2 = await run.borrow(pw_page_a2)
                    borrowed_b = await run.borrow(pw_page_b)
                    borrowed_browser_session = await run.borrow(pw_browser)

                    run2 = await collie.start()
                    second_run_page_err: BaseException | None = None
                    try:
                        await run2.borrow(pw_page_b)
                    except BaseException as err:
                        second_run_page_err = err
                    second_run_browser_err: BaseException | None = None
                    try:
                        await run2.borrow(pw_browser)
                    except BaseException as err:
                        second_run_browser_err = err

                    firefox_err: BaseException | None = None
                    try:
                        await run2.borrow(_non_chromium_page("firefox"))
                    except BaseException as err:
                        firefox_err = err
                    webkit_err: BaseException | None = None
                    try:
                        await run2.borrow(_non_chromium_page("webkit"))
                    except BaseException as err:
                        webkit_err = err

                    closing_pw_page = await ctx_b.new_page()
                    borrowed_closing = await run.borrow(closing_pw_page)
                    await closing_pw_page.close()
                    crawler_closed_err: BaseException | None = None
                    for _ in range(100):
                        with contextlib.suppress(Exception):
                            try:
                                await borrowed_closing.content()
                            except ClosedError as err:
                                crawler_closed_err = err
                                break
                        await anyio.sleep(0.05)

                    with client_case.check(
                        "two contexts become two Sessions, same context shares a"
                        " Session, second Run raises browser_borrowed, Firefox/WebKit"
                        " raise borrow_requires_cdp, and crawler page close marks"
                        " Collie Page closed"
                    ):
                        assert borrowed_a1.session is borrowed_a2.session
                        assert borrowed_a1.session is not borrowed_b.session
                        assert borrowed_browser_session is not None
                        assert isinstance(second_run_page_err, BrowserBorrowedError)
                        assert isinstance(second_run_browser_err, BrowserBorrowedError)
                        assert isinstance(firefox_err, BorrowRequiresCDPError)
                        assert isinstance(webkit_err, BorrowRequiresCDPError)
                        assert isinstance(crawler_closed_err, ClosedError)

                    # AsyncCollie.close() ends every active borrow without closing tabs.
                    await collie.close()

                    after_close_errs: list[BaseException | None] = []
                    for call in (
                        borrowed_a1.content,
                        borrowed_b.content,
                        borrowed_browser_session.new_page,
                    ):
                        try:
                            await call()
                            after_close_errs.append(None)
                        except BaseException as err:
                            after_close_errs.append(err)

                    a1_open = await _target_exists(pw_control, pw_page_a1.target_id)
                    b_open = await _target_exists(pw_control, pw_page_b.target_id)

                    with client_case.check(
                        "AsyncCollie.close() ends every active borrow without"
                        " closing the browser or its tabs"
                    ):
                        assert all(
                            isinstance(err, ClosedError) for err in after_close_errs
                        )
                        assert a1_open is True
                        assert b_open is True

                    # A fresh Connection/Run can borrow the same browser now.
                    async with await AsyncCollie.connect(env=env) as collie_after:
                        run_after = await collie_after.start()
                        async with await run_after.borrow(pw_page_b) as reborrowed:
                            reborrowed_title = await reborrowed.evaluate(
                                "() => document.title"
                            )
                    with client_case.check(
                        "a second Run can borrow the browser once the first Run's"
                        " borrows have ended"
                    ):
                        assert reborrowed_title == "Borrowed Crawler Page"
                finally:
                    with contextlib.suppress(Exception):
                        await collie.close()
            finally:
                await pw_control.detach()
                await pup_control.detach()
                cdp_tg.cancel_scope.cancel()
    finally:
        await chrome_pw.close()
        await chrome_pup.close()


@pytest.mark.covers("story:11-148", "operation:run.borrow")
def test_sync_collie_run_borrow_raises_capability_unavailable(
    env: Mapping[str, str],
) -> None:
    """Sync `Collie` `run.borrow()` raises CapabilityUnavailableError."""

    class _SyncCdp:
        def send(self, method: str, params: dict[str, Any] | None = None) -> object:
            del method, params
            return {}

        def detach(self) -> None:
            return None

    class _SyncPage:
        def create_cdp_session(self) -> _SyncCdp:
            return _SyncCdp()

    with Collie.connect(env=env) as collie:
        run = collie.start()
        with pytest.raises(CapabilityUnavailableError) as exc_info:
            run.borrow(_SyncPage())
        assert "AsyncCollie" in str(exc_info.value)
        run.finish()


@pytest.mark.anyio
@pytest.mark.covers("story:11-148", "operation:run.borrow", "operation:page.goto")
async def test_page_only_fallback_http_navigation_completes_under_fetch_enable(
    env: Mapping[str, str],
    test_env: TestEnv,
) -> None:
    """Regression for #1329 R1 blocker 1: page-only fallback HTTP navigation.

    When a borrowed page exposes only a page-level CDP session (no browser-level
    session, e.g. `context.browser` absent), navigating via `page.goto()` over
    HTTP triggers `Fetch.requestPaused` under the engine's default interception.
    Python's `_PAGE_FALLBACK_EVENTS` must forward `Fetch.requestPaused` so the
    navigation completes instead of hanging until timeout.
    """
    chrome_exe = _find_chrome_executable(test_env.home)
    chrome = await _DebuggedChrome.launch(chrome_exe)

    class _Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self) -> None:
            body = (
                b"<!doctype html><html><head><title>Page-Only HTTP OK</title></head>"
                b"<body><h1>Page-Only Relay</h1></body></html>"
            )
            self.send_response(200)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, format: str, *args: object) -> None:
            del format, args

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), _Handler)
    port = server.server_address[1]
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()

    try:
        async with anyio.create_task_group() as cdp_tg:
            control = await _RealCdpSession.connect(chrome.ws_url, cdp_tg)
            try:
                created = cast(
                    "dict[str, Any]",
                    await control.send("Target.createTarget", {"url": "about:blank"}),
                )
                target_id = str(created["targetId"])
                page_ws = (
                    chrome.ws_url.split("/devtools/browser/")[0]
                    + f"/devtools/page/{target_id}"
                )

                class _PageOnlyCtx:
                    """Context without `.browser` to exercise page-only relay mode."""

                    async def new_cdp_session(self, page: object) -> _RealCdpSession:
                        del page
                        return await _RealCdpSession.connect(page_ws, cdp_tg)

                class _PageOnlyPage:
                    @property
                    def context(self) -> _PageOnlyCtx:
                        return _PageOnlyCtx()

                async with await AsyncCollie.connect(env=env) as collie:
                    run = await collie.start(
                        settings={"egress": {"private_ranges": ["127.0.0.1/32"]}},
                    )
                    async with await run.borrow(_PageOnlyPage()) as borrowed:
                        with anyio.fail_after(15.0):
                            await borrowed.goto(f"http://127.0.0.1:{port}/index.html")
                        title = await borrowed.evaluate("() => document.title")
                        assert title == "Page-Only HTTP OK"
                    await run.finish()
            finally:
                await control.detach()
                cdp_tg.cancel_scope.cancel()
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=5.0)
        await chrome.close()

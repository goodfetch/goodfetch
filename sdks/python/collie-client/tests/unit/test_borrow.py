"""Unit tests for `AsyncRun.borrow()` and sync `Run.borrow()` (ADRs 0056, 0078, 0089).

Verifies the bidirectional JSON-RPC CDP relay on both asyncio and Trio,
Playwright-shaped and Puppeteer-shaped pages and browsers, scoped teardown
without closing the caller's page/browser, crawler-initiated page close,
`browser_borrowed` / `borrow_requires_cdp` error surfacing, and sync
`Run.borrow()` raising `CapabilityUnavailableError` naming `AsyncCollie`
until #1331's sync relay prototype lands.
"""

from __future__ import annotations

import contextlib
import json
import math
from typing import TYPE_CHECKING, Any, cast

import anyio
import anyio.lowlevel
import pytest
from anyio.abc import ByteStream
from goodfetch_collie_client.connection import ClientConnection
from goodfetch_collie_client.generated.errors import (
    ERROR_CLASSES,
    BorrowRequiresCDPError,
    BrowserBorrowedError,
    CapabilityUnavailableError,
    ClosedError,
)
from goodfetch_collie_client.portal import PrivateLoop
from goodfetch_collie_client.run import AsyncRun, Run

if TYPE_CHECKING:
    from collections.abc import Callable, Mapping


class _PlayedEngine(ByteStream):
    """In-memory JSON-RPC transport played directly by unit tests."""

    def __init__(self) -> None:
        self._from_client_send, self._from_client_recv = (
            anyio.create_memory_object_stream[dict[str, Any]](math.inf)
        )
        self._to_client_send, self._to_client_recv = anyio.create_memory_object_stream[
            bytes
        ](math.inf)
        self._buf = ""

    async def receive(self, max_bytes: int = 65536) -> bytes:
        del max_bytes
        try:
            return await self._to_client_recv.receive()
        except anyio.ClosedResourceError:
            raise anyio.EndOfStream from None

    async def send(self, item: bytes) -> None:
        await anyio.lowlevel.checkpoint()
        self._buf += item.decode("utf-8")
        while "\n" in self._buf:
            line, self._buf = self._buf.split("\n", 1)
            if line.strip():
                self._from_client_send.send_nowait(
                    cast("dict[str, Any]", json.loads(line))
                )

    async def next_msg(self) -> dict[str, Any]:
        with anyio.fail_after(5.0):
            return await self._from_client_recv.receive()

    def send_json(self, payload: Mapping[str, Any]) -> None:
        envelope = {"jsonrpc": "2.0", **payload}
        self._to_client_send.send_nowait((json.dumps(envelope) + "\n").encode("utf-8"))

    async def send_eof(self) -> None:
        self._to_client_send.close()

    async def aclose(self) -> None:
        self._to_client_send.close()
        self._to_client_recv.close()
        self._from_client_send.close()
        self._from_client_recv.close()


class _FakeCdpSession:
    """In-memory CDP session matching Playwright Python's async CDPSession shape."""

    def __init__(
        self,
        handler: Callable[[str, dict[str, Any] | None, _FakeCdpSession], Any],
    ) -> None:
        self.sent: list[tuple[str, dict[str, Any] | None]] = []
        self.detached = False
        self._handler = handler
        self._listeners: dict[str, list[Callable[..., Any]]] = {}

    async def send(self, method: str, params: dict[str, Any] | None = None) -> object:
        await anyio.lowlevel.checkpoint()
        self.sent.append((method, params))
        result = self._handler(method, params, self)
        if hasattr(result, "__await__"):
            return await result
        return result

    def on(self, event: str, listener: Callable[..., Any]) -> None:
        self._listeners.setdefault(event, []).append(listener)

    def remove_listener(self, event: str, listener: Callable[..., Any]) -> None:
        bucket = self._listeners.get(event)
        if bucket is not None and listener in bucket:
            bucket.remove(listener)

    def emit(self, event: str, payload: object) -> None:
        for listener in tuple(self._listeners.get(event, ())):
            listener(payload)

    async def detach(self) -> None:
        await anyio.lowlevel.checkpoint()
        self.detached = True


async def _open_played_connection() -> tuple[_PlayedEngine, ClientConnection]:
    engine = _PlayedEngine()
    conn_holder: list[ClientConnection] = []

    async def _answer_hello() -> None:
        hello = await engine.next_msg()
        assert hello["method"] == "hello"
        engine.send_json(
            {
                "id": hello["id"],
                "result": {
                    "protocol_version": "0.1",
                    "product": "collie",
                    "product_version": "0.0.0",
                    "engine_instance": "0123456789abcdef",
                },
            }
        )

    async with anyio.create_task_group() as tg:
        tg.start_soon(_answer_hello)
        conn_holder.append(
            await ClientConnection.open(
                engine, needs="collie", error_classes=ERROR_CLASSES
            )
        )
    return engine, conn_holder[0]


async def _start_played_run(
    engine: _PlayedEngine, connection: ClientConnection, run_id: str = "run-1"
) -> AsyncRun:
    run_holder: list[AsyncRun] = []

    async def _answer_start() -> None:
        msg = await engine.next_msg()
        assert msg["method"] == "run.start"
        engine.send_json(
            {
                "id": msg["id"],
                "result": {
                    "run_id": run_id,
                    "started_as": "new",
                    "lifecycle": "running",
                    "run_epoch": 1,
                },
            }
        )

    async with anyio.create_task_group() as tg:
        tg.start_soon(_answer_start)
        run_holder.append(await connection.start(run_id=run_id))
    return run_holder[0]


@pytest.mark.anyio
async def test_relays_playwright_page_frames_and_ends_without_closing_page() -> None:
    """Borrows a Playwright-shaped page, relays frames, ends borrow on exit."""
    engine, connection = await _open_played_connection()
    try:
        run = await _start_played_run(engine, connection)
        page_closed = False
        browser_closed = False
        attach_calls: list[dict[str, Any] | None] = []

        page_lookup = _FakeCdpSession(
            lambda method, _params, _s: (
                {"targetInfo": {"targetId": "T-1", "browserContextId": "CTX-1"}}
                if method == "Target.getTargetInfo"
                else {}
            )
        )

        def _browser_handler(
            method: str, params: dict[str, Any] | None, session: _FakeCdpSession
        ) -> object:
            if method == "Browser.getVersion":
                return {"product": "Chrome/159.0.0.0", "protocolVersion": "1.3"}
            if method == "Target.attachToTarget":
                attach_calls.append(params)
                return {"sessionId": "S-1"}
            if method == "Target.sendMessageToTarget":
                assert params is not None
                inner = json.loads(str(params["message"]))
                session.emit(
                    "Target.receivedMessageFromTarget",
                    {
                        "sessionId": str(params["sessionId"]),
                        "message": json.dumps(
                            {"id": inner["id"], "result": {"echoed": inner["method"]}}
                        ),
                    },
                )
                return {}
            return {}

        browser_cdp = _FakeCdpSession(_browser_handler)

        class _PwBrowserType:
            @property
            def name(self) -> str:
                return "chromium"

        class _PwBrowser:
            @property
            def browser_type(self) -> _PwBrowserType:
                return _PwBrowserType()

            async def new_browser_cdp_session(self) -> _FakeCdpSession:
                return browser_cdp

            async def close(self) -> None:
                nonlocal browser_closed
                browser_closed = True

        pw_browser = _PwBrowser()

        class _PwContext:
            @property
            def browser(self) -> _PwBrowser:
                return pw_browser

            async def new_cdp_session(self, page: object) -> _FakeCdpSession:
                del page
                return page_lookup

        pw_context = _PwContext()

        class _PwPage:
            @property
            def context(self) -> _PwContext:
                return pw_context

            async def close(self) -> None:
                nonlocal page_closed
                page_closed = True

        pw_page = _PwPage()
        borrowed_holder: list[Any] = []
        borrow_id_holder: list[Any] = []

        async def _drive_engine_setup() -> None:
            req = await engine.next_msg()
            assert req["method"] == "run.borrow"
            assert req["params"] == {
                "run_id": "run-1",
                "browser": "chromium",
                "target_id": "T-1",
                "browser_context_id": "CTX-1",
            }
            borrow_id = req["id"]
            borrow_id_holder.append(borrow_id)

            credit = await engine.next_msg()
            assert credit["method"] == "$/credit"
            assert credit["params"]["id"] == borrow_id

            engine.send_json(
                {"method": "$/credit", "params": {"id": borrow_id, "credits": 64}}
            )
            engine.send_json(
                {
                    "method": "$/borrow_command",
                    "params": {
                        "id": borrow_id,
                        "frame": json.dumps(
                            {"id": 1, "method": "Browser.getVersion", "params": {}}
                        ),
                    },
                }
            )
            engine.send_json(
                {
                    "method": "$/borrow_command",
                    "params": {
                        "id": borrow_id,
                        "frame": json.dumps(
                            {
                                "id": 2,
                                "method": "Target.setAutoAttach",
                                "params": {
                                    "autoAttach": True,
                                    "waitForDebuggerOnStart": False,
                                    "flatten": True,
                                },
                            }
                        ),
                    },
                }
            )
            engine.send_json(
                {
                    "method": "$/borrow_command",
                    "params": {
                        "id": borrow_id,
                        "frame": json.dumps(
                            {
                                "id": 3,
                                "method": "Target.attachToTarget",
                                "params": {"targetId": "T-1", "flatten": True},
                            }
                        ),
                    },
                }
            )

            frames: list[dict[str, Any]] = []
            while len(frames) < 3:
                msg = await engine.next_msg()
                if msg["method"] == "$/borrow_frame":
                    frames.append(json.loads(msg["params"]["frame"]))

            assert attach_calls == [{"targetId": "T-1", "flatten": False}]
            assert any(f.get("id") == 1 and "result" in f for f in frames)
            assert any(f == {"id": 2, "result": {}} for f in frames)
            assert any(f == {"id": 3, "result": {"sessionId": "S-1"}} for f in frames)

            engine.send_json(
                {
                    "method": "$/borrow_command",
                    "params": {
                        "id": borrow_id,
                        "frame": json.dumps(
                            {
                                "id": 4,
                                "sessionId": "S-1",
                                "method": "Page.enable",
                                "params": {},
                            }
                        ),
                    },
                }
            )
            page_reply: dict[str, Any] | None = None
            while page_reply is None:
                msg = await engine.next_msg()
                if msg["method"] == "$/borrow_frame":
                    page_reply = json.loads(msg["params"]["frame"])
            assert page_reply == {
                "id": 4,
                "sessionId": "S-1",
                "result": {"echoed": "Page.enable"},
            }

            engine.send_json(
                {
                    "method": "$/borrow_ready",
                    "params": {
                        "id": borrow_id,
                        "session_id": "sess-1",
                        "page_id": "page-1",
                        "browser_context_id": "CTX-1",
                    },
                }
            )

        async with anyio.create_task_group() as tg:
            tg.start_soon(_drive_engine_setup)
            borrowed_holder.append(await run.borrow(pw_page))

        collie_page = borrowed_holder[0]
        borrow_id = borrow_id_holder[0]
        assert page_lookup.detached is True

        async def _answer_content_and_cancel() -> None:
            while True:
                msg = await engine.next_msg()
                if msg["method"] == "page.content":
                    engine.send_json(
                        {
                            "id": msg["id"],
                            "result": {"content": "<html>borrowed</html>"},
                        }
                    )
                    break
            while True:
                msg = await engine.next_msg()
                if msg["method"] == "$/cancel" and msg["params"]["id"] == borrow_id:
                    engine.send_json(
                        {"id": borrow_id, "result": {"reason": "cancelled"}}
                    )
                    break

        async with anyio.create_task_group() as tg:
            tg.start_soon(_answer_content_and_cancel)
            async with collie_page as scoped:
                assert await scoped.content() == "<html>borrowed</html>"

        assert page_closed is False
        assert browser_closed is False
        assert browser_cdp.detached is True
        with pytest.raises(ClosedError):
            await collie_page.content()
        # Closing again is idempotent.
        await collie_page.close()
    finally:
        await engine.aclose()
        with contextlib.suppress(Exception):
            await connection.close()


@pytest.mark.anyio
async def test_relays_puppeteer_shapes_and_ends_every_borrow_on_connection_close() -> (
    None
):
    """Borrows Puppeteer-shaped page and browser; connection.close() ends borrows."""
    engine, connection = await _open_played_connection()
    try:
        run = await _start_played_run(engine, connection)
        page_cdp = _FakeCdpSession(
            lambda method, _p, _s: (
                {"targetInfo": {"targetId": "T-PUP", "browserContextId": "CTX-PUP"}}
                if method == "Target.getTargetInfo"
                else {}
            )
        )
        browser_cdp = _FakeCdpSession(lambda _m, _p, _s: {})

        class _PupTarget:
            async def create_cdp_session(self) -> _FakeCdpSession:
                return browser_cdp

        class _PupBrowser:
            @property
            def target(self) -> _PupTarget:
                return _PupTarget()

        class _PupPage:
            async def create_cdp_session(self) -> _FakeCdpSession:
                return page_cdp

        active_ids: list[Any] = []

        async def _accept_borrow(
            session_id: str, page_id: str | None, ctx: str
        ) -> None:
            while True:
                msg = await engine.next_msg()
                if msg["method"] == "run.borrow":
                    bid = msg["id"]
                    active_ids.append(bid)
                    engine.send_json(
                        {"method": "$/credit", "params": {"id": bid, "credits": 64}}
                    )
                    ready: dict[str, Any] = {
                        "id": bid,
                        "session_id": session_id,
                        "browser_context_id": ctx,
                    }
                    if page_id is not None:
                        ready["page_id"] = page_id
                    engine.send_json({"method": "$/borrow_ready", "params": ready})
                    return

        borrowed_page: Any = None
        async with anyio.create_task_group() as tg:
            tg.start_soon(_accept_borrow, "sess-pup-page", "page-pup", "CTX-PUP")
            borrowed_page = await run.borrow(_PupPage())

        borrowed_session: Any = None
        async with anyio.create_task_group() as tg:
            tg.start_soon(_accept_borrow, "sess-pup-browser", None, "CTX-DEFAULT")
            borrowed_session = await run.borrow(_PupBrowser())
        assert borrowed_page is not None
        assert borrowed_session is not None

        cancelled: set[Any] = set()

        async def _answer_close() -> None:
            while len(cancelled) < 2:
                msg = await engine.next_msg()
                if msg["method"] == "$/cancel":
                    bid = msg["params"]["id"]
                    cancelled.add(bid)
                    engine.send_json({"id": bid, "result": {"reason": "cancelled"}})
            while True:
                msg = await engine.next_msg()
                if msg["method"] == "run.abort":
                    engine.send_json(
                        {
                            "id": msg["id"],
                            "result": {
                                "run_id": "run-1",
                                "lifecycle": "stopped",
                                "run_epoch": 1,
                            },
                        }
                    )
                    return

        async with anyio.create_task_group() as tg:
            tg.start_soon(_answer_close)
            await connection.close()

        assert cancelled == set(active_ids)
        assert page_cdp.detached is True
        assert browser_cdp.detached is True
        with pytest.raises(ClosedError):
            await borrowed_page.content()
        with pytest.raises(ClosedError):
            await borrowed_session.new_page()
    finally:
        await engine.aclose()


@pytest.mark.anyio
async def test_refuses_non_chromium_and_surfaces_browser_borrowed() -> None:
    """Firefox/WebKit raise BorrowRequiresCDPError; second Run gets BrowserBorrowed."""
    engine, connection = await _open_played_connection()
    try:
        run = await _start_played_run(engine, connection)

        def _non_chromium_page(browser_name: str) -> object:
            class _BT:
                @property
                def name(self) -> str:
                    return browser_name

            class _Browser:
                @property
                def browser_type(self) -> _BT:
                    return _BT()

                async def new_browser_cdp_session(self) -> _FakeCdpSession:
                    raise RuntimeError("CDP session is only available in Chromium")

            class _Ctx:
                @property
                def browser(self) -> _Browser:
                    return _Browser()

                async def new_cdp_session(self, page: object) -> _FakeCdpSession:
                    del page
                    raise RuntimeError("CDP session is only available in Chromium")

            class _Page:
                @property
                def context(self) -> _Ctx:
                    return _Ctx()

            return _Page()

        for engine_name in ("firefox", "webkit"):

            async def _refuse(name: str = engine_name) -> None:
                msg = await engine.next_msg()
                assert msg["method"] == "run.borrow"
                assert msg["params"] == {"run_id": "run-1", "browser": name}
                engine.send_json(
                    {
                        "id": msg["id"],
                        "error": {
                            "code": -32000,
                            "message": (
                                f"`run.borrow()` requires Chromium; `{name}` has no CDP"
                            ),
                            "data": {
                                "code": "borrow_requires_cdp",
                                "group": "refused",
                                "retryable": False,
                                "details": {"browser": name, "fix": "Use Chromium"},
                            },
                        },
                    }
                )

            async with anyio.create_task_group() as tg:
                tg.start_soon(_refuse)
                with pytest.raises(BorrowRequiresCDPError):
                    await run.borrow(cast("Any", _non_chromium_page(engine_name)))

        browser_cdp = _FakeCdpSession(lambda _m, _p, _s: {})

        class _ChrBT:
            @property
            def name(self) -> str:
                return "chromium"

        class _ChrBrowser:
            @property
            def browser_type(self) -> _ChrBT:
                return _ChrBT()

            async def new_browser_cdp_session(self) -> _FakeCdpSession:
                return browser_cdp

        async def _refuse_borrowed() -> None:
            while True:
                msg = await engine.next_msg()
                if msg["method"] == "run.borrow":
                    engine.send_json(
                        {
                            "id": msg["id"],
                            "error": {
                                "code": -32000,
                                "message": "already borrowed by Run `run-other`",
                                "data": {
                                    "code": "browser_borrowed",
                                    "group": "refused",
                                    "retryable": False,
                                    "details": {
                                        "target": "client_browser:CTX",
                                        "source": "client_browser",
                                        "fix": "finish the other Run",
                                    },
                                },
                            },
                        }
                    )
                    return

        async with anyio.create_task_group() as tg:
            tg.start_soon(_refuse_borrowed)
            with pytest.raises(BrowserBorrowedError):
                await run.borrow(_ChrBrowser())
        assert browser_cdp.detached is True
    finally:
        await engine.aclose()
        with contextlib.suppress(Exception):
            await connection.close()


@pytest.mark.anyio
async def test_crawler_closing_page_marks_borrowed_page_closed() -> None:
    """Crawler closing its page sends end=True and marks Collie Page closed."""
    engine, connection = await _open_played_connection()
    try:
        run = await _start_played_run(engine, connection)
        page_cdp = _FakeCdpSession(
            lambda method, _p, _s: (
                {"targetInfo": {"targetId": "T-CLOSE", "browserContextId": "CTX-1"}}
                if method == "Target.getTargetInfo"
                else {}
            )
        )
        page_close_listeners: list[Callable[[], Any]] = []

        class _PwContext:
            @property
            def browser(self) -> None:
                return None

            async def new_cdp_session(self, page: object) -> _FakeCdpSession:
                del page
                return page_cdp

        class _PwPage:
            @property
            def context(self) -> _PwContext:
                return _PwContext()

            def on(self, event: str, listener: Callable[..., Any]) -> None:
                if event == "close":
                    page_close_listeners.append(listener)

            def remove_listener(self, event: str, listener: Callable[..., Any]) -> None:
                if event == "close" and listener in page_close_listeners:
                    page_close_listeners.remove(listener)

        borrow_id_holder: list[Any] = []

        async def _accept() -> None:
            req = await engine.next_msg()
            assert req["method"] == "run.borrow"
            bid = req["id"]
            borrow_id_holder.append(bid)
            engine.send_json(
                {"method": "$/credit", "params": {"id": bid, "credits": 64}}
            )
            engine.send_json(
                {
                    "method": "$/borrow_ready",
                    "params": {
                        "id": bid,
                        "session_id": "sess-1",
                        "page_id": "page-close",
                        "browser_context_id": "CTX-1",
                    },
                }
            )

        borrowed: Any = None
        async with anyio.create_task_group() as tg:
            tg.start_soon(_accept)
            borrowed = await run.borrow(_PwPage())
        assert borrowed is not None

        bid = borrow_id_holder[0]
        saw_end = False

        async def _wait_end() -> None:
            nonlocal saw_end
            while not saw_end:
                msg = await engine.next_msg()
                if (
                    msg["method"] == "$/borrow_frame"
                    and msg["params"].get("end") is True
                ):
                    saw_end = True
            engine.send_json({"id": bid, "result": {"reason": "browser_closed"}})

        async with anyio.create_task_group() as tg:
            tg.start_soon(_wait_end)
            for listener in tuple(page_close_listeners):
                listener()

        # Yield briefly so the background relay finishes cleanup.
        for _ in range(5):
            await anyio.lowlevel.checkpoint()
        assert saw_end is True
        with pytest.raises(ClosedError):
            await borrowed.content()
        await borrowed.close()
    finally:
        await engine.aclose()
        with contextlib.suppress(Exception):
            await connection.close()


def test_sync_run_borrow_raises_capability_unavailable_naming_async_collie() -> None:
    """Sync `Run.borrow()` raises CapabilityUnavailableError naming AsyncCollie."""
    loop = PrivateLoop()
    try:

        async def _setup() -> tuple[_PlayedEngine, ClientConnection, AsyncRun]:
            eng, conn = await _open_played_connection()
            async_run = await _start_played_run(eng, conn)
            return eng, conn, async_run

        engine, connection, async_run = loop.call(_setup)
        sync_run = Run(loop, async_run)

        class _SyncCdp:
            def send(self, method: str, params: dict[str, Any] | None = None) -> object:
                del method, params
                return {}

            def detach(self) -> None:
                return None

        class _SyncPage:
            def create_cdp_session(self) -> _SyncCdp:
                return _SyncCdp()

        with pytest.raises(CapabilityUnavailableError) as exc_info:
            sync_run.borrow(_SyncPage())
        assert "AsyncCollie" in str(exc_info.value)

        async def _teardown() -> None:
            await engine.aclose()
            with contextlib.suppress(Exception):
                await connection.close()

        loop.call(_teardown)
    finally:
        loop.stop()

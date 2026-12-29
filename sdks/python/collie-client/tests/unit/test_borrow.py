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
from goodfetch_collie_client.generated.models import ConfigExplainParams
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


@pytest.mark.anyio
async def test_cancel_while_queued_behind_max_calls_in_flight_does_not_deadlock() -> (
    None
):
    """Cancelling AsyncRun.borrow() while queued exits cleanly on asyncio and Trio."""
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
                    "max_calls_in_flight": 1,
                },
            }
        )

    try:
        async with anyio.create_task_group() as tg:
            tg.start_soon(_answer_hello)
            conn_holder.append(
                await ClientConnection.open(
                    engine, needs="collie", error_classes=ERROR_CLASSES
                )
            )
        connection = conn_holder[0]
        run = await _start_played_run(engine, connection)

        blocker_id_box: list[Any] = []
        blocker_started = anyio.Event()

        async def _run_blocker() -> None:
            await connection.call("config.explain", ConfigExplainParams())

        async def _read_blocker() -> None:
            msg = await engine.next_msg()
            assert msg["method"] == "config.explain"
            blocker_id_box.append(msg["id"])
            blocker_started.set()

        queued_cdp = _FakeCdpSession(lambda _m, _p, _s: {})

        class _Browser:
            async def new_browser_cdp_session(self) -> _FakeCdpSession:
                return queued_cdp

        async with anyio.create_task_group() as tg:
            tg.start_soon(_run_blocker)
            tg.start_soon(_read_blocker)
            await blocker_started.wait()

            # Start borrow while max_calls_in_flight=1 is occupied, then cancel
            # it immediately via CancelScope: must NOT deadlock waiting for
            # sent_event.wait(), and must unqueue run.borrow unsent.
            with anyio.fail_after(3.0):
                with anyio.CancelScope() as borrow_scope:

                    async def _cancel_soon() -> None:
                        for _ in range(10):
                            await anyio.lowlevel.checkpoint()
                        borrow_scope.cancel()

                    tg.start_soon(_cancel_soon)
                    await run.borrow(_Browser())
            assert borrow_scope.cancelled_caught is True
            assert queued_cdp.detached is True

            # Unblock the in-flight call and verify a subsequent call arrives
            # next (the cancelled queued run.borrow was never dispatched).
            engine.send_json({"id": blocker_id_box[0], "result": {"keys": []}})

        async def _answer_probe() -> None:
            msg = await engine.next_msg()
            assert msg["method"] == "config.explain"
            engine.send_json({"id": msg["id"], "result": {"keys": []}})

        async with anyio.create_task_group() as tg:
            tg.start_soon(_answer_probe)
            await connection.call("config.explain", ConfigExplainParams())
    finally:
        await engine.aclose()
        if conn_holder:
            with contextlib.suppress(Exception):
                await conn_holder[0].close()


@pytest.mark.anyio
async def test_unrelated_detach_nested_acks_page_fallback_fetch_and_early_close() -> (
    None
):
    """Regressions for blockers 1, 4, and 7 in Python borrow.py."""
    engine, connection = await _open_played_connection()
    try:
        run = await _start_played_run(engine, connection)

        lookup_cdp = _FakeCdpSession(
            lambda _m, _p, _s: {
                "targetInfo": {"targetId": "T-MAIN", "browserContextId": "CTX-1"}
            }
        )

        def _browser_handler(
            method: str,
            params: dict[str, Any] | None,
            session: _FakeCdpSession,
        ) -> object:
            if method == "Target.attachToTarget":
                return {"sessionId": "SID-MAIN"}
            if method == "Target.sendMessageToTarget" and params is not None:
                sid = params.get("sessionId")
                raw_msg = params.get("message")
                if sid == "SID-MAIN" and isinstance(raw_msg, str):
                    inner = json.loads(raw_msg)
                    if inner.get("method") == "Target.sendMessageToTarget":
                        session.emit(
                            "Target.receivedMessageFromTarget",
                            {
                                "sessionId": "SID-MAIN",
                                "message": json.dumps(
                                    {"id": inner["id"], "result": {}}
                                ),
                            },
                        )
                        child_msg = json.loads(inner["params"]["message"])
                        session.emit(
                            "Target.receivedMessageFromTarget",
                            {
                                "sessionId": "SID-MAIN",
                                "message": json.dumps(
                                    {
                                        "method": "Target.receivedMessageFromTarget",
                                        "params": {
                                            "sessionId": inner["params"]["sessionId"],
                                            "message": json.dumps(
                                                {
                                                    "id": child_msg["id"],
                                                    "result": {"ok": True},
                                                }
                                            ),
                                        },
                                    }
                                ),
                            },
                        )
            return {}

        browser_cdp = _FakeCdpSession(_browser_handler)

        class _Browser:
            async def new_browser_cdp_session(self) -> _FakeCdpSession:
                return browser_cdp

        class _Ctx:
            @property
            def browser(self) -> _Browser:
                return _Browser()

            async def new_cdp_session(self, page: object) -> _FakeCdpSession:
                del page
                return lookup_cdp

        class _Page:
            @property
            def context(self) -> _Ctx:
                return _Ctx()

        bid_box: list[Any] = []

        async def _drive_attach() -> None:
            req = await engine.next_msg()
            assert req["method"] == "run.borrow"
            bid = req["id"]
            bid_box.append(bid)
            credit = await engine.next_msg()
            assert credit["method"] == "$/credit"
            engine.send_json(
                {"method": "$/credit", "params": {"id": bid, "credits": 64}}
            )
            engine.send_json(
                {
                    "method": "$/borrow_command",
                    "params": {
                        "id": bid,
                        "frame": json.dumps(
                            {
                                "id": 1,
                                "method": "Target.attachToTarget",
                                "params": {"targetId": "T-MAIN", "flatten": True},
                            }
                        ),
                    },
                }
            )
            got_reply = False
            while not got_reply:
                msg = await engine.next_msg()
                if msg["method"] == "$/borrow_frame":
                    frame = json.loads(msg["params"]["frame"])
                    assert frame == {"id": 1, "result": {"sessionId": "SID-MAIN"}}
                    got_reply = True
            engine.send_json(
                {
                    "method": "$/borrow_ready",
                    "params": {
                        "id": bid,
                        "session_id": "sess-1",
                        "page_id": "page-main",
                        "browser_context_id": "CTX-1",
                    },
                }
            )

        borrowed: Any = None
        async with anyio.create_task_group() as tg:
            tg.start_soon(_drive_attach)
            borrowed = await run.borrow(_Page())
        assert borrowed is not None
        bid = bid_box[0]

        # 1. Unrelated CDP session on T-MAIN detaches: must NOT enqueue end=True.
        browser_cdp.emit(
            "Target.detachedFromTarget",
            {"sessionId": "SID-UNRELATED", "targetId": "T-MAIN"},
        )
        while True:
            msg = await engine.next_msg()
            if msg["method"] == "$/borrow_frame":
                assert msg["params"].get("end") is not True
                break

        # 2. Child attaches under SID-MAIN, receives nested command (synthetic
        #    wrapper ack suppressed), then detaches.
        browser_cdp.emit(
            "Target.receivedMessageFromTarget",
            {
                "sessionId": "SID-MAIN",
                "message": json.dumps(
                    {
                        "method": "Target.attachedToTarget",
                        "params": {
                            "sessionId": "SID-CHILD",
                            "targetInfo": {"targetId": "T-CHILD"},
                        },
                    }
                ),
            },
        )
        while True:
            msg = await engine.next_msg()
            if msg["method"] == "$/borrow_frame":
                break

        engine.send_json(
            {
                "method": "$/borrow_command",
                "params": {
                    "id": bid,
                    "frame": json.dumps(
                        {
                            "id": 42,
                            "sessionId": "SID-CHILD",
                            "method": "Runtime.evaluate",
                            "params": {"expression": "1+1"},
                        }
                    ),
                },
            }
        )
        while True:
            msg = await engine.next_msg()
            if msg["method"] == "$/borrow_frame":
                frame = json.loads(msg["params"]["frame"])
                assert frame["id"] == 42
                assert frame["sessionId"] == "SID-CHILD"
                break

        browser_cdp.emit(
            "Target.receivedMessageFromTarget",
            {
                "sessionId": "SID-MAIN",
                "message": json.dumps(
                    {
                        "method": "Target.detachedFromTarget",
                        "params": {"sessionId": "SID-CHILD"},
                    }
                ),
            },
        )
        while True:
            msg = await engine.next_msg()
            if msg["method"] == "$/borrow_frame":
                assert msg["params"].get("end") is not True
                break

        # Now SID-MAIN detaches -> MUST enqueue end=True.
        browser_cdp.emit(
            "Target.detachedFromTarget",
            {"sessionId": "SID-MAIN", "targetId": "T-MAIN"},
        )
        saw_end = False
        while not saw_end:
            msg = await engine.next_msg()
            if msg["method"] == "$/borrow_frame" and msg["params"].get("end") is True:
                saw_end = True
        engine.send_json({"id": bid, "result": {"reason": "browser_closed"}})
        for _ in range(5):
            await anyio.lowlevel.checkpoint()
        with pytest.raises(ClosedError):
            await borrowed.content()

        # 3. Page-only fallback mode forwards Fetch.requestPaused, Fetch.authRequired,
        #    and Target.detachedFromTarget.
        page_only_cdp = _FakeCdpSession(
            lambda m, _p, _s: (
                {"targetInfo": {"targetId": "T-PO", "browserContextId": "CTX-PO"}}
                if m == "Target.getTargetInfo"
                else {}
            )
        )

        class _PageOnlyCtx:
            async def new_cdp_session(self, page: object) -> _FakeCdpSession:
                del page
                return page_only_cdp

        class _PageOnlyPage:
            @property
            def context(self) -> _PageOnlyCtx:
                return _PageOnlyCtx()

        po_bid_box: list[Any] = []

        async def _accept_page_only() -> None:
            req = await engine.next_msg()
            assert req["method"] == "run.borrow"
            po_bid = req["id"]
            po_bid_box.append(po_bid)
            engine.send_json(
                {"method": "$/credit", "params": {"id": po_bid, "credits": 64}}
            )
            engine.send_json(
                {
                    "method": "$/borrow_ready",
                    "params": {
                        "id": po_bid,
                        "session_id": "sess-po",
                        "page_id": "page-po",
                        "browser_context_id": "CTX-PO",
                    },
                }
            )

        po_borrowed: Any = None
        async with anyio.create_task_group() as tg:
            tg.start_soon(_accept_page_only)
            po_borrowed = await run.borrow(_PageOnlyPage())
        assert po_borrowed is not None

        for ev_name in (
            "Fetch.requestPaused",
            "Fetch.authRequired",
            "Target.detachedFromTarget",
        ):
            page_only_cdp.emit(ev_name, {"requestId": "req-1"})
        seen_methods: set[str] = set()
        while len(seen_methods) < 3:
            msg = await engine.next_msg()
            if msg["method"] == "$/borrow_frame" and "frame" in msg["params"]:
                frame = json.loads(msg["params"]["frame"])
                if isinstance(frame.get("method"), str):
                    seen_methods.add(frame["method"])
        assert seen_methods == {
            "Fetch.requestPaused",
            "Fetch.authRequired",
            "Target.detachedFromTarget",
        }

        async def _close_po() -> None:
            while True:
                msg = await engine.next_msg()
                if msg["method"] == "$/cancel" and msg["params"]["id"] == po_bid_box[0]:
                    engine.send_json(
                        {"id": po_bid_box[0], "result": {"reason": "cancelled"}}
                    )
                    return

        async with anyio.create_task_group() as tg:
            tg.start_soon(_close_po)
            await po_borrowed.close()

        # 4. Stream ending before $/borrow_ready maps to ClosedError (not RuntimeError).
        early_cdp = _FakeCdpSession(lambda _m, _p, _s: {})

        class _EarlyBrowser:
            async def new_browser_cdp_session(self) -> _FakeCdpSession:
                return early_cdp

        async def _end_early() -> None:
            while True:
                msg = await engine.next_msg()
                if msg["method"] == "run.borrow":
                    engine.send_json(
                        {"id": msg["id"], "result": {"reason": "browser_closed"}}
                    )
                    return

        async with anyio.create_task_group() as tg:
            tg.start_soon(_end_early)
            with pytest.raises(ClosedError):
                await run.borrow(_EarlyBrowser())
        assert early_cdp.detached is True
    finally:
        await engine.aclose()
        with contextlib.suppress(Exception):
            await connection.close()


class _BlockingWriteEngine(_PlayedEngine):
    """`_PlayedEngine` that pauses `send()` on a named RPC method for race tests."""

    def __init__(self, block_method: str, *, block_enabled: bool = True) -> None:
        super().__init__()
        self._block_method = block_method
        self.block_enabled = block_enabled
        self.write_entered = anyio.Event()
        self.allow_write = anyio.Event()
        self._blocked_once = False

    async def send(self, item: bytes) -> None:
        if (
            self.block_enabled
            and not self._blocked_once
            and f'"method":"{self._block_method}"'.encode() in item
        ):
            self._blocked_once = True
            self.write_entered.set()
            await self.allow_write.wait()
        await super().send(item)


@pytest.mark.anyio
async def test_cancel_during_blocked_write_waits_for_borrow_ended() -> None:
    """Blocker 2: cancelling mid-write waits for engine BorrowEnded before unwinding."""
    engine = _BlockingWriteEngine("run.borrow")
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

    try:
        async with anyio.create_task_group() as tg:
            tg.start_soon(_answer_hello)
            conn_holder.append(
                await ClientConnection.open(
                    engine, needs="collie", error_classes=ERROR_CLASSES
                )
            )
        connection = conn_holder[0]
        run = await _start_played_run(engine, connection)

        cdp = _FakeCdpSession(lambda _m, _p, _s: {})

        class _Browser:
            async def new_browser_cdp_session(self) -> _FakeCdpSession:
                return cdp

        borrow_exited = False
        scope_box: list[anyio.CancelScope] = []

        async def _do_borrow() -> None:
            nonlocal borrow_exited
            with anyio.CancelScope() as scope:
                scope_box.append(scope)
                await run.borrow(_Browser())
            borrow_exited = True

        async with anyio.create_task_group() as tg:
            tg.start_soon(_do_borrow)
            with anyio.fail_after(3.0):
                await engine.write_entered.wait()

            # Cancel caller while `run.borrow` is blocked inside `transport.send()`.
            scope_box[0].cancel()
            for _ in range(5):
                await anyio.lowlevel.checkpoint()
            assert borrow_exited is False

            # Unblock the write so `run.borrow` reaches the engine.
            engine.allow_write.set()
            req = await engine.next_msg()
            assert req["method"] == "run.borrow"
            bid = req["id"]

            # Expect `$/cancel` (never premature unwind before BorrowEnded).
            saw_cancel = False
            while not saw_cancel:
                msg = await engine.next_msg()
                if msg["method"] == "$/cancel" and msg["params"]["id"] == bid:
                    saw_cancel = True

            # Still must NOT have unwound before engine replies BorrowEnded.
            await anyio.sleep(0.02)
            assert borrow_exited is False

            engine.send_json({"id": bid, "result": {"reason": "cancelled"}})

        assert borrow_exited is True
        assert scope_box[0].cancelled_caught is True
        assert cdp.detached is True
    finally:
        await engine.aclose()
        if conn_holder:
            with contextlib.suppress(Exception):
                await conn_holder[0].close()


@pytest.mark.anyio
async def test_cancel_racing_drain_from_queue_never_splits_brain() -> None:
    """Blocker 2 (drain race): cancel vs drain never sends onto a cancelled scope."""
    engine = _BlockingWriteEngine("run.borrow", block_enabled=False)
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
                    "max_calls_in_flight": 1,
                },
            }
        )

    try:
        async with anyio.create_task_group() as tg:
            tg.start_soon(_answer_hello)
            conn_holder.append(
                await ClientConnection.open(
                    engine, needs="collie", error_classes=ERROR_CLASSES
                )
            )
        connection = conn_holder[0]
        run = await _start_played_run(engine, connection)

        # Case A: cancel scope AND send blocker reply in the same tick before
        # `_driver` has a chance to unqueue — `_drain_locked` must see
        # `before_write() == False` and skip writing `run.borrow`.
        blocker_id_box: list[Any] = []
        blocker_sent = anyio.Event()

        async def _run_blocker() -> None:
            await connection.call("config.explain", ConfigExplainParams())

        async def _read_blocker() -> None:
            msg = await engine.next_msg()
            assert msg["method"] == "config.explain"
            blocker_id_box.append(msg["id"])
            blocker_sent.set()

        cdp_a = _FakeCdpSession(lambda _m, _p, _s: {})

        class _BrowserA:
            async def new_browser_cdp_session(self) -> _FakeCdpSession:
                return cdp_a

        scope_a_box: list[anyio.CancelScope] = []

        async def _borrow_a() -> None:
            with anyio.CancelScope() as scope:
                scope_a_box.append(scope)
                await run.borrow(_BrowserA())

        with anyio.fail_after(3.0):
            async with anyio.create_task_group() as tg:
                tg.start_soon(_run_blocker)
                tg.start_soon(_read_blocker)
                await blocker_sent.wait()

                tg.start_soon(_borrow_a)
                for _ in range(10):
                    await anyio.lowlevel.checkpoint()

                # Same-tick race: cancel borrow_a AND immediately reply to blocker so
                # the reader task drains before `_driver` catches cancellation.
                scope_a_box[0].cancel()
                engine.send_json({"id": blocker_id_box[0], "result": {"keys": []}})

        assert scope_a_box[0].cancelled_caught is True
        assert cdp_a.detached is True
        assert engine.write_entered.is_set() is False

        # Probe verifies `run.borrow` was never written to the wire.
        async def _answer_probe() -> None:
            msg = await engine.next_msg()
            assert msg["method"] == "config.explain"
            engine.send_json({"id": msg["id"], "result": {"keys": []}})

        async with anyio.create_task_group() as tg:
            tg.start_soon(_answer_probe)
            await connection.call("config.explain", ConfigExplainParams())

        # Case B: blocker reply drains `run.borrow` into blocked `transport.send`,
        # then caller cancels mid-write -> must await BorrowEnded.
        engine.block_enabled = True
        blocker_id_box.clear()
        blocker_sent = anyio.Event()
        cdp_b = _FakeCdpSession(lambda _m, _p, _s: {})

        class _BrowserB:
            async def new_browser_cdp_session(self) -> _FakeCdpSession:
                return cdp_b

        scope_b_box: list[anyio.CancelScope] = []
        b_exited = False

        async def _borrow_b() -> None:
            nonlocal b_exited
            with anyio.CancelScope() as scope:
                scope_b_box.append(scope)
                await run.borrow(_BrowserB())
            b_exited = True

        async with anyio.create_task_group() as tg:
            tg.start_soon(_run_blocker)
            tg.start_soon(_read_blocker)
            await blocker_sent.wait()

            tg.start_soon(_borrow_b)
            for _ in range(10):
                await anyio.lowlevel.checkpoint()

            # Unblock slot so `_drain_locked` commits and blocks inside send().
            engine.send_json({"id": blocker_id_box[0], "result": {"keys": []}})
            with anyio.fail_after(3.0):
                await engine.write_entered.wait()

            scope_b_box[0].cancel()
            for _ in range(5):
                await anyio.lowlevel.checkpoint()
            assert b_exited is False

            engine.allow_write.set()
            req = await engine.next_msg()
            assert req["method"] == "run.borrow"
            bid = req["id"]

            saw_cancel = False
            while not saw_cancel:
                msg = await engine.next_msg()
                if msg["method"] == "$/cancel" and msg["params"]["id"] == bid:
                    saw_cancel = True

            await anyio.sleep(0.02)
            assert b_exited is False
            engine.send_json({"id": bid, "result": {"reason": "cancelled"}})

        assert b_exited is True
        assert scope_b_box[0].cancelled_caught is True
        assert cdp_b.detached is True
    finally:
        await engine.aclose()
        if conn_holder:
            with contextlib.suppress(Exception):
                await conn_holder[0].close()


@pytest.mark.anyio
async def test_second_attach_to_target_keeps_borrowed_page_session_id() -> None:
    """Hardening Nit 1: first Target.attachToTarget reply stays authoritative."""
    engine, connection = await _open_played_connection()
    try:
        run = await _start_played_run(engine, connection)
        lookup_cdp = _FakeCdpSession(
            lambda _m, _p, _s: {
                "targetInfo": {"targetId": "T-MAIN", "browserContextId": "CTX-1"}
            }
        )
        attach_count = 0

        def _browser_handler(
            method: str, _params: dict[str, Any] | None, _session: _FakeCdpSession
        ) -> object:
            nonlocal attach_count
            if method == "Target.attachToTarget":
                attach_count += 1
                return {"sessionId": "SID-MAIN" if attach_count == 1 else "SID-SECOND"}
            return {}

        browser_cdp = _FakeCdpSession(_browser_handler)

        class _Browser:
            async def new_browser_cdp_session(self) -> _FakeCdpSession:
                return browser_cdp

        class _Ctx:
            @property
            def browser(self) -> _Browser:
                return _Browser()

            async def new_cdp_session(self, page: object) -> _FakeCdpSession:
                del page
                return lookup_cdp

        class _Page:
            @property
            def context(self) -> _Ctx:
                return _Ctx()

        bid_box: list[Any] = []

        async def _drive() -> None:
            req = await engine.next_msg()
            assert req["method"] == "run.borrow"
            bid = req["id"]
            bid_box.append(bid)
            await engine.next_msg()  # initial $/credit
            engine.send_json(
                {"method": "$/credit", "params": {"id": bid, "credits": 64}}
            )
            # Early unrelated attachedToTarget event before engine's attach.
            browser_cdp.emit(
                "Target.attachedToTarget",
                {
                    "sessionId": "SID-EARLY",
                    "targetInfo": {"targetId": "T-MAIN"},
                },
            )
            while True:
                msg = await engine.next_msg()
                if msg["method"] == "$/borrow_frame":
                    break
            # Engine's first (authoritative) Target.attachToTarget -> SID-MAIN.
            engine.send_json(
                {
                    "method": "$/borrow_command",
                    "params": {
                        "id": bid,
                        "frame": json.dumps(
                            {
                                "id": 1,
                                "method": "Target.attachToTarget",
                                "params": {"targetId": "T-MAIN", "flatten": True},
                            }
                        ),
                    },
                }
            )
            while True:
                msg = await engine.next_msg()
                if msg["method"] == "$/borrow_frame":
                    assert json.loads(msg["params"]["frame"]) == {
                        "id": 1,
                        "result": {"sessionId": "SID-MAIN"},
                    }
                    break
            # Second Target.attachToTarget on T-MAIN -> SID-SECOND (must NOT overwrite).
            engine.send_json(
                {
                    "method": "$/borrow_command",
                    "params": {
                        "id": bid,
                        "frame": json.dumps(
                            {
                                "id": 2,
                                "method": "Target.attachToTarget",
                                "params": {"targetId": "T-MAIN", "flatten": True},
                            }
                        ),
                    },
                }
            )
            while True:
                msg = await engine.next_msg()
                if msg["method"] == "$/borrow_frame":
                    assert json.loads(msg["params"]["frame"]) == {
                        "id": 2,
                        "result": {"sessionId": "SID-SECOND"},
                    }
                    break
            engine.send_json(
                {
                    "method": "$/borrow_ready",
                    "params": {
                        "id": bid,
                        "session_id": "sess-1",
                        "page_id": "page-main",
                        "browser_context_id": "CTX-1",
                    },
                }
            )

        borrowed: Any = None
        async with anyio.create_task_group() as tg:
            tg.start_soon(_drive)
            borrowed = await run.borrow(_Page())
        assert borrowed is not None
        bid = bid_box[0]

        # Detaching SID-EARLY or SID-SECOND must NOT enqueue end=True.
        # Emit a marker event right after each detach and drain up to it so any
        # erroneously queued `end: True` frame is caught immediately.
        for idx, sid in enumerate(("SID-EARLY", "SID-SECOND")):
            marker = f"T-MARKER-{idx}"
            browser_cdp.emit(
                "Target.detachedFromTarget",
                {"sessionId": sid, "targetId": "T-MAIN"},
            )
            browser_cdp.emit(
                "Target.targetInfoChanged",
                {"targetInfo": {"targetId": marker}},
            )
            while True:
                msg = await engine.next_msg()
                if msg["method"] == "$/borrow_frame":
                    assert msg["params"].get("end") is not True
                    frame = json.loads(msg["params"]["frame"])
                    info = frame.get("params", {}).get("targetInfo", {})
                    if (
                        frame.get("method") == "Target.targetInfoChanged"
                        and info.get("targetId") == marker
                    ):
                        break

        # Detaching authoritative SID-MAIN MUST enqueue end=True.
        browser_cdp.emit(
            "Target.detachedFromTarget",
            {"sessionId": "SID-MAIN", "targetId": "T-MAIN"},
        )
        saw_end = False
        while not saw_end:
            msg = await engine.next_msg()
            if msg["method"] == "$/borrow_frame" and msg["params"].get("end") is True:
                saw_end = True
        engine.send_json({"id": bid, "result": {"reason": "browser_closed"}})
        for _ in range(5):
            await anyio.lowlevel.checkpoint()
        with pytest.raises(ClosedError):
            await borrowed.content()
    finally:
        await engine.aclose()
        with contextlib.suppress(Exception):
            await connection.close()


@pytest.mark.anyio
async def test_early_unrelated_detach_before_engine_attach_does_not_end_borrow() -> (
    None
):
    """R3 Nit 1: unconfirmed early attach+detach must not prematurely end borrow."""
    engine, connection = await _open_played_connection()
    try:
        run = await _start_played_run(engine, connection)
        lookup_cdp = _FakeCdpSession(
            lambda _m, _p, _s: {
                "targetInfo": {"targetId": "T-MAIN", "browserContextId": "CTX-1"}
            }
        )
        browser_cdp = _FakeCdpSession(
            lambda m, _p, _s: (
                {"sessionId": "SID-MAIN"} if m == "Target.attachToTarget" else {}
            )
        )

        class _Browser:
            async def new_browser_cdp_session(self) -> _FakeCdpSession:
                return browser_cdp

        class _Ctx:
            @property
            def browser(self) -> _Browser:
                return _Browser()

            async def new_cdp_session(self, page: object) -> _FakeCdpSession:
                del page
                return lookup_cdp

        class _Page:
            @property
            def context(self) -> _Ctx:
                return _Ctx()

        bid_box: list[Any] = []
        saw_unexpected_end = False

        async def _drive() -> None:
            nonlocal saw_unexpected_end
            req = await engine.next_msg()
            assert req["method"] == "run.borrow"
            bid = req["id"]
            bid_box.append(bid)
            await engine.next_msg()  # initial $/credit
            engine.send_json(
                {"method": "$/credit", "params": {"id": bid, "credits": 64}}
            )

            # Unrelated third-party session attaches AND detaches on T-MAIN
            # BEFORE the engine sends its first Target.attachToTarget.
            browser_cdp.emit(
                "Target.attachedToTarget",
                {
                    "sessionId": "SID-EARLY",
                    "targetInfo": {"targetId": "T-MAIN"},
                },
            )
            browser_cdp.emit(
                "Target.detachedFromTarget",
                {"sessionId": "SID-EARLY", "targetId": "T-MAIN"},
            )
            browser_cdp.emit(
                "Target.targetInfoChanged",
                {"targetInfo": {"targetId": "T-MARKER-EARLY"}},
            )
            while True:
                msg = await engine.next_msg()
                if msg["method"] == "$/borrow_frame":
                    if msg["params"].get("end") is True:
                        saw_unexpected_end = True
                        engine.send_json(
                            {"id": bid, "result": {"reason": "browser_closed"}}
                        )
                        return
                    frame = json.loads(msg["params"]["frame"])
                    info = frame.get("params", {}).get("targetInfo", {})
                    if (
                        frame.get("method") == "Target.targetInfoChanged"
                        and info.get("targetId") == "T-MARKER-EARLY"
                    ):
                        break

            # Engine attaches authoritatively -> SID-MAIN, then signals ready.
            engine.send_json(
                {
                    "method": "$/borrow_command",
                    "params": {
                        "id": bid,
                        "frame": json.dumps(
                            {
                                "id": 1,
                                "method": "Target.attachToTarget",
                                "params": {"targetId": "T-MAIN", "flatten": True},
                            }
                        ),
                    },
                }
            )
            while True:
                msg = await engine.next_msg()
                if msg["method"] == "$/borrow_frame":
                    assert json.loads(msg["params"]["frame"]) == {
                        "id": 1,
                        "result": {"sessionId": "SID-MAIN"},
                    }
                    break
            engine.send_json(
                {
                    "method": "$/borrow_ready",
                    "params": {
                        "id": bid,
                        "session_id": "sess-1",
                        "page_id": "page-main",
                        "browser_context_id": "CTX-1",
                    },
                }
            )

        borrowed: Any = None
        async with anyio.create_task_group() as tg:
            tg.start_soon(_drive)
            with contextlib.suppress(ClosedError):
                borrowed = await run.borrow(_Page())
        assert saw_unexpected_end is False
        assert borrowed is not None
        bid = bid_box[0]

        # Detaching confirmed SID-MAIN MUST enqueue end=True.
        browser_cdp.emit(
            "Target.detachedFromTarget",
            {"sessionId": "SID-MAIN", "targetId": "T-MAIN"},
        )
        saw_end = False
        while not saw_end:
            msg = await engine.next_msg()
            if msg["method"] == "$/borrow_frame" and msg["params"].get("end") is True:
                saw_end = True
        engine.send_json({"id": bid, "result": {"reason": "browser_closed"}})
        for _ in range(5):
            await anyio.lowlevel.checkpoint()
        with pytest.raises(ClosedError):
            await borrowed.content()
    finally:
        await engine.aclose()
        with contextlib.suppress(Exception):
            await connection.close()


@pytest.mark.anyio
async def test_crawler_page_close_while_queued_fails_fast_with_closed_error() -> None:
    """Hardening Nit 3: page close while queued fails fast with ClosedError."""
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
                    "max_calls_in_flight": 1,
                },
            }
        )

    try:
        async with anyio.create_task_group() as tg:
            tg.start_soon(_answer_hello)
            conn_holder.append(
                await ClientConnection.open(
                    engine, needs="collie", error_classes=ERROR_CLASSES
                )
            )
        connection = conn_holder[0]
        run = await _start_played_run(engine, connection)

        blocker_id_box: list[Any] = []
        blocker_started = anyio.Event()

        async def _run_blocker() -> None:
            await connection.call("config.explain", ConfigExplainParams())

        async def _read_blocker() -> None:
            msg = await engine.next_msg()
            assert msg["method"] == "config.explain"
            blocker_id_box.append(msg["id"])
            blocker_started.set()

        page_cdp = _FakeCdpSession(
            lambda m, _p, _s: (
                {"targetInfo": {"targetId": "T-QCLOSE", "browserContextId": "CTX-1"}}
                if m == "Target.getTargetInfo"
                else {}
            )
        )
        close_listeners: list[Callable[..., Any]] = []

        class _Ctx:
            @property
            def browser(self) -> None:
                return None

            async def new_cdp_session(self, page: object) -> _FakeCdpSession:
                del page
                return page_cdp

        class _Page:
            @property
            def context(self) -> _Ctx:
                return _Ctx()

            def on(self, event: str, listener: Callable[..., Any]) -> None:
                if event == "close":
                    close_listeners.append(listener)

            def remove_listener(self, event: str, listener: Callable[..., Any]) -> None:
                if event == "close" and listener in close_listeners:
                    close_listeners.remove(listener)

        async with anyio.create_task_group() as tg:
            tg.start_soon(_run_blocker)
            tg.start_soon(_read_blocker)
            await blocker_started.wait()

            async def _close_page_soon() -> None:
                for _ in range(10):
                    await anyio.lowlevel.checkpoint()
                for listener in tuple(close_listeners):
                    listener()

            tg.start_soon(_close_page_soon)
            # Must fail fast with ClosedError BEFORE blocker is answered.
            with anyio.fail_after(2.0), pytest.raises(ClosedError):
                await run.borrow(_Page())
            assert page_cdp.detached is True

            # Answer blocker and verify `run.borrow` was never dispatched.
            engine.send_json({"id": blocker_id_box[0], "result": {"keys": []}})

        async def _answer_probe() -> None:
            msg = await engine.next_msg()
            assert msg["method"] == "config.explain"
            engine.send_json({"id": msg["id"], "result": {"keys": []}})

        async with anyio.create_task_group() as tg:
            tg.start_soon(_answer_probe)
            await connection.call("config.explain", ConfigExplainParams())
    finally:
        await engine.aclose()
        if conn_holder:
            with contextlib.suppress(Exception):
                await conn_holder[0].close()

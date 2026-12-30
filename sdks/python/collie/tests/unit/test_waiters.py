"""Unit tests for Python page and locator waiters (ADRs 0080 and 0081).

Exercises `url_matcher_on_wire`, `count_on_wire`, promoted waiter arguments,
`AsyncExchange`/`Exchange`, armed `expect_response`/`expect_request`/
`expect_request_finished`/`expect_event` blocks, `wait_for_event` predicates,
timeouts, WebSocket opening, page close draining, cancellation, and the
`wait_for_timeout` runtime `RemovedError` tombstone across asyncio, Trio, and
the generated sync API (`@three_ways`).
"""

from __future__ import annotations

import asyncio
import json
import re
import threading
from collections import deque
from datetime import timedelta
from typing import TYPE_CHECKING, Any, cast

import anyio
import anyio.to_thread
import pytest
from anyio.abc import ByteStream
from goodfetch_collie import (
    AsyncExchange,
    AsyncResponse,
    ClosedError,
    DeadlineExceededError,
    Exchange,
    PatternUnsupportedError,
    RemovedError,
    Response,
    SettingInvalidError,
)
from goodfetch_collie.testing import async_connect_over, connect_over
from goodfetch_collie_client.generated.handles import AsyncWebSocket, WebSocket
from goodfetch_collie_client.generated.models import ConsoleMessage, Count, UrlMatcher
from goodfetch_collie_client.waiters import count_on_wire, url_matcher_on_wire
from goodfetch_test_support import Way, three_ways

if TYPE_CHECKING:
    from collections.abc import Callable, Mapping, Sequence

_TIMEOUT_SECONDS = 5.0


def _wakeup_for_current_loop(event: anyio.Event) -> Callable[[], None]:
    try:
        loop = asyncio.get_running_loop()
    except RuntimeError:
        import trio
        import trio.lowlevel

        token = trio.lowlevel.current_trio_token()

        def wake_trio() -> None:
            try:
                token.run_sync_soon(event.set)
            except trio.RunFinishedError:
                return

        return wake_trio

    def wake_asyncio() -> None:
        if not loop.is_closed():
            loop.call_soon_threadsafe(event.set)

    return wake_asyncio


class _PlayedEngine(ByteStream):
    """Thread-safe in-memory JSON-RPC peer for `@three_ways` waiter unit tests."""

    def __init__(
        self,
        *,
        timeouts: Sequence[Mapping[str, object]] = (),
        auto_answer: Callable[[_PlayedEngine, Mapping[str, object]], None]
        | None = None,
    ) -> None:
        self.messages: list[Mapping[str, object]] = []
        self._timeouts = list(timeouts)
        self._auto_answer = auto_answer
        self._lock = threading.RLock()
        self._incoming: deque[bytes | None] = deque()
        self._closed = False
        self._recv_wakers: list[Callable[[], None]] = []
        self._read_wakers: list[Callable[[], None]] = []
        self._buf = b""

    def send_json(self, message: Mapping[str, object]) -> None:
        raw = (json.dumps({"jsonrpc": "2.0", **message}) + "\n").encode("utf-8")
        with self._lock:
            if self._closed:
                return
            self._incoming.append(raw)
            wakers = list(self._recv_wakers)
            self._recv_wakers.clear()
        for wake in wakers:
            wake()

    def close_replies(self) -> None:
        with self._lock:
            if self._closed:
                return
            self._closed = True
            self._incoming.append(None)
            wakers = list(self._recv_wakers)
            self._recv_wakers.clear()
        for wake in wakers:
            wake()

    async def until(self, predicate: Callable[[], bool]) -> None:
        with anyio.fail_after(_TIMEOUT_SECONDS):
            while True:
                event = anyio.Event()
                wake = _wakeup_for_current_loop(event)
                with self._lock:
                    if predicate():
                        return
                    self._read_wakers.append(wake)
                await event.wait()

    def snapshot_messages(self) -> list[Mapping[str, object]]:
        with self._lock:
            return list(self.messages)

    def _notify_read(self) -> None:
        with self._lock:
            wakers = list(self._read_wakers)
            self._read_wakers.clear()
        for wake in wakers:
            wake()

    async def receive(self, max_bytes: int = 65536) -> bytes:
        del max_bytes
        while True:
            event = anyio.Event()
            wake = _wakeup_for_current_loop(event)
            with self._lock:
                if self._incoming:
                    chunk = self._incoming.popleft()
                    if chunk is None:
                        raise anyio.EndOfStream
                    return chunk
                if self._closed:
                    raise anyio.EndOfStream
                self._recv_wakers.append(wake)
            await event.wait()

    async def send(self, item: bytes) -> None:
        self._buf += bytes(item)
        while b"\n" in self._buf:
            line, self._buf = self._buf.split(b"\n", 1)
            if not line.strip():
                continue
            parsed = cast("Mapping[str, object]", json.loads(line.decode("utf-8")))
            method = parsed.get("method")
            if method == "hello":
                self.send_json(
                    {
                        "id": parsed["id"],
                        "result": {
                            "protocol_version": "0.1",
                            "product": "collie",
                            "product_version": "0.0.0",
                            "engine_instance": "eng-waiters",
                            "timeouts": self._timeouts,
                        },
                    }
                )
                continue
            if method == "run.start":
                self.send_json(
                    {
                        "id": parsed["id"],
                        "result": {
                            "run_id": "run-1",
                            "lifecycle": "running",
                            "started_as": "new",
                        },
                    }
                )
                continue
            if method == "run.new_page":
                self.send_json(
                    {
                        "id": parsed["id"],
                        "result": {
                            "page_id": "page-1",
                            "session_id": "sess-1",
                        },
                    }
                )
                continue
            if method == "run.abort":
                self.send_json(
                    {
                        "id": parsed["id"],
                        "result": {
                            "run_id": "run-1",
                            "lifecycle": "stopped",
                            "outcome": "stopped",
                        },
                    }
                )
                continue
            with self._lock:
                self.messages.append(parsed)
            if self._auto_answer is not None:
                self._auto_answer(self, parsed)
            self._notify_read()

    async def send_eof(self) -> None:
        self.close_replies()

    async def aclose(self) -> None:
        self.close_replies()


def _sample_exchange(url: str) -> dict[str, object]:
    return {
        "request": {
            "request_id": "req-1",
            "url": url,
            "method": "POST",
            "headers": {"content-type": "application/json"},
            "resource_type": "fetch",
            "is_navigation_request": False,
            "redirect_chain": [],
        },
        "response": {
            "request_id": "req-1",
            "url": url,
            "status": 201,
            "status_text": "Created",
            "headers": {"content-type": "application/json"},
            "from_service_worker": False,
            "redirect_chain": [],
        },
    }


def test_url_matcher_and_count_on_wire_converters() -> None:
    """`url_matcher_on_wire` and `count_on_wire` normalize ergonomic inputs."""
    glob = url_matcher_on_wire("**/api/items")
    assert glob.model_dump(mode="json") == {"kind": "glob", "pattern": "**/api/items"}

    regex = url_matcher_on_wire(re.compile(r"/api/\d+", re.IGNORECASE))
    assert regex.model_dump(mode="json") == {
        "kind": "regex",
        "pattern": r"(?i:/api/\d+)",
    }

    explicit = UrlMatcher.model_validate(
        {"kind": "regex", "pattern": r"^https://example\.test"}
    )
    assert url_matcher_on_wire(explicit) is explicit

    with pytest.raises(PatternUnsupportedError):
        url_matcher_on_wire(re.compile(r"(?=lookahead)"))

    assert count_on_wire(0) == Count(min=0, max=0)
    assert count_on_wire(3) == Count(min=3, max=3)
    assert count_on_wire({"min": 2, "max": 5}) == Count(min=2, max=5)
    assert count_on_wire({"min": 1}) == Count(min=1)
    explicit_count = Count(max=4)
    assert count_on_wire(explicit_count) is explicit_count


@three_ways
async def test_expect_response_arms_before_click_and_returns_exchange(
    way: Way,
) -> None:
    """`expect_response` writes its arming call before the block runs, three ways."""
    waiter_id: list[object] = []

    def respond(engine: _PlayedEngine, msg: Mapping[str, object]) -> None:
        method = msg.get("method")
        if method == "page.wait_for_response":
            waiter_id.append(msg["id"])
        elif method == "locator.click":
            engine.send_json({"id": msg["id"], "result": {}})
            engine.send_json(
                {
                    "id": waiter_id[0],
                    "result": _sample_exchange("https://example.test/submit"),
                }
            )

    engine = _PlayedEngine(auto_answer=respond)

    if way == Way.SYNC:

        def run_sync() -> tuple[str, str, int, bool]:
            with connect_over(engine) as collie:
                with collie.start() as run:
                    page = run.new_page()
                    with page.expect_response(
                        "**/submit", timeout=timedelta(seconds=5)
                    ) as info:
                        page.locator("#submit").click()
                    exchange = info.value
                    assert isinstance(exchange, Exchange)
                    assert isinstance(exchange.response, Response)
                    return (
                        exchange.request.url,
                        exchange.request.method,
                        exchange.response.status,
                        exchange.response.ok,
                    )

        outcome = await anyio.to_thread.run_sync(run_sync)
    else:
        async with async_connect_over(engine) as collie:
            async with await collie.start() as run:
                page = await run.new_page()
                async with page.expect_response(
                    "**/submit", timeout=timedelta(seconds=5)
                ) as info:
                    await page.locator("#submit").click()
                exchange = await info.value
                assert isinstance(exchange, AsyncExchange)
                assert isinstance(exchange.response, AsyncResponse)
                outcome = (
                    exchange.request.url,
                    exchange.request.method,
                    exchange.response.status,
                    exchange.response.ok,
                )

    assert outcome == ("https://example.test/submit", "POST", 201, True)
    seen = engine.snapshot_messages()
    assert [m.get("method") for m in seen[:2]] == [
        "page.wait_for_response",
        "locator.click",
    ]
    assert seen[0]["params"] == {
        "page_id": "page-1",
        "url": {"kind": "glob", "pattern": "**/submit"},
        "timeout": 5000,
    }


@three_ways
async def test_promoted_waiters_and_expect_request_and_finished(way: Way) -> None:
    """Promoted URL/LoadState, `wait_for_count`, and request/finished expects."""
    pending: dict[str, object] = {}

    def respond(engine: _PlayedEngine, msg: Mapping[str, object]) -> None:
        method = msg.get("method")
        if method in (
            "page.wait_for_load_state",
            "page.wait_for_url",
            "locator.wait_for",
        ):
            engine.send_json({"id": msg["id"], "result": {}})
        elif method == "locator.wait_for_count":
            params = cast("Mapping[str, Any]", msg["params"])
            count_val = params["count"].get("min") or 0
            engine.send_json({"id": msg["id"], "result": {"count": count_val}})
        elif method in ("page.wait_for_request", "page.wait_for_request_finished"):
            pending[str(method)] = msg["id"]
        elif method == "locator.click":
            engine.send_json({"id": msg["id"], "result": {}})
            if "page.wait_for_request" in pending:
                req_id = pending.pop("page.wait_for_request")
                engine.send_json(
                    {
                        "id": req_id,
                        "result": _sample_exchange("https://example.test/req")[
                            "request"
                        ],
                    }
                )
            if "page.wait_for_request_finished" in pending:
                fin_id = pending.pop("page.wait_for_request_finished")
                engine.send_json(
                    {
                        "id": fin_id,
                        "result": _sample_exchange("https://example.test/fin"),
                    }
                )

    engine = _PlayedEngine(auto_answer=respond)

    if way == Way.SYNC:

        def run_sync() -> tuple[int, int, str, str]:
            with connect_over(engine) as collie:
                with collie.start() as run:
                    page = run.new_page()
                    page.wait_for_load_state("networkidle", timeout=None)
                    page.wait_for_url(
                        re.compile(r"/done$"), wait_until="domcontentloaded"
                    )
                    c1 = page.locator("li").wait_for_count(4)
                    c2 = page.locator("li").wait_for_count({"min": 2, "max": 6})
                    page.locator("#ready").wait_for(state="attached")
                    with page.expect_request(re.compile(r"/req$")) as req_info:
                        page.locator("#go-req").click()
                    with page.expect_request_finished("**/fin") as fin_info:
                        page.locator("#go-fin").click()
                    assert isinstance(fin_info.value, Exchange)
                    return c1, c2, req_info.value.url, fin_info.value.response.url

        result = await anyio.to_thread.run_sync(run_sync)
    else:
        async with async_connect_over(engine) as collie:
            async with await collie.start() as run:
                page = await run.new_page()
                await page.wait_for_load_state("networkidle", timeout=None)
                await page.wait_for_url(
                    re.compile(r"/done$"), wait_until="domcontentloaded"
                )
                c1 = await page.locator("li").wait_for_count(4)
                c2 = await page.locator("li").wait_for_count({"min": 2, "max": 6})
                await page.locator("#ready").wait_for(state="attached")
                async with page.expect_request(re.compile(r"/req$")) as req_info:
                    await page.locator("#go-req").click()
                async with page.expect_request_finished("**/fin") as fin_info:
                    await page.locator("#go-fin").click()
                fin = await fin_info.value
                assert isinstance(fin, AsyncExchange)
                result = (c1, c2, (await req_info.value).url, fin.response.url)

    assert result == (4, 2, "https://example.test/req", "https://example.test/fin")
    seen = engine.snapshot_messages()
    assert seen[0]["params"] == {
        "page_id": "page-1",
        "state": "networkidle",
        "timeout": None,
    }
    assert seen[1]["params"] == {
        "page_id": "page-1",
        "url": {"kind": "regex", "pattern": "/done$"},
        "wait_until": "domcontentloaded",
    }
    assert seen[2]["params"] == {
        "locator": {"page_id": "page-1", "selector": "li"},
        "count": {"min": 4, "max": 4},
    }
    assert seen[3]["params"] == {
        "locator": {"page_id": "page-1", "selector": "li"},
        "count": {"min": 2, "max": 6},
    }


@three_ways
async def test_expect_event_and_wait_for_event_predicate_websocket_and_cancel(
    way: Way,
) -> None:
    """`expect_event` arms before body, filters, cancels; `websocket` stays live."""
    on_ids: list[object] = []

    def respond(engine: _PlayedEngine, msg: Mapping[str, object]) -> None:
        method = msg.get("method")
        if method == "page.on":
            on_ids.append(msg["id"])
        elif method == "locator.click":
            engine.send_json({"id": msg["id"], "result": {}})
            engine.send_json(
                {
                    "method": "$/events",
                    "params": {
                        "id": on_ids[0],
                        "events": [
                            {
                                "position": 1,
                                "event": "page.console",
                                "data": {"type": "log", "text": "ignored"},
                            },
                            {
                                "position": 2,
                                "event": "page.console",
                                "data": {"type": "info", "text": "ready"},
                            },
                        ],
                    },
                }
            )
        elif method == "$/credit" and len(on_ids) == 2:
            engine.send_json(
                {
                    "method": "$/events",
                    "params": {
                        "id": on_ids[1],
                        "events": [
                            {
                                "position": 1,
                                "event": "page.web_socket",
                                "data": {
                                    "page_id": "page-1",
                                    "web_socket_id": "ws-skip",
                                    "url": "wss://example.test/skip",
                                },
                            },
                            {
                                "position": 2,
                                "event": "web_socket.frame_received",
                                "data": {
                                    "web_socket_id": "ws-skip",
                                    "payload": "ignored-frame",
                                },
                            },
                            {
                                "position": 3,
                                "event": "page.web_socket",
                                "data": {
                                    "page_id": "page-1",
                                    "web_socket_id": "ws-1",
                                    "url": "wss://example.test/live",
                                },
                            },
                        ],
                    },
                }
            )
        elif method == "page.evaluate":
            # Triggered once the caller has registered `ws.on(...)` listeners.
            engine.send_json({"id": msg["id"], "result": {"value": True}})
            engine.send_json(
                {
                    "method": "$/events",
                    "params": {
                        "id": on_ids[1],
                        "events": [
                            {
                                "position": 4,
                                "event": "web_socket.frame_received",
                                "data": {
                                    "web_socket_id": "ws-1",
                                    "payload": "live-frame",
                                },
                            },
                            {
                                "position": 5,
                                "event": "web_socket.close",
                                "data": {"web_socket_id": "ws-1"},
                            },
                        ],
                    },
                }
            )

    engine = _PlayedEngine(auto_answer=respond)

    if way == Way.SYNC:

        def run_sync() -> tuple[str, str, list[str], bool]:
            frames: list[str] = []
            closed = threading.Event()
            with connect_over(engine) as collie:
                with collie.start() as run:
                    page = run.new_page()
                    with page.expect_event(
                        "console", predicate=lambda m: m.text == "ready"
                    ) as info:
                        page.locator("#go").click()
                    ws = page.wait_for_event(
                        "websocket",
                        predicate=lambda s: s.url.endswith("/live"),
                        timeout=None,
                    )
                    assert isinstance(ws, WebSocket)
                    # Must not cancel `page.on` while the matched WebSocket is live.
                    cancels_before = [
                        m
                        for m in engine.snapshot_messages()
                        if m.get("method") == "$/cancel"
                    ]
                    assert len(cancels_before) == 1
                    ws.on("framereceived", lambda frame: frames.append(frame.payload))
                    ws.on("close", lambda _: closed.set())
                    page.evaluate("() => true")
                    assert closed.wait(timeout=_TIMEOUT_SECONDS)
                    return info.value.text, ws.url, frames, True

        outcome = await anyio.to_thread.run_sync(run_sync)
    else:
        frames_async: list[str] = []
        closed_async = anyio.Event()
        async with async_connect_over(engine) as collie:
            async with await collie.start() as run:
                page = await run.new_page()

                async def is_ready(msg: ConsoleMessage) -> bool:
                    await anyio.lowlevel.checkpoint()
                    return msg.text == "ready"

                async with page.expect_event("console", predicate=is_ready) as info:
                    await page.locator("#go").click()
                msg = await info.value
                ws = await page.wait_for_event(
                    "websocket",
                    predicate=lambda s: s.url.endswith("/live"),
                    timeout=None,
                )
                assert isinstance(ws, AsyncWebSocket)
                await anyio.lowlevel.checkpoint()
                cancels_before = [
                    m
                    for m in engine.snapshot_messages()
                    if m.get("method") == "$/cancel"
                ]
                assert len(cancels_before) == 1
                ws.on(
                    "framereceived",
                    lambda frame: frames_async.append(frame.payload),
                )
                ws.on("close", lambda _: closed_async.set())
                await page.evaluate("() => true")
                with anyio.fail_after(_TIMEOUT_SECONDS):
                    await closed_async.wait()
                outcome = (msg.text, ws.url, frames_async, True)

    assert outcome == ("ready", "wss://example.test/live", ["live-frame"], True)
    await engine.until(
        lambda: (
            sum(1 for m in engine.snapshot_messages() if m.get("method") == "$/cancel")
            >= 2
        )
    )
    seen = engine.snapshot_messages()
    methods = [m.get("method") for m in seen]
    assert methods[:3] == ["page.on", "$/credit", "locator.click"]


@pytest.mark.parametrize("anyio_backend", ["asyncio", "trio"])
async def test_wait_for_event_grant_first_error_never_leaks_exception_group(
    anyio_backend: str,
) -> None:
    """`$/credit` error in `grant_first` raises `ClosedError`, not `ExceptionGroup`."""
    del anyio_backend
    engine = _PlayedEngine()
    async with async_connect_over(engine) as collie:
        async with await collie.start() as run:
            page = await run.new_page()
            connection = cast("Any", page)._host._connection

            async def failing_notify(method: str, params: Mapping[str, object]) -> None:
                del params
                if method == "$/credit":
                    raise ClosedError("connection closed before credit grant")

            original_notify = connection.notify
            connection.notify = failing_notify
            try:
                for event_name in ("console", "websocket"):
                    try:
                        await page.wait_for_event(cast("Any", event_name))
                        pytest.fail(f"expected ClosedError for {event_name}")
                    except BaseException as exc:
                        assert not isinstance(exc, BaseExceptionGroup), (
                            f"leaked ExceptionGroup for {event_name}: {exc!r}"
                        )
                        assert isinstance(exc, ClosedError)
            finally:
                connection.notify = original_notify


def test_sync_expect_on_closed_page_and_start_armed_race_never_enter_body() -> None:
    """Sync `expect_*` and `start_armed` raise pre-arm errors before block body."""

    def respond(engine: _PlayedEngine, msg: Mapping[str, object]) -> None:
        if msg.get("method") == "page.close":
            engine.send_json({"id": msg["id"], "result": {}})

    engine = _PlayedEngine(auto_answer=respond)
    entered_body = False

    with connect_over(engine) as collie:
        with collie.start() as run:
            page = run.new_page()
            page.close()

            with pytest.raises(ClosedError):
                with page.expect_response("**/submit"):
                    entered_body = True
            assert not entered_body

            with pytest.raises(ClosedError):
                with page.expect_event("console"):
                    entered_body = True
            assert not entered_body

            # Stress PrivateLoop.start_armed directly: even when `fn` raises
            # before `mark_armed`, `start_armed` must await the future and
            # raise immediately rather than racing `armed.set()` vs `future.done()`.
            loop = cast("Any", page)._host.loop
            for _ in range(50):

                async def fail_before_arm(on_armed: Callable[[], None]) -> object:
                    del on_armed
                    raise ClosedError("pre-arm failure")

                with pytest.raises(ClosedError, match="pre-arm failure"):
                    loop.start_armed(fail_before_arm)


@three_ways
async def test_wait_for_event_errors_close_drain_and_wait_for_timeout_tombstone(
    way: Way,
) -> None:
    """Zero timeout, deadline expiry, close draining, body cancel, and tombstone."""
    on_ids: list[object] = []

    def respond(engine: _PlayedEngine, msg: Mapping[str, object]) -> None:
        method = msg.get("method")
        if method == "page.on":
            on_ids.append(msg["id"])
        elif method == "$/credit" and len(on_ids) == 2:
            # Second page.on: emit page.close then answer page.on immediately.
            engine.send_json(
                {
                    "method": "$/events",
                    "params": {
                        "id": on_ids[1],
                        "events": [
                            {
                                "position": 1,
                                "event": "page.close",
                                "data": {"page_id": "page-1"},
                            }
                        ],
                    },
                }
            )
            engine.send_json({"id": on_ids[1], "result": {}})
        elif method == "$/credit" and len(on_ids) == 3:
            # Third page.on: page closes without emitting matching event.
            engine.send_json({"id": on_ids[2], "result": {}})

    engine = _PlayedEngine(auto_answer=respond)

    if way == Way.SYNC:

        def run_sync() -> None:
            with connect_over(engine) as collie:
                with collie.start() as run:
                    page = run.new_page()

                    with pytest.raises(SettingInvalidError) as zero_err:
                        page.wait_for_event("console", timeout=timedelta(0))
                    assert zero_err.value.limit is not None
                    assert zero_err.value.limit.key == "timeout.wait"

                    with pytest.raises(DeadlineExceededError) as timeout_err:
                        page.wait_for_event(
                            "console", timeout=timedelta(milliseconds=25)
                        )
                    assert timeout_err.value.limit is not None
                    assert timeout_err.value.limit.key == "timeout.wait"
                    assert timeout_err.value.limit.value == 25
                    assert timeout_err.value.details == {
                        "elapsed": timeout_err.value.details["elapsed"],
                        "waited_for": "page.console",
                    }

                    fired = page.wait_for_event("close")
                    assert fired.page_id.root == "page-1"

                    with pytest.raises(ClosedError):
                        page.wait_for_event("console")

                    with pytest.raises(ValueError, match="body boom"):
                        with page.expect_response("**/never"):
                            msg = "body boom"
                            raise ValueError(msg)

                    sent_before = len(engine.snapshot_messages())
                    untyped: Any = page
                    with pytest.raises(RemovedError) as removed_err:
                        untyped.wait_for_timeout(100)
                    assert removed_err.value.code == "removed"
                    assert removed_err.value.group == "program"
                    assert removed_err.value.retryable is False
                    assert removed_err.value.fix is not None
                    assert "expect_response" in removed_err.value.fix
                    assert "time.sleep" in removed_err.value.fix
                    assert len(engine.snapshot_messages()) == sent_before

        await anyio.to_thread.run_sync(run_sync)
    else:
        async with async_connect_over(engine) as collie:
            async with await collie.start() as run:
                page = await run.new_page()

                with pytest.raises(SettingInvalidError) as zero_err:
                    await page.wait_for_event("console", timeout=timedelta(0))
                assert zero_err.value.limit is not None
                assert zero_err.value.limit.key == "timeout.wait"

                with pytest.raises(DeadlineExceededError) as timeout_err:
                    await page.wait_for_event(
                        "console", timeout=timedelta(milliseconds=25)
                    )
                assert timeout_err.value.limit is not None
                assert timeout_err.value.limit.key == "timeout.wait"
                assert timeout_err.value.limit.value == 25
                assert timeout_err.value.details is not None
                assert timeout_err.value.details["waited_for"] == "page.console"

                fired = await page.wait_for_event("close")
                assert fired.page_id.root == "page-1"

                with pytest.raises(ClosedError):
                    await page.wait_for_event("console")

                with pytest.raises(ValueError, match="body boom"):
                    async with page.expect_response("**/never"):
                        msg = "body boom"
                        raise ValueError(msg)

                sent_before = len(engine.snapshot_messages())
                untyped: Any = page
                with pytest.raises(RemovedError) as removed_err:
                    await untyped.wait_for_timeout(100)
                assert removed_err.value.code == "removed"
                assert removed_err.value.group == "program"
                assert removed_err.value.retryable is False
                assert removed_err.value.fix is not None
                assert "expect_response" in removed_err.value.fix
                assert "asyncio.sleep" in removed_err.value.fix
                assert len(engine.snapshot_messages()) == sent_before

    await engine.until(
        lambda: any(
            m.get("method") == "$/cancel" for m in engine.snapshot_messages()[-2:]
        )
    )

"""ClientConnection `run_moved` timeout preservation and Run-scoped `StreamRedirect`.

Exercises real loopback WebSocket peers for redirected Group members alongside
an in-memory primary transport so wire timeout preservation, handshake clamping,
`StreamRedirect` with `after` / `events.resync`, fail-closed single-hop
guardrails, primary relink, and mid-stream re-issue run deterministically.
TypeScript's `client-connection.test.ts` redirect block is its twin.
"""

from __future__ import annotations

import contextlib
import json
import logging
import math
import socket
from datetime import timedelta
from typing import TYPE_CHECKING, cast

import anyio
import pytest
from anyio.abc import ByteStream, Listener, SocketStream
from goodfetch_collie_client._framing import object_members
from goodfetch_collie_client._relink import Reconnect
from goodfetch_collie_client._rpc import CallDeadline
from goodfetch_collie_client.connection import ClientConnection, Reached
from goodfetch_collie_client.generated.connection import (
    PROTOCOL_VERSION,
    WEBSOCKET_SUBPROTOCOL,
)
from goodfetch_collie_client.generated.errors import (
    ERROR_CLASSES,
    CallCancelledError,
    DeadlineExceededError,
    RunMovedError,
)
from goodfetch_collie_client.generated.handles import AsyncPage
from goodfetch_collie_client.generated.models import RunParams
from goodfetch_collie_client.generated.operations import OPERATION_CLASSES
from websockets.frames import Frame, Opcode
from websockets.http11 import Request
from websockets.server import ServerProtocol
from websockets.typing import Subprotocol

if TYPE_CHECKING:
    from collections.abc import Callable, Coroutine, Mapping

    from goodfetch_collie_client.generated.handles import AsyncSession
    from goodfetch_collie_client.run import AsyncRun

_UNLOGGED = logging.Logger("test-redirect-ws")
_UNLOGGED.disabled = True


class _PlayedEngine(ByteStream):
    """In-memory primary transport capturing every JSON-RPC line sent by the Client."""

    def __init__(self) -> None:
        self.written: list[dict[str, object]] = []
        self._arrived = anyio.Event()
        self._replies, self._to_client = anyio.create_memory_object_stream[bytes](
            math.inf
        )
        self._closed = False

    def reply(self, message: Mapping[str, object]) -> None:
        if not self._closed:
            framed = {"jsonrpc": "2.0", **message}
            self._replies.send_nowait((json.dumps(framed) + "\n").encode())

    def end(self) -> None:
        if not self._closed:
            self._closed = True
            self._replies.close()

    async def next_message(self, index: int) -> dict[str, object]:
        while len(self.written) <= index:
            self._arrived = anyio.Event()
            if len(self.written) > index:
                break
            await self._arrived.wait()
        return self.written[index]

    async def next_method(
        self, method: str, *, start: int = 0
    ) -> tuple[int, dict[str, object]]:
        cursor = start
        while True:
            msg = await self.next_message(cursor)
            if msg.get("method") == method:
                return cursor, msg
            cursor += 1

    async def receive(self, max_bytes: int = 65536) -> bytes:
        del max_bytes
        try:
            return await self._to_client.receive()
        except anyio.ClosedResourceError:
            raise anyio.EndOfStream from None

    async def send(self, item: bytes) -> None:
        for line in item.decode().splitlines():
            if line:
                self.written.append(cast("dict[str, object]", json.loads(line)))
        self._arrived.set()

    async def send_eof(self) -> None:
        pass

    async def aclose(self) -> None:
        self.end()
        self._to_client.close()


class _WsPeerHandle:
    """Controls a single accepted WebSocket connection on a loopback test server."""

    def __init__(self, sock: SocketStream, proto: ServerProtocol) -> None:
        self._sock = sock
        self._proto = proto
        self._send_lock = anyio.Lock()

    async def send_json(self, message: Mapping[str, object]) -> None:
        framed = {"jsonrpc": "2.0", **message}
        async with self._send_lock:
            self._proto.send_text(json.dumps(framed).encode())
            data = b"".join(self._proto.data_to_send())
            if data:
                await self._sock.send(data)

    async def close_abruptly(self) -> None:
        with contextlib.suppress(OSError):
            await self._sock.aclose()


class _LoopbackWsServer:
    """Loopback WebSocket server speaking the Goodfetch JSON-RPC subprotocol."""

    def __init__(
        self,
        handler: Callable[
            [dict[str, object], _WsPeerHandle], Coroutine[object, object, None]
        ],
    ) -> None:
        self._handler = handler
        self.closed_connections = 0
        self.accepted_connections = 0
        self._closed_event = anyio.Event()
        self.url = ""
        self._listener: Listener[SocketStream] | None = None
        self._scope = anyio.CancelScope()

    async def wait_closed(self, count: int) -> None:
        while self.closed_connections < count:
            self._closed_event = anyio.Event()
            if self.closed_connections >= count:
                return
            await self._closed_event.wait()

    async def start(self, tg: anyio.abc.TaskGroup) -> None:
        listener = await anyio.create_tcp_listener(local_host="127.0.0.1", local_port=0)
        self._listener = listener
        raw_sock = listener.extra(anyio.abc.SocketAttribute.raw_socket)
        assert isinstance(raw_sock, socket.socket)
        _, port = raw_sock.getsockname()
        self.url = f"ws://127.0.0.1:{port}"
        tg.start_soon(self._serve, listener)

    async def _serve(self, listener: Listener[SocketStream]) -> None:
        with self._scope:
            async with listener:
                await listener.serve(self._handle_client)

    async def _handle_client(self, sock: SocketStream) -> None:
        self.accepted_connections += 1
        proto = ServerProtocol(
            subprotocols=[Subprotocol(WEBSOCKET_SUBPROTOCOL)],
            max_size=None,
            logger=_UNLOGGED,
        )
        peer = _WsPeerHandle(sock, proto)
        try:
            async with sock, anyio.create_task_group() as conn_tg:
                while True:
                    try:
                        chunk = await sock.receive(65536)
                    except (anyio.EndOfStream, anyio.ClosedResourceError, OSError):
                        break
                    if not chunk:
                        break
                    proto.receive_data(chunk)
                    outgoing = b""
                    texts: list[dict[str, object]] = []
                    closed_by_peer = False
                    for event in proto.events_received():
                        if isinstance(event, Request):
                            proto.send_response(proto.accept(event))
                        elif isinstance(event, Frame):
                            if event.opcode is Opcode.TEXT:
                                texts.append(
                                    cast(
                                        "dict[str, object]",
                                        json.loads(bytes(event.data).decode()),
                                    )
                                )
                            elif event.opcode is Opcode.CLOSE:
                                closed_by_peer = True
                    for data in proto.data_to_send():
                        outgoing += data
                    if outgoing:
                        with contextlib.suppress(OSError, anyio.ClosedResourceError):
                            await sock.send(outgoing)
                    for msg in texts:
                        conn_tg.start_soon(self._handler, msg, peer)
                    if closed_by_peer:
                        break
                conn_tg.cancel_scope.cancel()
        finally:
            self.closed_connections += 1
            self._closed_event.set()

    async def stop(self) -> None:
        self._scope.cancel()


def _hello_reply(
    call_id: object,
    *,
    engine_instance: str = "eng-primary",
    max_calls_in_flight: int | None = None,
    timeouts: list[dict[str, object]] | None = None,
) -> dict[str, object]:
    result: dict[str, object] = {
        "protocol_version": PROTOCOL_VERSION,
        "product": "collie",
        "product_version": "0.0.0",
        "engine_instance": engine_instance,
    }
    if max_calls_in_flight is not None:
        result["max_calls_in_flight"] = max_calls_in_flight
    if timeouts is not None:
        result["timeouts"] = timeouts
    return {"id": call_id, "result": result}


def _run_moved_reply(
    call_id: object, url: str, *, run_id: str = "run-1", owner: str = "member-b"
) -> dict[str, object]:
    return {
        "id": call_id,
        "error": {
            "code": -32000,
            "message": "run moved",
            "data": {
                "code": "run_moved",
                "group": "unavailable",
                "retryable": True,
                "run_id": run_id,
                "owner": owner,
                "advertise_url": url,
            },
        },
    }


def _params_of(msg: Mapping[str, object]) -> dict[str, object]:
    params = msg.get("params")
    return cast("dict[str, object]", params) if isinstance(params, dict) else {}


@pytest.mark.anyio
async def test_run_moved_preserves_timeout_clamps_handshake_and_keeps_defaults() -> (
    None
):
    """Exact reduced wire timeout crosses `run_moved` without handshake subtraction."""
    target_received: list[dict[str, object]] = []

    async def handle_target(msg: dict[str, object], peer: _WsPeerHandle) -> None:
        if msg.get("method") == "hello":
            # Delay handshake 80 ms to prove handshake duration is NOT subtracted.
            await anyio.sleep(0.08)
            await peer.send_json(
                _hello_reply(
                    msg["id"],
                    engine_instance="eng-target",
                    timeouts=[
                        {
                            "key": "timeout.navigation",
                            "value": 9_000,
                            "layer": "default",
                        }
                    ],
                )
            )
            return
        target_received.append(msg)
        await peer.send_json(
            {"id": msg["id"], "result": {"run_id": "run-1", "ok": True}}
        )

    async def handle_slow_target(msg: dict[str, object], peer: _WsPeerHandle) -> None:
        del msg, peer
        # Never answers hello so the clamped redirect handshake timeout fires.
        await anyio.sleep(30)

    primary = _PlayedEngine()
    target = _LoopbackWsServer(handle_target)
    slow_target = _LoopbackWsServer(handle_slow_target)

    async with anyio.create_task_group() as servers:
        await target.start(servers)
        await slow_target.start(servers)
        try:
            conn_holder: list[ClientConnection] = []

            async def open_conn() -> None:
                conn_holder.append(
                    await ClientConnection.open(
                        primary,
                        needs="collie",
                        error_classes=ERROR_CLASSES,
                        reached=Reached("remote", None, "ws://127.0.0.1:7900"),
                        connect_timeout=5_000,
                    )
                )

            async with anyio.create_task_group() as open_tg:
                open_tg.start_soon(open_conn)
                hello_req = await primary.next_message(0)
                primary.reply(
                    _hello_reply(
                        hello_req["id"],
                        max_calls_in_flight=1,
                        timeouts=[
                            {
                                "key": "timeout.navigation",
                                "value": 4_000,
                                "layer": "default",
                            }
                        ],
                    )
                )

            connection = conn_holder[0]
            try:
                # 1) Queued explicit timeout reduced on primary -> exact on target;
                #    queued default-timeout call carries no timeout param either way.
                explicit_res: list[object] = []
                default_res: list[object] = []
                primary_reduced: int | None = None

                async def run_blocker() -> None:
                    await connection.raw("run.list", {})

                async def run_explicit() -> None:
                    explicit_res.append(
                        await connection.raw(
                            "run.report", {"run_id": "run-explicit", "timeout": 1_000}
                        )
                    )

                async def run_default() -> None:
                    default_res.append(
                        await connection.call(
                            "run.report",
                            RunParams.model_construct(None, run_id="run-default"),
                            timeout_setting="timeout.navigation",
                        )
                    )

                async with anyio.create_task_group() as call_tg:
                    call_tg.start_soon(run_blocker)
                    blocker_req = await primary.next_message(1)
                    call_tg.start_soon(run_explicit)
                    await anyio.wait_all_tasks_blocked()
                    call_tg.start_soon(run_default)
                    await anyio.wait_all_tasks_blocked()

                    await anyio.sleep(0.15)
                    primary.reply({"id": blocker_req["id"], "result": {"runs": []}})

                    explicit_req = await primary.next_message(2)
                    raw_primary_reduced = _params_of(explicit_req).get("timeout")
                    assert isinstance(raw_primary_reduced, int)
                    primary_reduced = raw_primary_reduced
                    assert 500 <= primary_reduced < 950
                    primary.reply(_run_moved_reply(explicit_req["id"], target.url))

                    default_req = await primary.next_message(3)
                    assert "timeout" not in _params_of(default_req)
                    primary.reply(_run_moved_reply(default_req["id"], target.url))

                assert explicit_res == [{"run_id": "run-1", "ok": True}]
                assert default_res == [{"run_id": "run-1", "ok": True}]
                by_run = {
                    str(_params_of(msg).get("run_id")): _params_of(msg)
                    for msg in target_received
                }
                assert by_run["run-explicit"].get("timeout") == primary_reduced
                assert "timeout" not in by_run["run-default"]

                # 2) Handshake clamped to min(timeout.connect, first_dispatched_ms):
                #    stalled slow_target times out quickly with the reduced bound.
                clamped_errors: list[DeadlineExceededError] = []
                clamped_reduced: int | None = None

                async def run_clamped() -> None:
                    with pytest.raises(DeadlineExceededError) as exc_info:
                        await connection.raw(
                            "run.report", {"run_id": "run-1", "timeout": 220}
                        )
                    clamped_errors.append(exc_info.value)

                started = anyio.current_time()
                async with anyio.create_task_group() as clamp_tg:
                    clamp_tg.start_soon(run_blocker)
                    blocker2 = await primary.next_message(4)
                    clamp_tg.start_soon(run_clamped)
                    await anyio.wait_all_tasks_blocked()

                    await anyio.sleep(0.11)
                    primary.reply({"id": blocker2["id"], "result": {"runs": []}})

                    clamped_req = await primary.next_message(5)
                    raw_clamped_reduced = _params_of(clamped_req).get("timeout")
                    assert isinstance(raw_clamped_reduced, int)
                    clamped_reduced = raw_clamped_reduced
                    assert 1 <= clamped_reduced < 180
                    primary.reply(_run_moved_reply(clamped_req["id"], slow_target.url))

                elapsed = anyio.current_time() - started
                assert elapsed < 2.0
                assert len(clamped_errors) == 1
                assert clamped_errors[0].details.get("waited_for") == "hello"
                assert clamped_errors[0].limit is not None
                assert clamped_errors[0].limit.value == clamped_reduced

                # 3) Refused non-loopback ws:// advertise_url keeps RunMovedError.
                async def run_invalid_url() -> None:
                    with pytest.raises(RunMovedError) as exc_info:
                        await connection.raw("run.report", {"run_id": "run-1"})
                    assert (
                        exc_info.value.details.get("advertise_url")
                        == "ws://10.0.0.5:7700"
                    )

                async with anyio.create_task_group() as inv_tg:
                    inv_tg.start_soon(run_invalid_url)
                    inv_req = await primary.next_message(6)
                    primary.reply(_run_moved_reply(inv_req["id"], "ws://10.0.0.5:7700"))
            finally:
                primary.end()
                with contextlib.suppress(Exception):
                    await connection.close()
        finally:
            await target.stop()
            await slow_target.stop()
            servers.cancel_scope.cancel()


@pytest.mark.anyio
async def test_events_subscribe_stream_redirect_resync_and_guardrails() -> None:
    """Follows single-hop StreamRedirect, carries after, closes WS, fails loops."""
    target_mode = "deliver"
    target_subscribe_params: list[dict[str, object]] = []
    target_credits: list[int] = []
    credit_arrived = anyio.Event()

    async def handle_target(msg: dict[str, object], peer: _WsPeerHandle) -> None:
        method = msg.get("method")
        if method == "hello":
            await peer.send_json(_hello_reply(msg["id"], engine_instance="eng-b"))
            return
        if method == "$/credit":
            credits_val = _params_of(msg).get("credits")
            if isinstance(credits_val, int):
                target_credits.append(credits_val)
                credit_arrived.set()
            return
        if method == "events.subscribe":
            target_subscribe_params.append(_params_of(msg))
            if target_mode == "second-redirect":
                await peer.send_json(
                    {
                        "id": msg["id"],
                        "result": {
                            "redirect": {
                                "owner": "member-c",
                                "url": "ws://127.0.0.1:19999",
                            }
                        },
                    }
                )
                return
            resync_data: dict[str, object] = {}
            await peer.send_json(
                {
                    "method": "$/events",
                    "params": {
                        "id": msg["id"],
                        "events": [
                            {
                                "position": 1,
                                "event": "events.resync",
                                "data": resync_data,
                            },
                            {
                                "position": 2,
                                "event": "session.page",
                                "data": {
                                    "page_id": "page-from-b",
                                    "session_id": "sess-1",
                                    "url": "https://b.test",
                                },
                            },
                        ],
                    },
                }
            )

    primary = _PlayedEngine()
    target = _LoopbackWsServer(handle_target)

    async with anyio.create_task_group() as servers:
        await target.start(servers)
        try:
            conn_holder: list[ClientConnection] = []

            async def open_conn() -> None:
                conn_holder.append(
                    await ClientConnection.open(
                        primary,
                        needs="collie",
                        error_classes=ERROR_CLASSES,
                        reached=Reached("remote", None, "ws://127.0.0.1:7900"),
                        connect_timeout=5_000,
                    )
                )

            async with anyio.create_task_group() as open_tg:
                open_tg.start_soon(open_conn)
                hello_req = await primary.next_message(0)
                primary.reply(_hello_reply(hello_req["id"], engine_instance="eng-a"))

            connection = conn_holder[0]
            try:
                # 1) session.on("page") opens Run-scoped events.subscribe, follows
                #    StreamRedirect with after=eng-a:7, receives resync + page, closes.
                run_holder: list[AsyncRun] = []

                async def start_run() -> None:
                    run_holder.append(await connection.start())

                async with anyio.create_task_group() as start_tg:
                    start_tg.start_soon(start_run)
                    _, start_req = await primary.next_method("run.start")
                    primary.reply(
                        {
                            "id": start_req["id"],
                            "result": {
                                "run_id": "run-sr-1",
                                "lifecycle": "running",
                                "needs": "collie",
                                "started_as": "new",
                            },
                        }
                    )

                run = run_holder[0]
                sess_holder: list[AsyncSession] = []

                async def open_session() -> None:
                    sess_holder.append(await run.new_session())

                async with anyio.create_task_group() as sess_tg:
                    sess_tg.start_soon(open_session)
                    _, sess_req = await primary.next_method("run.new_session")
                    primary.reply(
                        {"id": sess_req["id"], "result": {"session_id": "sess-1"}}
                    )

                session = sess_holder[0]
                seen_pages: list[AsyncPage] = []
                two_pages = anyio.Event()

                def on_page(page: AsyncPage) -> None:
                    seen_pages.append(page)
                    if len(seen_pages) >= 2:
                        two_pages.set()

                sub = session.on("page", on_page)
                sub_idx, primary_sub = await primary.next_method("events.subscribe")
                assert _params_of(primary_sub) == {"run_id": "run-sr-1"}

                # Wait for initial $/credit so credit accounting stays exact.
                await primary.next_method("$/credit", start=sub_idx + 1)
                primary.reply(
                    {
                        "method": "$/events",
                        "params": {
                            "id": primary_sub["id"],
                            "events": [
                                {
                                    "position": 7,
                                    "event": "session.page",
                                    "data": {
                                        "page_id": "page-from-a",
                                        "session_id": "sess-1",
                                        "url": "https://a.test",
                                    },
                                }
                            ],
                        },
                    }
                )
                primary.reply(
                    {
                        "id": primary_sub["id"],
                        "result": {
                            "redirect": {"owner": "member-b", "url": target.url}
                        },
                    }
                )

                with anyio.fail_after(3.0):
                    await two_pages.wait()

                assert len(seen_pages) == 2
                assert all(isinstance(p, AsyncPage) for p in seen_pages)
                assert [
                    p._host.id.root  # pyright: ignore[reportPrivateUsage]
                    for p in seen_pages
                ] == ["page-from-a", "page-from-b"]
                assert target_subscribe_params[0] == {
                    "run_id": "run-sr-1",
                    "after": {"engine_instance": "eng-a", "position": 7},
                }
                # 16 granted - 1 received on primary = 15 outstanding granted on target.
                with anyio.fail_after(1.0):
                    await credit_arrived.wait()
                assert target_credits[0] == 15

                # Closing the last listener closes the temporary redirected WebSocket.
                sub.close()
                with anyio.fail_after(2.0):
                    await target.wait_closed(1)
                assert target.closed_connections >= 1

                # 2) Global events.subscribe {} StreamRedirect fails closed (no dial).
                accepted_before = target.accepted_connections

                async def run_global_redirect() -> None:
                    with pytest.raises(RunMovedError) as exc_info:
                        await connection.stream(
                            "events.subscribe", {}, lambda _m, _p: None
                        )
                    assert exc_info.value.details.get("owner") == "member-b"

                cursor = len(primary.written)
                async with anyio.create_task_group() as glob_tg:
                    glob_tg.start_soon(run_global_redirect)
                    _, glob_req = await primary.next_method(
                        "events.subscribe", start=cursor
                    )
                    primary.reply(
                        {
                            "id": glob_req["id"],
                            "result": {
                                "redirect": {"owner": "member-b", "url": target.url}
                            },
                        }
                    )

                assert target.accepted_connections == accepted_before

                # 3) Second consecutive StreamRedirect fails closed and closes temp WS.
                target_mode = "second-redirect"
                closed_before = target.closed_connections

                async def run_second_redirect() -> None:
                    with pytest.raises(RunMovedError) as exc_info:
                        await connection.stream(
                            "events.subscribe",
                            {"run_id": "run-sr-1"},
                            lambda _m, _p: None,
                        )
                    assert exc_info.value.details.get("owner") == "member-c"

                cursor = len(primary.written)
                async with anyio.create_task_group() as loop_tg:
                    loop_tg.start_soon(run_second_redirect)
                    _, loop_req = await primary.next_method(
                        "events.subscribe", start=cursor
                    )
                    primary.reply(
                        {
                            "id": loop_req["id"],
                            "result": {
                                "redirect": {"owner": "member-b", "url": target.url}
                            },
                        }
                    )

                with anyio.fail_after(2.0):
                    await target.wait_closed(closed_before + 1)
                assert target.accepted_connections == accepted_before + 1

                # 4) Invalid/refused StreamRedirect URL fails closed without dialing.
                async def run_invalid_redirect_url() -> None:
                    with pytest.raises(RunMovedError) as exc_info:
                        await connection.stream(
                            "events.subscribe",
                            {"run_id": "run-sr-1"},
                            lambda _m, _p: None,
                        )
                    assert (
                        exc_info.value.details.get("advertise_url")
                        == "ws://10.0.0.9:7700"
                    )

                cursor = len(primary.written)
                async with anyio.create_task_group() as inv_tg:
                    inv_tg.start_soon(run_invalid_redirect_url)
                    _, inv_req = await primary.next_method(
                        "events.subscribe", start=cursor
                    )
                    primary.reply(
                        {
                            "id": inv_req["id"],
                            "result": {
                                "redirect": {
                                    "owner": "member-bad",
                                    "url": "ws://10.0.0.9:7700",
                                }
                            },
                        }
                    )
                assert target.accepted_connections == accepted_before + 1
            finally:
                primary.end()
                with contextlib.suppress(Exception):
                    await connection.close()
        finally:
            await target.stop()
            servers.cancel_scope.cancel()


@pytest.mark.anyio
async def test_stream_redirect_handshake_timeout_fails_closed() -> None:
    """`timeout.connect` expiry during `StreamRedirect` handshake fails closed."""

    async def handle_stalled(msg: dict[str, object], peer: _WsPeerHandle) -> None:
        del msg, peer
        await anyio.sleep(30)

    primary = _PlayedEngine()
    stalled = _LoopbackWsServer(handle_stalled)

    async with anyio.create_task_group() as servers:
        await stalled.start(servers)
        try:
            conn_holder: list[ClientConnection] = []

            async def open_conn() -> None:
                conn_holder.append(
                    await ClientConnection.open(
                        primary,
                        needs="collie",
                        error_classes=ERROR_CLASSES,
                        reached=Reached("remote", None, "ws://127.0.0.1:7900"),
                        connect_timeout=150,
                    )
                )

            async with anyio.create_task_group() as open_tg:
                open_tg.start_soon(open_conn)
                hello_req = await primary.next_message(0)
                primary.reply(_hello_reply(hello_req["id"], engine_instance="eng-a"))

            connection = conn_holder[0]
            try:
                timed_out: list[DeadlineExceededError] = []

                async def run_sub() -> None:
                    with pytest.raises(DeadlineExceededError) as exc_info:
                        await connection.stream(
                            "events.subscribe",
                            {"run_id": "run-timeout-1"},
                            lambda _m, _p: None,
                        )
                    timed_out.append(exc_info.value)

                async with anyio.create_task_group() as tg:
                    tg.start_soon(run_sub)
                    _, sub_req = await primary.next_method("events.subscribe")
                    primary.reply(
                        {
                            "id": sub_req["id"],
                            "result": {
                                "redirect": {
                                    "owner": "member-slow",
                                    "url": stalled.url,
                                }
                            },
                        }
                    )

                assert len(timed_out) == 1
                assert timed_out[0].details.get("waited_for") == "hello"
            finally:
                primary.end()
                with contextlib.suppress(Exception):
                    await connection.close()
        finally:
            await stalled.stop()
            servers.cancel_scope.cancel()


@pytest.mark.anyio
async def test_redirected_events_reissues_on_primary_after_mid_stream_drop() -> None:
    """Mid-stream drop on redirected WS closes temp WS and re-issues on primary."""
    target_sub_received = anyio.Event()
    target_peer_holder: list[tuple[object, _WsPeerHandle]] = []

    async def handle_target(msg: dict[str, object], peer: _WsPeerHandle) -> None:
        method = msg.get("method")
        if method == "hello":
            await peer.send_json(_hello_reply(msg["id"], engine_instance="eng-target"))
            return
        if method == "events.subscribe":
            target_peer_holder.append((msg["id"], peer))
            target_sub_received.set()

    primary = _PlayedEngine()
    target = _LoopbackWsServer(handle_target)

    async with anyio.create_task_group() as servers:
        await target.start(servers)
        try:
            conn_holder: list[ClientConnection] = []

            async def open_conn() -> None:
                conn_holder.append(
                    await ClientConnection.open(
                        primary,
                        needs="collie",
                        error_classes=ERROR_CLASSES,
                        reached=Reached("remote", None, "ws://127.0.0.1:7900"),
                        connect_timeout=5_000,
                    )
                )

            async with anyio.create_task_group() as open_tg:
                open_tg.start_soon(open_conn)
                hello_req = await primary.next_message(0)
                primary.reply(_hello_reply(hello_req["id"], engine_instance="eng-prim"))

            connection = conn_holder[0]
            try:
                received_positions: list[int] = []
                got_pos9 = anyio.Event()
                sent_ids: list[int] = []
                sent_ready = anyio.Event()

                def on_notified(method: str, params: object) -> None:
                    members = object_members(params)
                    if method != "$/events" or members is None:
                        return
                    raw_events = members.get("events")
                    if not isinstance(raw_events, list):
                        return
                    for item in cast("list[object]", raw_events):
                        ev = object_members(item)
                        pos = None if ev is None else ev.get("position")
                        if isinstance(pos, int):
                            received_positions.append(pos)
                            if pos == 9:
                                got_pos9.set()

                def on_sent(call_id: int) -> None:
                    sent_ids.append(call_id)
                    sent_ready.set()

                async def run_stream() -> None:
                    await connection.stream(
                        "events.subscribe",
                        {"run_id": "run-reissue"},
                        on_notified,
                        sent=on_sent,
                    )

                async with anyio.create_task_group() as tg:
                    tg.start_soon(run_stream)
                    await sent_ready.wait()
                    await connection.notify(
                        "$/credit", {"id": sent_ids[0], "credits": 16}
                    )
                    sub1_idx, sub1 = await primary.next_method("events.subscribe")
                    await primary.next_method("$/credit", start=sub1_idx + 1)

                    # Redirect primary -> target.
                    primary.reply(
                        {
                            "id": sub1["id"],
                            "result": {
                                "redirect": {"owner": "member-b", "url": target.url}
                            },
                        }
                    )

                    with anyio.fail_after(3.0):
                        await target_sub_received.wait()
                    target_call_id, target_peer = target_peer_holder[0]

                    # Deliver event position 9 on target, then drop target abruptly!
                    await target_peer.send_json(
                        {
                            "method": "$/events",
                            "params": {
                                "id": target_call_id,
                                "events": [
                                    {
                                        "position": 9,
                                        "event": "session.page",
                                        "data": {"page_id": "p9"},
                                    }
                                ],
                            },
                        }
                    )
                    with anyio.fail_after(2.0):
                        await got_pos9.wait()

                    cursor = len(primary.written)
                    await target_peer.close_abruptly()

                    # Primary must receive re-issued events.subscribe with run_id,
                    # after=eng-target:9, and 15 remaining credits (16 - 1).
                    re_idx, reissued = await primary.next_method(
                        "events.subscribe", start=cursor
                    )
                    assert _params_of(reissued) == {
                        "run_id": "run-reissue",
                        "after": {"engine_instance": "eng-target", "position": 9},
                    }
                    _, re_credit = await primary.next_method(
                        "$/credit", start=re_idx + 1
                    )
                    assert _params_of(re_credit) == {
                        "id": reissued["id"],
                        "credits": 15,
                    }

                    primary.reply(
                        {
                            "method": "$/events",
                            "params": {
                                "id": reissued["id"],
                                "events": [
                                    {
                                        "position": 10,
                                        "event": "session.page",
                                        "data": {"page_id": "p10"},
                                    }
                                ],
                            },
                        }
                    )
                    primary.reply({"id": reissued["id"], "result": {}})

                assert received_positions == [9, 10]
            finally:
                primary.end()
                with contextlib.suppress(Exception):
                    await connection.close()
        finally:
            await target.stop()
            servers.cancel_scope.cancel()


@pytest.mark.anyio
async def test_primary_relink_preserves_run_id_alongside_after() -> None:
    """Primary relink preserves `run_id` alongside `after`."""
    first = _PlayedEngine()
    second = _PlayedEngine()
    reopen_links = [second]

    async def reopen() -> ByteStream:
        return reopen_links.pop(0)

    conn_holder: list[ClientConnection] = []

    async def open_conn() -> None:
        conn_holder.append(
            await ClientConnection.open(
                first,
                needs="collie",
                error_classes=ERROR_CLASSES,
                reached=Reached("remote", None, "ws://127.0.0.1:7900"),
                connect_timeout=5_000,
                reconnect=Reconnect(
                    operation_classes=OPERATION_CLASSES,
                    reopen=reopen,
                ),
            )
        )

    async with anyio.create_task_group() as open_tg:
        open_tg.start_soon(open_conn)
        hello1 = await first.next_message(0)
        first.reply(_hello_reply(hello1["id"], engine_instance="eng-relink"))

    connection = conn_holder[0]
    try:
        got_pos4 = anyio.Event()
        sent_ids: list[int] = []
        sent_ready = anyio.Event()

        def on_notified(method: str, params: object) -> None:
            members = object_members(params)
            if method != "$/events" or members is None:
                return
            raw_events = members.get("events")
            if not isinstance(raw_events, list):
                return
            for item in cast("list[object]", raw_events):
                ev = object_members(item)
                if ev is not None and ev.get("position") == 4:
                    got_pos4.set()

        def on_sent(call_id: int) -> None:
            sent_ids.append(call_id)
            sent_ready.set()

        async def run_sub() -> None:
            with contextlib.suppress(CallCancelledError):
                await connection.stream(
                    "events.subscribe",
                    {"run_id": "run-relink-1"},
                    on_notified,
                    sent=on_sent,
                )

        async with anyio.create_task_group() as tg:
            tg.start_soon(run_sub)
            await sent_ready.wait()
            await connection.notify("$/credit", {"id": sent_ids[0], "credits": 16})
            sub_idx, sub_req = await first.next_method("events.subscribe")
            await first.next_method("$/credit", start=sub_idx + 1)

            first.reply(
                {
                    "method": "$/events",
                    "params": {
                        "id": sub_req["id"],
                        "events": [
                            {
                                "position": 4,
                                "event": "session.page",
                                "data": {"page_id": "p4"},
                            }
                        ],
                    },
                }
            )
            with anyio.fail_after(2.0):
                await got_pos4.wait()

            # Drop link 1 -> link 2 greets and resumes with run_id + after.
            first.end()
            with anyio.fail_after(3.0):
                hello2 = await second.next_message(0)
            second.reply(_hello_reply(hello2["id"], engine_instance="eng-relink"))

            with anyio.fail_after(3.0):
                _, resumed_req = await second.next_method("events.subscribe", start=1)
            assert _params_of(resumed_req) == {
                "run_id": "run-relink-1",
                "after": {"engine_instance": "eng-relink", "position": 4},
            }
            second.reply({"id": resumed_req["id"], "result": {}})
    finally:
        first.end()
        second.end()
        with contextlib.suppress(Exception):
            await connection.close()


@pytest.mark.anyio
async def test_connection_close_cancels_active_redirected_events_stream() -> None:
    """Closing the Connection aborts an active redirected `events.subscribe` cleanly."""
    target_subscribed = anyio.Event()

    async def handle_target(msg: dict[str, object], peer: _WsPeerHandle) -> None:
        if msg.get("method") == "hello":
            await peer.send_json(_hello_reply(msg["id"], engine_instance="eng-b"))
            return
        if msg.get("method") == "events.subscribe":
            target_subscribed.set()

    primary = _PlayedEngine()
    target = _LoopbackWsServer(handle_target)

    async with anyio.create_task_group() as servers:
        await target.start(servers)
        try:
            conn_holder: list[ClientConnection] = []

            async def open_conn() -> None:
                conn_holder.append(
                    await ClientConnection.open(
                        primary,
                        needs="collie",
                        error_classes=ERROR_CLASSES,
                        reached=Reached("remote", None, "ws://127.0.0.1:7900"),
                        connect_timeout=5_000,
                    )
                )

            async with anyio.create_task_group() as open_tg:
                open_tg.start_soon(open_conn)
                hello_req = await primary.next_message(0)
                primary.reply(_hello_reply(hello_req["id"], engine_instance="eng-a"))

            connection = conn_holder[0]
            caught: list[CallCancelledError] = []

            async def run_redirected() -> None:
                with pytest.raises(CallCancelledError) as exc_info:
                    await connection.stream(
                        "events.subscribe",
                        {"run_id": "run-close-1"},
                        lambda _m, _p: None,
                    )
                caught.append(exc_info.value)

            async with anyio.create_task_group() as tg:
                tg.start_soon(run_redirected)
                _, sub_req = await primary.next_method("events.subscribe")
                primary.reply(
                    {
                        "id": sub_req["id"],
                        "result": {
                            "redirect": {"owner": "member-b", "url": target.url}
                        },
                    }
                )
                with anyio.fail_after(3.0):
                    await target_subscribed.wait()

                primary.end()
                await connection.close()

            assert len(caught) == 1
            assert caught[0].code == "call_cancelled"
            with anyio.fail_after(2.0):
                await target.wait_closed(1)
            assert target.closed_connections >= 1
        finally:
            await target.stop()
            servers.cancel_scope.cancel()


@pytest.mark.anyio
async def test_client_kept_dispatch_timeout_budget_and_expiry() -> None:
    """Client-kept `dispatch_timeout` carries remaining budget across `run_moved`."""
    received_params: list[dict[str, object]] = []
    target_mode = "slow"

    async def handle_target(msg: dict[str, object], peer: _WsPeerHandle) -> None:
        method = msg.get("method")
        if method == "hello":
            await peer.send_json(_hello_reply(msg["id"], engine_instance="eng-b"))
            return
        if method == "run.start":
            received_params.append(dict(_params_of(msg)))
            if target_mode == "slow":
                await anyio.sleep(2.0)
            else:
                await peer.send_json(
                    {
                        "id": msg["id"],
                        "result": {
                            "run_id": "run-dispatch-ok",
                            "lifecycle": "running",
                            "needs": "collie",
                            "started_as": "new",
                        },
                    }
                )

    primary = _PlayedEngine()
    target = _LoopbackWsServer(handle_target)

    async with anyio.create_task_group() as servers:
        await target.start(servers)
        try:
            conn_holder: list[ClientConnection] = []

            async def open_conn() -> None:
                conn_holder.append(
                    await ClientConnection.open(
                        primary,
                        needs="collie",
                        error_classes=ERROR_CLASSES,
                        reached=Reached("remote", None, "ws://127.0.0.1:7900"),
                        connect_timeout=5_000,
                    )
                )

            async with anyio.create_task_group() as open_tg:
                open_tg.start_soon(open_conn)
                hello_req = await primary.next_message(0)
                primary.reply(_hello_reply(hello_req["id"], engine_instance="eng-a"))

            connection = conn_holder[0]
            try:
                # 1) Partially elapsed `dispatch_timeout` (250 ms; 100 ms on primary)
                #    carries remaining ~150 ms without adding `timeout` to wire params,
                #    so a stalled target fails well before a reset 250 ms budget.
                started_at = anyio.current_time()

                async def run_partial() -> None:
                    with pytest.raises(DeadlineExceededError):
                        await connection.start(
                            dispatch_timeout=timedelta(milliseconds=250)
                        )

                cursor = len(primary.written)
                async with anyio.create_task_group() as tg1:
                    tg1.start_soon(run_partial)
                    _, start_req = await primary.next_method("run.start", start=cursor)
                    await anyio.sleep(0.10)
                    primary.reply(
                        {
                            "id": start_req["id"],
                            "error": {
                                "code": -32000,
                                "message": "run moved",
                                "data": {
                                    "code": "run_moved",
                                    "group": "unavailable",
                                    "retryable": True,
                                    "run_id": "run-1",
                                    "owner": "member-b",
                                    "advertise_url": target.url,
                                },
                            },
                        }
                    )
                elapsed = anyio.current_time() - started_at
                assert elapsed < 0.45, (
                    f"expected remaining budget expiry, got {elapsed:.3f}s"
                )
                assert len(received_params) == 1
                assert "timeout" not in received_params[0]
                accepted_after_partial = target.accepted_connections

                # 2) Already-expired `dispatch_timeout` fails closed with zero dials.
                async def run_expired() -> None:
                    with pytest.raises(DeadlineExceededError):
                        await connection._follow_run_moved(  # pyright: ignore[reportPrivateUsage]
                            target.url,
                            "run.start",
                            {},
                            deadline=CallDeadline(
                                key="timeout.run",
                                value=80,
                                rewrite_timeout_param=False,
                            ),
                            client_expires_at=anyio.current_time() - 0.01,
                            original=RunMovedError(
                                "run moved",
                                details={
                                    "run_id": "run-1",
                                    "owner": "member-b",
                                    "advertise_url": target.url,
                                },
                            ),
                        )

                await run_expired()
                assert target.accepted_connections == accepted_after_partial
            finally:
                primary.end()
                with contextlib.suppress(Exception):
                    await connection.close()
        finally:
            await target.stop()
            servers.cancel_scope.cancel()


@pytest.mark.anyio
async def test_connection_close_cancels_in_flight_redirect_dial() -> None:
    """`ClientConnection.close()` cancels a redirect dial/`hello` immediately."""
    hello_received = anyio.Event()

    async def handle_stalled(msg: dict[str, object], peer: _WsPeerHandle) -> None:
        del peer
        if msg.get("method") == "hello":
            hello_received.set()
            await anyio.sleep(30)

    primary = _PlayedEngine()
    stalled = _LoopbackWsServer(handle_stalled)

    async with anyio.create_task_group() as servers:
        await stalled.start(servers)
        try:
            conn_holder: list[ClientConnection] = []

            async def open_conn() -> None:
                conn_holder.append(
                    await ClientConnection.open(
                        primary,
                        needs="collie",
                        error_classes=ERROR_CLASSES,
                        reached=Reached("remote", None, "ws://127.0.0.1:7900"),
                        connect_timeout=30_000,
                    )
                )

            async with anyio.create_task_group() as open_tg:
                open_tg.start_soon(open_conn)
                hello_req = await primary.next_message(0)
                primary.reply(_hello_reply(hello_req["id"], engine_instance="eng-a"))

            connection = conn_holder[0]
            caught: list[CallCancelledError] = []

            async def run_sub() -> None:
                with pytest.raises(CallCancelledError) as exc_info:
                    await connection.stream(
                        "events.subscribe",
                        {"run_id": "run-close-dial"},
                        lambda _m, _p: None,
                    )
                caught.append(exc_info.value)

            started_at = anyio.current_time()
            async with anyio.create_task_group() as tg:
                tg.start_soon(run_sub)
                _, sub_req = await primary.next_method("events.subscribe")
                primary.reply(
                    {
                        "id": sub_req["id"],
                        "result": {
                            "redirect": {"owner": "member-slow", "url": stalled.url}
                        },
                    }
                )
                with anyio.fail_after(3.0):
                    await hello_received.wait()

                primary.end()
                await connection.close()

            elapsed = anyio.current_time() - started_at
            assert elapsed < 3.0, f"close() waited on redirect dial ({elapsed:.3f}s)"
            assert len(caught) == 1
            assert caught[0].code == "call_cancelled"
        finally:
            await stalled.stop()
            servers.cancel_scope.cancel()

"""Remote `BodyHandle` streaming via `page.body` across async and sync (ADR 0024).

Verifies strict Connection-locality dispatch (`engine.kind == "remote"` vs
`attached`/local `daemon`), credit-paced multi-chunk `page.body` streaming,
`timeout.wait` bounding (including across a single-hop `run_moved` redirect),
incremental chunk bounds and immediate `$/cancel`, final size and SHA-256
verification, `body_unavailable` vs raw `body_not_found` parity, and
`text()`/`json()` decoding across asyncio, Trio, and sync (`PrivateLoop`).
"""

from __future__ import annotations

import base64
import contextlib
import hashlib
import json
import logging
import socket
import threading
from typing import TYPE_CHECKING, cast

import anyio
import pytest
from anyio.abc import ByteStream, Listener, SocketStream
from goodfetch_collie_client._file_saving import CHUNKS_AHEAD
from goodfetch_collie_client.connection import (
    ATTACHED_ELSEWHERE,
    ClientConnection,
    Reached,
)
from goodfetch_collie_client.generated.connection import (
    PROTOCOL_VERSION,
    WEBSOCKET_SUBPROTOCOL,
)
from goodfetch_collie_client.generated.errors import (
    ERROR_CLASSES,
    BodyNotFoundError,
    BodyUnavailableError,
    DeadlineExceededError,
    RunMovedError,
)
from goodfetch_collie_client.generated.models import (
    PageBodyParams,
    PageId,
    PageResponse,
    Product,
    RunId,
)
from goodfetch_collie_client.portal import PrivateLoop
from goodfetch_collie_client.response import AsyncResponse
from goodfetch_collie_client.run import Run
from websockets.frames import Frame, Opcode
from websockets.http11 import Request
from websockets.server import ServerProtocol
from websockets.typing import Subprotocol

if TYPE_CHECKING:
    from collections.abc import Awaitable, Callable, Coroutine, Mapping
    from pathlib import Path

    from goodfetch_collie_client.handle import AsyncHandleHost

pytestmark = pytest.mark.anyio

LOCAL_DAEMON = Reached("daemon", "/tmp/goodfetch-home", "/tmp/goodfetch.sock")
REMOTE_DAEMON = Reached("remote", None, "ws://127.0.0.1:7900")
SHIFT_JIS_BYTES = bytes([0x93, 0xFA, 0x96, 0x7B, 0x8C, 0xEA])

_UNLOGGED = logging.Logger("test-response-body-ws")
_UNLOGGED.disabled = True


@pytest.fixture(params=["asyncio", "trio"])
def anyio_backend(request: pytest.FixtureRequest) -> str:
    """Runs every async test on both asyncio and Trio (ADR 0081)."""
    return str(request.param)


class _PlayedEngine(ByteStream):
    """In-memory engine transport capturing client messages line-by-line."""

    def __init__(self) -> None:
        self._to_client_send, self._to_client = anyio.create_memory_object_stream[
            bytes
        ](max_buffer_size=1024)
        self._from_client_send, self._from_client = anyio.create_memory_object_stream[
            bytes
        ](max_buffer_size=1024)
        self._pending = b""

    async def receive(self, max_bytes: int = 65536) -> bytes:
        del max_bytes
        return await self._to_client.receive()

    async def send(self, item: bytes) -> None:
        await self._from_client_send.send(item)

    async def send_eof(self) -> None:
        await self._from_client_send.aclose()
        await self._to_client_send.aclose()

    async def aclose(self) -> None:
        await self.send_eof()

    async def next(self) -> dict[str, object]:
        while b"\n" not in self._pending:
            self._pending += await self._from_client.receive()
        line, self._pending = self._pending.split(b"\n", 1)
        return cast("dict[str, object]", json.loads(line))

    async def play(self, message: Mapping[str, object]) -> None:
        await self._to_client_send.send(
            json.dumps({"jsonrpc": "2.0", **message}).encode() + b"\n"
        )


class _WsPeerHandle:
    """Controls an accepted WebSocket peer for single-hop `run_moved` tests."""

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


class _LoopbackWsServer:
    """Loopback WebSocket server speaking the Goodfetch JSON-RPC subprotocol."""

    def __init__(
        self,
        handler: Callable[
            [dict[str, object], _WsPeerHandle], Coroutine[object, object, None]
        ],
    ) -> None:
        self._handler = handler
        self.url = ""
        self._scope = anyio.CancelScope()

    async def start(self, tg: anyio.abc.TaskGroup) -> None:
        listener = await anyio.create_tcp_listener(local_host="127.0.0.1", local_port=0)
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
        proto = ServerProtocol(
            subprotocols=[Subprotocol(WEBSOCKET_SUBPROTOCOL)],
            max_size=None,
            logger=_UNLOGGED,
        )
        peer = _WsPeerHandle(sock, proto)
        async with sock, anyio.create_task_group() as conn_tg:
            while True:
                try:
                    data = await sock.receive(65536)
                except (anyio.EndOfStream, anyio.ClosedResourceError, OSError):
                    break
                if not data:
                    break
                proto.receive_data(data)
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
                outgoing = b"".join(proto.data_to_send())
                if outgoing:
                    with contextlib.suppress(OSError, anyio.ClosedResourceError):
                        await sock.send(outgoing)
                for msg in texts:
                    conn_tg.start_soon(self._handler, msg, peer)
                if closed_by_peer:
                    break
            conn_tg.cancel_scope.cancel()

    async def stop(self) -> None:
        self._scope.cancel()


async def _connected(
    engine: _PlayedEngine,
    *,
    reached: Reached,
    timeouts: list[dict[str, object]] | None = None,
    max_calls_in_flight: int | None = None,
) -> ClientConnection:
    connection: ClientConnection | None = None

    async def open_it() -> None:
        nonlocal connection
        connection = await ClientConnection.open(
            engine,
            needs=Product.collie,
            error_classes=ERROR_CLASSES,
            reached=reached,
            connect_timeout=5_000,
        )

    async with anyio.create_task_group() as group:
        group.start_soon(open_it)
        hello = await engine.next()
        result: dict[str, object] = {
            "protocol_version": PROTOCOL_VERSION,
            "product": "collie",
            "product_version": "0.1.0",
            "engine_instance": "eng-primary",
        }
        if timeouts is not None:
            result["timeouts"] = timeouts
        if max_calls_in_flight is not None:
            result["max_calls_in_flight"] = max_calls_in_flight
        await engine.play({"id": hello["id"], "result": result})

    assert connection is not None
    return connection


def _chunk(call_id: object, offset: int, data: bytes) -> dict[str, object]:
    return {
        "method": "$/chunk",
        "params": {
            "id": call_id,
            "offset": offset,
            "data": base64.b64encode(data).decode(),
        },
    }


def _body_handle(
    path: Path, body: bytes, *, run_id: str = "run-1", encoding: str = "UTF-8"
) -> dict[str, object]:
    return {
        "run_id": run_id,
        "body": hashlib.sha256(body).hexdigest(),
        "path": str(path),
        "size": len(body),
        "encoding": encoding,
    }


def _page_response_wire(request_id: str = "req-1") -> dict[str, object]:
    return {
        "url": "https://example.test/doc",
        "status": 200,
        "status_text": "OK",
        "headers": {},
        "encoding": "UTF-8",
        "request_id": request_id,
        "from_service_worker": False,
    }


def _run_moved_error(call_id: object, url: str) -> dict[str, object]:
    return {
        "id": call_id,
        "error": {
            "code": -32000,
            "message": "run moved to member-b",
            "data": {
                "code": "run_moved",
                "group": "unavailable",
                "retryable": True,
                "run_id": "run-1",
                "owner": "member-b",
                "advertise_url": url,
            },
        },
    }


async def _open_response(
    engine: _PlayedEngine, connection: ClientConnection
) -> AsyncResponse:
    response_holder: list[AsyncResponse] = []

    async def drive() -> None:
        run = await connection.start()
        page = await run.new_page()
        response = await page.request("https://example.test/doc")
        response_holder.append(response)

    async with anyio.create_task_group() as group:
        group.start_soon(drive)
        start_call = await engine.next()
        await engine.play(
            {
                "id": start_call["id"],
                "result": {
                    "run_id": "run-1",
                    "started_as": "new",
                    "lifecycle": "running",
                    "run_epoch": 1,
                },
            }
        )
        new_page_call = await engine.next()
        await engine.play(
            {
                "id": new_page_call["id"],
                "result": {"page_id": "page-1", "session_id": "sess-1"},
            }
        )
        req_call = await engine.next()
        await engine.play({"id": req_call["id"], "result": _page_response_wire()})

    return response_holder[0]


async def _teardown(engine: _PlayedEngine, connection: ClientConnection) -> None:
    await engine.aclose()
    with contextlib.suppress(Exception):
        await connection.close()


@pytest.mark.parametrize("reached", [ATTACHED_ELSEWHERE, LOCAL_DAEMON])
async def test_local_connections_read_handle_path_with_zero_page_body_rpcs(
    tmp_path: Path, reached: Reached
) -> None:
    """Attached and local Daemon read `handle.path` directly with zero `page.body`."""
    local_bytes = b"local-body-bytes"
    body_path = tmp_path / "local-body"
    body_path.write_bytes(local_bytes)
    engine = _PlayedEngine()
    connection = await _connected(engine, reached=reached)
    try:
        response = await _open_response(engine, connection)
        got: list[bytes] = []

        async def read_it() -> None:
            got.append(await response.body())

        async with anyio.create_task_group() as group:
            group.start_soon(read_it)
            rb_call = await engine.next()
            assert rb_call["method"] == "response.body"
            await engine.play(
                {"id": rb_call["id"], "result": _body_handle(body_path, local_bytes)}
            )

        assert got == [local_bytes]
    finally:
        await _teardown(engine, connection)


async def test_remote_streams_page_body_ignoring_existing_local_file(
    tmp_path: Path,
) -> None:
    """Remote Connection streams `page.body` and never reads a colliding local file."""
    local_decoy = tmp_path / "colliding-body"
    local_decoy.write_bytes(b"SECRET_LOCAL_FILE_CONTENT")

    remote_body = b"remote-part-1|" + b"remote-part-2"
    engine = _PlayedEngine()
    connection = await _connected(engine, reached=REMOTE_DAEMON)
    try:
        response = await _open_response(engine, connection)
        got: list[bytes] = []
        observed_credits: list[int] = []

        async def read_it() -> None:
            got.append(await response.body())

        async with anyio.create_task_group() as group:
            group.start_soon(read_it)
            rb_call = await engine.next()
            assert rb_call["method"] == "response.body"
            await engine.play(
                {"id": rb_call["id"], "result": _body_handle(local_decoy, remote_body)}
            )
            pb_call = await engine.next()
            assert pb_call["method"] == "page.body"
            assert pb_call["params"] == {
                "run_id": "run-1",
                "body": hashlib.sha256(remote_body).hexdigest(),
            }
            init_credit = await engine.next()
            assert init_credit["method"] == "$/credit"
            assert init_credit["params"] == {
                "id": pb_call["id"],
                "credits": CHUNKS_AHEAD,
            }
            await engine.play(_chunk(pb_call["id"], 0, b"remote-part-1|"))
            c1 = await engine.next()
            assert c1["method"] == "$/credit"
            observed_credits.append(
                cast("int", cast("dict[str, object]", c1["params"])["credits"])
            )
            await engine.play(_chunk(pb_call["id"], 14, b"remote-part-2"))
            c2 = await engine.next()
            assert c2["method"] == "$/credit"
            observed_credits.append(
                cast("int", cast("dict[str, object]", c2["params"])["credits"])
            )
            await engine.play(
                {"id": pb_call["id"], "result": {"size": len(remote_body)}}
            )

        assert got == [remote_body]
        assert observed_credits == [1, 1]
    finally:
        await _teardown(engine, connection)


async def test_remote_text_preserves_encoding_and_json_strips_utf8_bom(
    tmp_path: Path,
) -> None:
    """Remote `text()` honors `handle.encoding` and `json()` handles UTF-8 BOM."""
    decoy = tmp_path / "decoy"
    decoy.write_bytes(b"never-read")
    json_bytes = b"\xef\xbb\xbf" + '{"ok":true,"label":"café"}'.encode()
    engine = _PlayedEngine()
    connection = await _connected(engine, reached=REMOTE_DAEMON)
    try:
        response = await _open_response(engine, connection)
        decoded_text: list[str] = []
        decoded_json: list[object] = []

        async def read_text_and_json() -> None:
            decoded_text.append(await response.text())
            decoded_json.append(await response.json())

        async with anyio.create_task_group() as group:
            group.start_soon(read_text_and_json)
            rb1 = await engine.next()
            assert rb1["method"] == "response.body"
            await engine.play(
                {
                    "id": rb1["id"],
                    "result": _body_handle(
                        decoy, SHIFT_JIS_BYTES, encoding="Shift_JIS"
                    ),
                }
            )
            pb1 = await engine.next()
            assert pb1["method"] == "page.body"
            await engine.next()
            await engine.play(_chunk(pb1["id"], 0, SHIFT_JIS_BYTES))
            await engine.next()
            await engine.play(
                {"id": pb1["id"], "result": {"size": len(SHIFT_JIS_BYTES)}}
            )

            rb2 = await engine.next()
            assert rb2["method"] == "response.body"
            await engine.play(
                {
                    "id": rb2["id"],
                    "result": _body_handle(decoy, json_bytes, encoding="windows-1252"),
                }
            )
            pb2 = await engine.next()
            assert pb2["method"] == "page.body"
            await engine.next()
            await engine.play(_chunk(pb2["id"], 0, json_bytes))
            await engine.next()
            await engine.play({"id": pb2["id"], "result": {"size": len(json_bytes)}})

        assert decoded_text == ["日本語"]
        assert decoded_json == [{"ok": True, "label": "café"}]
    finally:
        await _teardown(engine, connection)


async def test_remote_page_body_enforces_timeout_wait_and_cancels(
    tmp_path: Path,
) -> None:
    """`timeout.wait` from `hello.timeouts` bounds `page.body` and sends `$/cancel`."""
    payload = b"slow-remote-body"
    engine = _PlayedEngine()
    connection = await _connected(
        engine,
        reached=REMOTE_DAEMON,
        timeouts=[{"key": "timeout.wait", "value": 80, "layer": "default"}],
    )
    try:
        response = await _open_response(engine, connection)
        caught: list[DeadlineExceededError] = []
        cancel_seen: list[dict[str, object]] = []
        pb_id: list[object] = []

        async def read_it() -> None:
            with pytest.raises(DeadlineExceededError) as exc_info:
                await response.body()
            caught.append(exc_info.value)

        async with anyio.create_task_group() as group:
            group.start_soon(read_it)
            rb = await engine.next()
            await engine.play(
                {"id": rb["id"], "result": _body_handle(tmp_path / "x", payload)}
            )
            pb = await engine.next()
            assert pb["method"] == "page.body"
            pb_id.append(pb["id"])
            assert "timeout" not in cast("dict[str, object]", pb["params"])
            await engine.next()  # initial credits
            # Stall forever until client's timeout.wait fires and cancels.
            msg = await engine.next()
            while msg["method"] != "$/cancel":
                msg = await engine.next()
            cancel_seen.append(msg)

        assert len(caught) == 1
        assert caught[0].limit is not None
        assert caught[0].limit.key == "timeout.wait"
        assert cancel_seen[0]["params"] == {"id": pb_id[0]}
    finally:
        await _teardown(engine, connection)


async def test_remote_page_body_follows_single_hop_run_moved_before_first_chunk(
    tmp_path: Path,
) -> None:
    """Follows single-hop `run_moved` before chunk 1, and fails after chunk 1."""
    payload = b"redirected-body-payload"
    target_credits: list[int] = []

    async def handle_target(msg: dict[str, object], peer: _WsPeerHandle) -> None:
        method = msg.get("method")
        if method == "hello":
            await peer.send_json(
                {
                    "id": msg["id"],
                    "result": {
                        "protocol_version": PROTOCOL_VERSION,
                        "product": "collie",
                        "product_version": "0.1.0",
                        "engine_instance": "eng-target",
                    },
                }
            )
            return
        if method == "$/credit":
            params = cast("dict[str, object]", msg["params"])
            target_credits.append(cast("int", params["credits"]))
            return
        if method == "page.body":
            call_id = msg["id"]
            await peer.send_json(_chunk(call_id, 0, payload[:10]))
            await peer.send_json(_chunk(call_id, 10, payload[10:]))
            await peer.send_json({"id": call_id, "result": {"size": len(payload)}})

    engine = _PlayedEngine()
    target = _LoopbackWsServer(handle_target)
    async with anyio.create_task_group() as servers:
        await target.start(servers)
        connection = await _connected(
            engine,
            reached=REMOTE_DAEMON,
            timeouts=[{"key": "timeout.wait", "value": 4_000, "layer": "default"}],
        )
        try:
            response = await _open_response(engine, connection)
            got: list[bytes] = []

            async def read_redirected() -> None:
                got.append(await response.body())

            # 1) run_moved before first $/chunk -> follows redirect once & succeeds.
            async with anyio.create_task_group() as group:
                group.start_soon(read_redirected)
                rb = await engine.next()
                await engine.play(
                    {"id": rb["id"], "result": _body_handle(tmp_path / "r", payload)}
                )
                pb = await engine.next()
                assert pb["method"] == "page.body"
                await engine.next()  # initial credits on primary
                await engine.play(_run_moved_error(pb["id"], target.url))

            assert got == [payload]
            assert target_credits[0] == CHUNKS_AHEAD

            # 2) run_moved AFTER first $/chunk -> does NOT redirect; raises RunMoved.
            post_chunk_err: list[RunMovedError] = []

            async def read_post_chunk() -> None:
                with pytest.raises(RunMovedError) as exc_info:
                    await response.body()
                post_chunk_err.append(exc_info.value)

            async with anyio.create_task_group() as group:
                group.start_soon(read_post_chunk)
                rb2 = await engine.next()
                await engine.play(
                    {"id": rb2["id"], "result": _body_handle(tmp_path / "r2", payload)}
                )
                pb2 = await engine.next()
                assert pb2["method"] == "page.body"
                await engine.next()  # initial credits
                await engine.play(_chunk(pb2["id"], 0, payload[:5]))
                await engine.next()  # +1 credit
                await engine.play(_run_moved_error(pb2["id"], target.url))

            assert len(post_chunk_err) == 1
        finally:
            await _teardown(engine, connection)
            await target.stop()
            servers.cancel_scope.cancel()


def _bad_chunk_for(kind: str, call_id: object) -> dict[str, object]:
    if kind == "overflow":
        return _chunk(call_id, 0, b"0123456789EXTRA")
    if kind == "offset-gap":
        return _chunk(call_id, 3, b"abc")
    if kind == "invalid-base64":
        return {
            "method": "$/chunk",
            "params": {"id": call_id, "offset": 0, "data": "not!valid!b64"},
        }
    return {
        "method": "$/chunk",
        "params": {"id": call_id, "offset": True, "data": ""},
    }


@pytest.mark.parametrize(
    "bad_kind",
    [
        pytest.param("overflow", id="overflow-past-declared-size"),
        pytest.param("offset-gap", id="offset-gap"),
        pytest.param("invalid-base64", id="invalid-base64"),
        pytest.param("malformed-offset", id="malformed-offset-bool"),
    ],
)
async def test_incremental_chunk_violation_sends_cancel_and_raises_body_unavailable(
    tmp_path: Path,
    bad_kind: str,
) -> None:
    """Overflow, offset gap, invalid Base64, or bad shape sends `$/cancel` at once."""
    expected = b"0123456789"
    engine = _PlayedEngine()
    connection = await _connected(engine, reached=REMOTE_DAEMON)
    try:
        response = await _open_response(engine, connection)
        caught: list[BodyUnavailableError] = []
        cancel_msg: list[dict[str, object]] = []
        pb_id: list[object] = []

        async def read_it() -> None:
            with pytest.raises(BodyUnavailableError) as exc_info:
                await response.body()
            caught.append(exc_info.value)

        async with anyio.create_task_group() as group:
            group.start_soon(read_it)
            rb = await engine.next()
            await engine.play(
                {"id": rb["id"], "result": _body_handle(tmp_path / "b", expected)}
            )
            pb = await engine.next()
            assert pb["method"] == "page.body"
            pb_id.append(pb["id"])
            await engine.next()  # initial credits
            await engine.play(_bad_chunk_for(bad_kind, pb["id"]))
            # Engine does NOT send final result; client must send $/cancel immediately.
            msg = await engine.next()
            while msg["method"] != "$/cancel":
                msg = await engine.next()
            cancel_msg.append(msg)

        assert len(caught) == 1
        assert caught[0].code == "body_unavailable"
        assert cancel_msg[0]["params"] == {"id": pb_id[0]}
    finally:
        await _teardown(engine, connection)


@pytest.mark.parametrize(
    ("non_canonical", "decoded_bytes"),
    [
        pytest.param("AB==", b"\x00", id="two-pad-nonzero-trailing-bits"),
        pytest.param("AAB=", b"\x00\x00", id="one-pad-nonzero-trailing-bits"),
    ],
)
async def test_non_canonical_base64_trailing_bits_sends_cancel_and_fails(
    tmp_path: Path,
    non_canonical: str,
    decoded_bytes: bytes,
) -> None:
    """RFC 4648 §3.5 rejects non-zero trailing Base64 bits even when SHA-256 matches."""
    engine = _PlayedEngine()
    connection = await _connected(engine, reached=REMOTE_DAEMON)
    try:
        response = await _open_response(engine, connection)
        caught: list[BodyUnavailableError] = []
        cancel_msg: list[dict[str, object]] = []
        pb_id: list[object] = []

        async def read_it() -> None:
            with pytest.raises(BodyUnavailableError) as exc_info:
                await response.body()
            caught.append(exc_info.value)

        async with anyio.create_task_group() as group:
            group.start_soon(read_it)
            rb = await engine.next()
            await engine.play(
                {
                    "id": rb["id"],
                    "result": _body_handle(tmp_path / "nc", decoded_bytes),
                }
            )
            pb = await engine.next()
            assert pb["method"] == "page.body"
            pb_id.append(pb["id"])
            await engine.next()  # initial credits
            await engine.play(
                {
                    "method": "$/chunk",
                    "params": {"id": pb["id"], "offset": 0, "data": non_canonical},
                }
            )
            msg = await engine.next()
            while msg["method"] != "$/cancel":
                msg = await engine.next()
            cancel_msg.append(msg)

        assert len(caught) == 1
        assert caught[0].code == "body_unavailable"
        assert cancel_msg[0]["params"] == {"id": pb_id[0]}
    finally:
        await _teardown(engine, connection)


async def test_chunk_error_precedes_concurrent_grant_credits_failure(
    tmp_path: Path,
) -> None:
    """A chunk violation raises `BodyUnavailableError` even if `grant_credits` fails."""
    expected = b"\x00"
    handle_payload = _body_handle(tmp_path / "race", expected)
    notify_entered = anyio.Event()
    release_notify = anyio.Event()

    class _RaceConnection:
        engine = REMOTE_DAEMON

        async def notify(self, method: str, params: Mapping[str, object]) -> None:
            del method, params
            notify_entered.set()
            with anyio.CancelScope(shield=True):
                await release_notify.wait()
            message = "simulated credit notify failure"
            raise RuntimeError(message)

        async def stream(
            self,
            method: str,
            params: Mapping[str, object],
            notified: Callable[[str, object], None],
            *,
            sent: Callable[[int], None] | None = None,
            deadline: object = None,
        ) -> object:
            del method, params, deadline
            assert sent is not None
            sent(1)
            await notify_entered.wait()
            notified("$/chunk", {"id": 1, "offset": 0, "data": "not!valid!b64"})
            release_notify.set()
            await anyio.sleep_forever()
            return None

    class _RaceHost:
        id = PageId("page-race")
        connection = _RaceConnection()

        async def call(
            self, operation: str, params: object, *, timeout_setting: str | None = None
        ) -> object:
            del operation, params, timeout_setting
            return handle_payload

    response = AsyncResponse(
        cast("AsyncHandleHost[PageId]", _RaceHost()),
        PageResponse.model_validate(_page_response_wire()),
    )
    with pytest.raises(BodyUnavailableError) as exc_info:
        await response.body()
    assert exc_info.value.code == "body_unavailable"


@pytest.mark.parametrize(
    ("chunks_to_send", "reported_size", "case_id"),
    [
        pytest.param([b"short"], 10, "truncated-stream", id="truncated"),
        pytest.param([b"0123456789"], 9, "reported-size-mismatch", id="size-mismatch"),
        pytest.param([b"WRONG_BYTE"], 10, "sha256-digest-mismatch", id="sha256"),
    ],
)
async def test_completion_checks_reject_truncation_size_and_sha256_mismatch(
    tmp_path: Path,
    chunks_to_send: list[bytes],
    reported_size: int,
    case_id: str,
) -> None:
    """Truncation, `PageBodyRead.size` mismatch, or SHA-256 mismatch fails."""
    del case_id
    expected = b"0123456789"
    engine = _PlayedEngine()
    connection = await _connected(engine, reached=REMOTE_DAEMON)
    try:
        response = await _open_response(engine, connection)
        caught: list[BodyUnavailableError] = []

        async def read_it() -> None:
            with pytest.raises(BodyUnavailableError) as exc_info:
                await response.body()
            caught.append(exc_info.value)

        async with anyio.create_task_group() as group:
            group.start_soon(read_it)
            rb = await engine.next()
            await engine.play(
                {"id": rb["id"], "result": _body_handle(tmp_path / "c", expected)}
            )
            pb = await engine.next()
            await engine.next()  # initial credits
            offset = 0
            for part in chunks_to_send:
                await engine.play(_chunk(pb["id"], offset, part))
                await engine.next()  # +1 credit
                offset += len(part)
            await engine.play({"id": pb["id"], "result": {"size": reported_size}})

        assert len(caught) == 1
        assert caught[0].code == "body_unavailable"
    finally:
        await _teardown(engine, connection)


async def test_body_not_found_normalized_on_response_but_preserved_on_raw_call(
    tmp_path: Path,
) -> None:
    """`Response` normalizes `body_not_found`; raw `page.body` preserves it."""
    expected = b"missing-on-daemon"
    digest = hashlib.sha256(expected).hexdigest()
    engine = _PlayedEngine()
    connection = await _connected(engine, reached=REMOTE_DAEMON)
    try:
        response = await _open_response(engine, connection)

        fix_text = "Read the response body before the Run folder evicts it."

        def not_found_reply(call_id: object) -> dict[str, object]:
            return {
                "id": call_id,
                "error": {
                    "code": -32000,
                    "message": "body was evicted from run folder",
                    "data": {
                        "code": "body_not_found",
                        "group": "program",
                        "retryable": False,
                        "operation": "page.body",
                        "call_id": "call-body-1",
                        "run_id": "run-1",
                        "fix": fix_text,
                        "body": digest,
                    },
                },
            }

        # 1) Response.body/text/json normalize body_not_found -> body_unavailable.
        for method_name in ("body", "text", "json"):
            caught: list[BodyUnavailableError] = []

            async def call_response(
                name: str = method_name,
                out: list[BodyUnavailableError] = caught,
            ) -> None:
                with pytest.raises(BodyUnavailableError) as exc_info:
                    await getattr(response, name)()
                out.append(exc_info.value)

            async with anyio.create_task_group() as group:
                group.start_soon(call_response)
                rb = await engine.next()
                await engine.play(
                    {"id": rb["id"], "result": _body_handle(tmp_path / "m", expected)}
                )
                pb = await engine.next()
                assert pb["method"] == "page.body"
                await engine.next()  # initial credits
                await engine.play(not_found_reply(pb["id"]))

            assert len(caught) == 1
            assert "body was evicted from run folder" in str(caught[0])
            assert caught[0].operation == "page.body"
            assert caught[0].call_id == "call-body-1"
            assert caught[0].run_id == "run-1"
            assert caught[0].fix == fix_text
            assert isinstance(caught[0].__cause__, BodyNotFoundError)

        # 2) Raw connection.raw / connection.call("page.body") keeps BodyNotFoundError.
        raw_err: list[BodyNotFoundError] = []
        typed_err: list[BodyNotFoundError] = []

        async def call_raw_and_typed() -> None:
            with pytest.raises(BodyNotFoundError) as exc1:
                await connection.raw("page.body", {"run_id": "run-1", "body": digest})
            raw_err.append(exc1.value)
            with pytest.raises(BodyNotFoundError) as exc2:
                await connection.call(
                    "page.body", PageBodyParams(run_id=RunId("run-1"), body=digest)
                )
            typed_err.append(exc2.value)

        async with anyio.create_task_group() as group:
            group.start_soon(call_raw_and_typed)
            raw_pb = await engine.next()
            assert raw_pb["method"] == "page.body"
            await engine.play(not_found_reply(raw_pb["id"]))
            typed_pb = await engine.next()
            assert typed_pb["method"] == "page.body"
            await engine.play(not_found_reply(typed_pb["id"]))

        assert len(raw_err) == 1 and raw_err[0].code == "body_not_found"
        assert len(typed_err) == 1 and typed_err[0].code == "body_not_found"
    finally:
        await _teardown(engine, connection)


def test_sync_response_remote_streams_and_normalizes_errors(tmp_path: Path) -> None:
    """Sync `Response` streams remote `page.body` and normalizes `body_not_found`."""
    decoy = tmp_path / "sync-decoy"
    decoy.write_bytes(b"LOCAL_DECOY")
    remote_body = b"\xef\xbb\xbf" + b'{"sync":42}'
    loop = PrivateLoop()
    try:
        engine = _PlayedEngine()

        async def setup() -> tuple[ClientConnection, Run]:
            conn = await _connected(engine, reached=REMOTE_DAEMON)
            run_holder: list[Run] = []

            async def start_run() -> None:
                async_run = await conn.start()
                run_holder.append(Run(loop, async_run))

            async with anyio.create_task_group() as group:
                group.start_soon(start_run)
                start_call = await engine.next()
                await engine.play(
                    {
                        "id": start_call["id"],
                        "result": {
                            "run_id": "run-sync",
                            "started_as": "new",
                            "lifecycle": "running",
                            "run_epoch": 1,
                        },
                    }
                )
            return conn, run_holder[0]

        conn, sync_run = loop.call(setup)
        driver_errors: list[BaseException] = []

        def run_driver(coro_fn: Callable[[], Awaitable[None]]) -> threading.Thread:
            def target() -> None:
                try:
                    loop.call(coro_fn)
                except BaseException as exc:
                    driver_errors.append(exc)

            thread = threading.Thread(target=target)
            thread.start()
            return thread

        async def drive_remote() -> None:
            np = await engine.next()
            await engine.play(
                {"id": np["id"], "result": {"page_id": "page-s", "session_id": "ss"}}
            )
            rq = await engine.next()
            await engine.play({"id": rq["id"], "result": _page_response_wire("req-s")})
            # 1) Successful multi-chunk JSON read
            rb = await engine.next()
            assert rb["method"] == "response.body"
            await engine.play(
                {
                    "id": rb["id"],
                    "result": _body_handle(
                        decoy, remote_body, run_id="run-sync", encoding="UTF-8"
                    ),
                }
            )
            pb = await engine.next()
            assert pb["method"] == "page.body"
            await engine.next()  # initial credits
            await engine.play(_chunk(pb["id"], 0, remote_body[:6]))
            await engine.next()
            await engine.play(_chunk(pb["id"], 6, remote_body[6:]))
            await engine.next()
            await engine.play({"id": pb["id"], "result": {"size": len(remote_body)}})
            # 2) body_not_found -> BodyUnavailableError
            rb2 = await engine.next()
            await engine.play(
                {
                    "id": rb2["id"],
                    "result": _body_handle(
                        decoy, remote_body, run_id="run-sync", encoding="UTF-8"
                    ),
                }
            )
            pb2 = await engine.next()
            await engine.next()
            await engine.play(
                {
                    "id": pb2["id"],
                    "error": {
                        "code": -32000,
                        "message": "evicted sync body",
                        "data": {
                            "code": "body_not_found",
                            "group": "program",
                            "retryable": False,
                        },
                    },
                }
            )

        thread = run_driver(drive_remote)
        try:
            page = sync_run.new_page()
            response = page.request("https://example.test/doc")
            parsed = response.json()
            with pytest.raises(BodyUnavailableError) as exc_info:
                response.body()
        finally:
            loop.call(engine.aclose)
            thread.join()

        assert not driver_errors
        assert parsed == {"sync": 42}
        assert isinstance(exc_info.value.__cause__, BodyNotFoundError)
        assert "evicted sync body" in str(exc_info.value)
        with contextlib.suppress(Exception):
            loop.call(conn.close)
    finally:
        loop.stop()

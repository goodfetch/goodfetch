"""The protocol over WebSocket to an Exposed Daemon, on an in-memory wire.

The Collie tests reach the Scripted engine's WebSocket; these pin what a
script cannot show: a line read in pieces no longer than `receive` asks for,
and a close that a send stuck on a Daemon reading nothing does not hold back.
"""

from __future__ import annotations

import logging
import tracemalloc

import anyio
import pytest
from anyio.abc import ByteStream
from goodfetch_collie_client._websocket_transport import (
    MAX_MESSAGE_BYTES,
    open_websocket,
)
from goodfetch_collie_client.generated.connection import WEBSOCKET_SUBPROTOCOL
from websockets.exceptions import PayloadTooBig
from websockets.frames import Frame, Opcode
from websockets.http11 import Request
from websockets.server import ServerProtocol
from websockets.typing import Subprotocol

_UNLOGGED = logging.Logger("test-websocket")
_UNLOGGED.disabled = True


class _Daemon(ByteStream):
    """The Client's end of a wire to a Daemon played by websockets' Sans-I/O layer.

    It answers the handshake with the offered subprotocol; `say` queues a
    message to the Client, and while `stuck` is set a send never ends until
    the stream is closed, as on a Daemon that reads nothing.
    """

    def __init__(self) -> None:
        self.protocol = ServerProtocol(
            subprotocols=[Subprotocol(WEBSOCKET_SUBPROTOCOL)],
            max_size=None,
            logger=_UNLOGGED,
        )
        self._to_client, self._from_daemon = anyio.create_memory_object_stream[bytes](
            1024
        )
        self.received_texts: list[bytes] = []
        self.stuck = False
        self._closed = anyio.Event()

    def say(self, text: str) -> None:
        self.protocol.send_text(text.encode())
        self._deliver()

    def say_bytes(self, payload: bytes) -> None:
        self.protocol.send_text(payload)
        self._deliver()

    def say_fragments(self, fragments: list[bytes]) -> None:
        for index, fragment in enumerate(fragments):
            fin = index == len(fragments) - 1
            if index == 0:
                self.protocol.send_text(fragment, fin=fin)
            else:
                self.protocol.send_continuation(fragment, fin=fin)
        self._deliver()

    def _deliver(self) -> None:
        for data in self.protocol.data_to_send():
            if data:
                self._to_client.send_nowait(data)

    async def receive(self, max_bytes: int = 65536) -> bytes:
        del max_bytes
        return await self._from_daemon.receive()

    async def send(self, item: bytes) -> None:
        if self.stuck:
            await self._closed.wait()
            raise anyio.ClosedResourceError
        self.protocol.receive_data(item)
        for event in self.protocol.events_received():
            if isinstance(event, Request):
                self.protocol.send_response(self.protocol.accept(event))
            elif isinstance(event, Frame) and event.opcode is Opcode.TEXT:
                self.received_texts.append(bytes(event.data))
        self._deliver()

    async def send_eof(self) -> None:
        pass

    async def aclose(self) -> None:
        self._closed.set()
        await self._to_client.aclose()


@pytest.mark.anyio
async def test_reads_a_message_in_pieces_no_longer_than_asked() -> None:
    """The rest of the line waits for the next `receive`."""
    daemon = _Daemon()
    stream = await open_websocket(
        daemon, "ws://127.0.0.1:7700", origin="http://127.0.0.1:7700"
    )
    assert stream is not None

    daemon.say('{"id":1}')
    pieces = [await stream.receive(3) for _ in range(3)]

    assert pieces == [b'{"i', b'd":', b"1}\n"]


@pytest.mark.anyio
async def test_closes_at_once_while_a_send_is_stuck_on_a_daemon_reading_nothing() -> (
    None
):
    """`send_eof` returns, and `aclose` then ends the stuck send."""
    daemon = _Daemon()
    stream = await open_websocket(
        daemon, "ws://127.0.0.1:7700", origin="http://127.0.0.1:7700"
    )
    assert stream is not None
    daemon.stuck = True

    async with anyio.create_task_group() as tasks:

        async def stuck_send() -> None:
            with pytest.raises(anyio.ClosedResourceError):
                await stream.send(b'{"id":1}\n')

        tasks.start_soon(stuck_send)
        await anyio.wait_all_tasks_blocked()
        with anyio.fail_after(1):
            await stream.send_eof()
        await stream.aclose()


@pytest.mark.anyio
async def test_receives_large_message_across_many_chunks_without_suffix_copying() -> (
    None
):
    """Draining a large message in chunks uses linear time and bounded memory."""
    daemon = _Daemon()
    stream = await open_websocket(
        daemon, "ws://127.0.0.1:7700", origin="http://127.0.0.1:7700"
    )
    assert stream is not None

    # 2 MiB message drained in 4 KiB chunks (513 chunks).
    payload = b"a" * (2 * 1024 * 1024)
    daemon.say_bytes(payload)

    tracemalloc.start()
    try:
        chunks: list[bytes] = []
        expected_len = len(payload) + 1
        received_len = 0
        while received_len < expected_len:
            chunk = await stream.receive(4096)
            assert len(chunk) <= 4096
            chunks.append(chunk)
            received_len += len(chunk)
        _, peak = tracemalloc.get_traced_memory()
    finally:
        tracemalloc.stop()

    assert b"".join(chunks) == payload + b"\n"
    # Linear memory: input payload + line + returned chunks, no suffix copies.
    assert peak < 12 * 1024 * 1024


@pytest.mark.anyio
async def test_send_handles_many_partial_chunks_and_multiple_lines() -> None:
    """Multi-chunk partial writes and multi-line chunks frame into exact messages."""
    daemon = _Daemon()
    stream = await open_websocket(
        daemon, "ws://127.0.0.1:7700", origin="http://127.0.0.1:7700"
    )
    assert stream is not None

    # Send a large message across 512 partial chunks before its terminating line feed,
    # followed by two lines in one chunk and a split trailing line.
    part = b"x" * 1024
    for _ in range(512):
        await stream.send(part)
    await stream.send(b'\n{"id":2}\n{"id":3')
    await stream.send(b"}\n")

    assert daemon.received_texts == [
        part * 512,
        b'{"id":2}',
        b'{"id":3}',
    ]


@pytest.mark.anyio
async def test_open_websocket_enforces_default_16_mib_max_message_size() -> None:
    """`open_websocket` bounds inbound reassembly to the 16 MiB protocol ceiling."""
    assert MAX_MESSAGE_BYTES == 16 * 1024 * 1024
    daemon = _Daemon()
    stream = await open_websocket(
        daemon, "ws://127.0.0.1:7700", origin="http://127.0.0.1:7700"
    )
    assert stream is not None

    daemon.say_bytes(b"z" * (MAX_MESSAGE_BYTES + 1))
    with pytest.raises(anyio.BrokenResourceError) as exc_info:
        await stream.receive(65536)
    assert isinstance(exc_info.value.__cause__, PayloadTooBig)


@pytest.mark.anyio
async def test_inbound_message_exceeding_max_size_fails_with_broken_resource() -> None:
    """Single-frame and fragmented messages past `max_message_bytes` are refused."""
    daemon = _Daemon()
    stream = await open_websocket(
        daemon,
        "ws://127.0.0.1:7700",
        origin="http://127.0.0.1:7700",
        max_message_bytes=128,
    )
    assert stream is not None

    # Exact ceiling succeeds.
    exact = b"x" * 128
    daemon.say_bytes(exact)
    assert await stream.receive(256) == exact + b"\n"

    # Single frame past ceiling fails.
    daemon.say_bytes(b"y" * 129)
    with pytest.raises(anyio.BrokenResourceError) as exc_info:
        await stream.receive(256)
    assert isinstance(exc_info.value.__cause__, PayloadTooBig)

    # Fragmented frames whose sum exceeds ceiling also fail.
    daemon_frag = _Daemon()
    stream_frag = await open_websocket(
        daemon_frag,
        "ws://127.0.0.1:7700",
        origin="http://127.0.0.1:7700",
        max_message_bytes=128,
    )
    assert stream_frag is not None
    daemon_frag.say_fragments([b"a" * 80, b"b" * 49])
    with pytest.raises(anyio.BrokenResourceError) as frag_exc:
        await stream_frag.receive(256)
    assert isinstance(frag_exc.value.__cause__, PayloadTooBig)

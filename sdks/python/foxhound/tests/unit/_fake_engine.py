"""Shared in-memory JSON-RPC `ByteStream` fake engines for Foxhound unit tests."""

from __future__ import annotations

import json
from typing import TYPE_CHECKING, Any, cast

import anyio
from anyio.abc import ByteStream
from goodfetch_collie_client.connection import ClientConnection, Reached
from goodfetch_collie_client.generated.errors import ERROR_CLASSES
from goodfetch_collie_client.generated.models import Product
from goodfetch_test_support import PlayedMessage

if TYPE_CHECKING:
    from collections.abc import Callable, Mapping

DEFAULT_ENGINE_INSTANCE = "01J0000000000000000000000"


def foxhound_hello_result(
    *,
    product: str = "foxhound",
    product_version: str = "0.0.0",
    engine_instance: str = DEFAULT_ENGINE_INSTANCE,
    extra: Mapping[str, object] | None = None,
) -> dict[str, object]:
    """Builds a standard JSON-RPC `hello` result payload."""
    result: dict[str, object] = {
        "protocol_version": "0.1",
        "product": product,
        "product_version": product_version,
        "engine_instance": engine_instance,
        "resolved_settings": [],
    }
    if extra is not None:
        result.update(extra)
    return result


def crawl_started_result(
    run_id: str,
    *,
    seeds: list[object] | None = None,
    extra: Mapping[str, object] | None = None,
) -> dict[str, object]:
    """Builds a standard JSON-RPC `crawl.start` result payload."""
    result: dict[str, object] = {
        "run_id": run_id,
        "lifecycle": "running",
        "started_as": "new",
        "needs": "foxhound",
        "seeds": [] if seeds is None else seeds,
    }
    if extra is not None:
        result.update(extra)
    return result


class JsonRpcFakeEngine(ByteStream):
    """Line-framed NDJSON JSON-RPC 2.0 `ByteStream` base for unit test engines."""

    def __init__(
        self,
        *,
        product: str = "foxhound",
        product_version: str = "0.0.0",
        engine_instance: str = DEFAULT_ENGINE_INSTANCE,
        auto_hello: bool = True,
        auto_bye: bool = True,
        buffer_size: int = 64,
        record_messages: bool = False,
        compact_json: bool = False,
    ) -> None:
        """Initializes the in-memory JSON-RPC transport and default handshake."""
        self._product = product
        self._product_version = product_version
        self._engine_instance = engine_instance
        self._auto_hello = auto_hello
        self._auto_bye = auto_bye
        self._record_messages = record_messages
        self._compact_json = compact_json
        self._tx, self._rx = anyio.create_memory_object_stream[bytes](buffer_size)
        self._buf = bytearray()
        self.messages: list[PlayedMessage] = []

    async def emit(self, payload: Mapping[str, object]) -> None:
        """Writes one JSON-RPC line to the client receive stream."""
        message = dict(payload)
        if self._record_messages:
            self.messages.append(PlayedMessage(from_="engine", message=message))
        separators = (",", ":") if self._compact_json else None
        raw = (json.dumps(message, separators=separators) + "\n").encode("utf-8")
        await self._tx.send(raw)

    async def reply_result(self, req_id: object, result: object) -> None:
        """Sends a JSON-RPC success reply for `req_id`."""
        await self.emit({"jsonrpc": "2.0", "id": req_id, "result": result})

    async def reply_error(self, req_id: object, error: Mapping[str, object]) -> None:
        """Sends a JSON-RPC error reply for `req_id`."""
        await self.emit({"jsonrpc": "2.0", "id": req_id, "error": dict(error)})

    async def reply_raw(self, req_id: object, reply: Mapping[str, object]) -> None:
        """Sends a reply dict containing either `result` or `error`."""
        await self.emit({"jsonrpc": "2.0", "id": req_id, **reply})

    async def send_request(
        self, req_id: object, method: str, params: Mapping[str, object]
    ) -> None:
        """Sends an engine-initiated JSON-RPC request to the client."""
        await self.emit(
            {
                "jsonrpc": "2.0",
                "id": req_id,
                "method": method,
                "params": dict(params),
            }
        )

    async def reply_hello(
        self,
        req_id: object,
        *,
        extra: Mapping[str, object] | None = None,
    ) -> None:
        """Answers `hello` with the configured product and instance metadata."""
        await self.reply_result(
            req_id,
            foxhound_hello_result(
                product=self._product,
                product_version=self._product_version,
                engine_instance=self._engine_instance,
                extra=extra,
            ),
        )

    async def reply_bye(self, req_id: object, *, close: bool = True) -> None:
        """Answers `bye` and optionally closes the outgoing stream."""
        await self.reply_result(req_id, {})
        if close:
            await self._tx.aclose()

    async def reply_run_abort(
        self,
        req_id: object,
        run_id: str,
        *,
        verdict: str | None = "stopped",
        close: bool = False,
    ) -> None:
        """Answers `run.abort` with a stopped run result."""
        result: dict[str, object] = {"run_id": run_id, "lifecycle": "stopped"}
        if verdict is not None:
            result["verdict"] = verdict
        await self.reply_result(req_id, result)
        if close:
            await self._tx.aclose()

    async def close_tx(self) -> None:
        """Closes the engine-to-client stream."""
        await self._tx.aclose()

    async def receive(self, max_bytes: int = 65536) -> bytes:
        """Receives the next framed bytes from the fake engine."""
        del max_bytes
        return await self._rx.receive()

    async def send(self, item: bytes | bytearray | memoryview) -> None:
        """Buffers incoming client bytes and dispatches complete JSON lines."""
        self._buf.extend(item)
        while b"\n" in self._buf:
            idx = self._buf.index(b"\n")
            raw = bytes(self._buf[:idx])
            del self._buf[: idx + 1]
            if not raw.strip():
                continue
            frame = cast("dict[str, Any]", json.loads(raw.decode("utf-8")))
            if self._record_messages:
                self.messages.append(PlayedMessage(from_="client", message=frame))
            await self.handle_frame(frame)

    async def handle_frame(self, frame: dict[str, Any]) -> None:
        """Routes a decoded JSON-RPC frame to `hello`/`bye`/request/reply hooks."""
        method = frame.get("method")
        req_id = frame.get("id")
        if method is None:
            await self.handle_reply(req_id, frame)
            return
        if method == "hello" and self._auto_hello:
            await self.reply_hello(req_id)
            return
        if method == "bye" and self._auto_bye:
            await self.reply_bye(req_id)
            return
        params = cast("dict[str, Any]", frame.get("params") or {})
        await self.handle_request(str(method), req_id, params)

    async def handle_request(
        self, method: str, req_id: object, params: dict[str, Any]
    ) -> None:
        """Handles a client request not answered by `auto_hello`/`auto_bye`."""
        del method, req_id, params

    async def handle_reply(self, req_id: object, frame: dict[str, Any]) -> None:
        """Handles a client reply to an engine-initiated request."""
        del req_id, frame

    async def send_eof(self) -> None:
        """Closes the engine-to-client stream on EOF."""
        await self._tx.aclose()

    async def aclose(self) -> None:
        """Closes both stream halves."""
        await self._tx.aclose()
        await self._rx.aclose()


class ScriptedFoxhoundEngine(JsonRpcFakeEngine):
    """Callback-driven fake engine for request/response unit tests."""

    def __init__(
        self,
        on_call: Callable[[str, dict[str, Any]], Mapping[str, object] | None],
        *,
        product: str = "foxhound",
        engine_instance: str = DEFAULT_ENGINE_INSTANCE,
        auto_abort: bool = False,
        default_run_id: str = "run-1",
        close_after_reply: bool = False,
    ) -> None:
        """Initializes a scripted engine delegating RPC methods to `on_call`."""
        super().__init__(product=product, engine_instance=engine_instance)
        self._on_call = on_call
        self._auto_abort = auto_abort
        self._default_run_id = default_run_id
        self._close_after_reply = close_after_reply
        self.calls: list[tuple[str, dict[str, Any]]] = []

    @classmethod
    def for_method(
        cls,
        method: str,
        on_params: Callable[[dict[str, Any]], Mapping[str, object] | None],
        *,
        product: str = "foxhound",
        engine_instance: str = DEFAULT_ENGINE_INSTANCE,
        close_after_reply: bool = False,
    ) -> ScriptedFoxhoundEngine:
        """Creates a scripted engine answering one specific RPC `method`."""

        def _dispatch(
            called_method: str, params: dict[str, Any]
        ) -> Mapping[str, object] | None:
            if called_method == method:
                return on_params(params)
            return {
                "error": {
                    "code": -32601,
                    "message": f"unexpected method: {called_method}",
                }
            }

        return cls(
            _dispatch,
            product=product,
            engine_instance=engine_instance,
            close_after_reply=close_after_reply,
        )

    @property
    def call_params(self) -> list[dict[str, Any]]:
        """Returns the recorded params list in call order."""
        return [params for _, params in self.calls]

    async def handle_request(
        self, method: str, req_id: object, params: dict[str, Any]
    ) -> None:
        """Answers `run.abort` when enabled or delegates to `on_call`."""
        if method == "run.abort" and self._auto_abort:
            run_id = str(params.get("run_id") or self._default_run_id)
            await self.reply_run_abort(req_id, run_id)
            return
        self.calls.append((method, params))
        reply = self._on_call(method, params)
        if reply is not None:
            await self.reply_raw(req_id, reply)
            if self._close_after_reply:
                await self.close_tx()


class InteractiveFakeEngine(ByteStream):
    """Bidirectional in-memory JSON-RPC peer for step-by-step protocol tests."""

    def __init__(self, *, buffer_size: int = 1024) -> None:
        """Creates paired memory streams between client and test driver."""
        self._in_tx, self._in_rx = anyio.create_memory_object_stream[bytes](buffer_size)
        self._out_tx, self._out_rx = anyio.create_memory_object_stream[bytes](
            buffer_size
        )
        self._buf = b""

    async def receive(self, max_bytes: int = 65536) -> bytes:
        """Reads engine-to-client bytes."""
        del max_bytes
        return await self._in_rx.receive()

    async def send(self, item: bytes | bytearray | memoryview) -> None:
        """Writes client-to-engine bytes."""
        await self._out_tx.send(bytes(item))

    async def send_eof(self) -> None:
        """Closes both outgoing stream ends."""
        await self._out_tx.aclose()
        await self._in_tx.aclose()

    async def aclose(self) -> None:
        """Closes the transport."""
        await self.send_eof()

    async def close_engine(self) -> None:
        """Closes only the engine-to-client side (simulating engine EOF)."""
        await self._in_tx.aclose()

    async def next_msg(self) -> dict[str, Any]:
        """Reads and parses the next JSON-RPC line sent by the client."""
        while b"\n" not in self._buf:
            self._buf += await self._out_rx.receive()
        line, self._buf = self._buf.split(b"\n", 1)
        return cast("dict[str, Any]", json.loads(line.decode("utf-8")))

    async def send_msg(self, body: Mapping[str, object]) -> None:
        """Sends one JSON-RPC 2.0 line from the engine to the client."""
        raw = json.dumps({"jsonrpc": "2.0", **body}).encode("utf-8") + b"\n"
        await self._in_tx.send(raw)


async def open_foxhound_connection(
    stub: InteractiveFakeEngine,
    *,
    reached: Reached,
    product_version: str = "0.1.0",
    engine_instance: str = "0123456789abcdef",
) -> ClientConnection:
    """Opens a Foxhound `ClientConnection` against `stub` and completes `hello`."""
    conn: ClientConnection | None = None

    async def do_open() -> None:
        nonlocal conn
        conn = await ClientConnection.open(
            stub,
            needs=Product.foxhound,
            error_classes=ERROR_CLASSES,
            reached=reached,
        )

    async with anyio.create_task_group() as group:
        group.start_soon(do_open)
        hello = await stub.next_msg()
        await stub.send_msg(
            {
                "id": hello["id"],
                "result": {
                    "protocol_version": "0.1",
                    "product": "foxhound",
                    "product_version": product_version,
                    "engine_instance": engine_instance,
                },
            }
        )
    assert conn is not None
    return conn

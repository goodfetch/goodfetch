"""Run-Lifecycle-bound automatic Daemon Response recording publication (ADR 0102).

Verifies across asyncio, Trio, and sync (`PrivateLoop`) that automatic Daemon
Response recording publication (`recording.save_as`) stays armed and writes
nothing on wait-only `deadline_exceeded`, caller cancellation / `call_cancelled`,
transport/overload errors, local pre-send validation errors, and all non-terminal
refusals; disarms and publishes exactly once on `Ok` with non-`running`
lifecycle, on `run_ended`, or on terminal engine-answered `ending(report)`
failures (preserving Run error precedence + `RunWarning` + warning log); runs
once without `run.abort` when `run.close()` closes a non-detached Run already
marked `ended` (e.g. after terminal `run.progress()`); and writes nothing when
`run.abort` inside `run.close()` fails non-terminally.
"""

from __future__ import annotations

import base64
import contextlib
import json
import logging
import threading
from datetime import timedelta
from typing import TYPE_CHECKING, cast

import anyio
import pytest
from anyio.abc import ByteStream
from goodfetch_collie_client.caller import result_of
from goodfetch_collie_client.connection import ClientConnection, Reached
from goodfetch_collie_client.generated.connection import PROTOCOL_VERSION
from goodfetch_collie_client.generated.errors import (
    ERROR_CLASSES,
    DeadlineExceededError,
    EngineExitedError,
    EngineOutputInvalidError,
    ProgramError,
    ResourcesExhaustedError,
    SettingInvalidError,
)
from goodfetch_collie_client.generated.models import (
    Product,
    Recording,
    RecordingMode,
    RunStarted,
    RunStartParams,
)
from goodfetch_collie_client.goodfetch_error import (
    GoodfetchError,
    is_engine_reply_error,
)
from goodfetch_collie_client.host_logging import CLIENT_LOGGER
from goodfetch_collie_client.portal import PrivateLoop
from goodfetch_collie_client.run import AsyncRun, Run

if TYPE_CHECKING:
    from collections.abc import Awaitable, Callable, Mapping
    from pathlib import Path

pytestmark = pytest.mark.anyio

LOCAL_DAEMON = Reached("daemon", "/tmp/goodfetch-home", "/tmp/goodfetch.sock")
WARC_BYTES = b"WARC/1.1\r\n"

NON_TERMINAL_ENDING_CODES: tuple[str, ...] = (
    "deadline_exceeded",
    "call_cancelled",
    "connection_lost",
    "closed",
    "engine_exited",
    "connection_overloaded",
    "too_many_calls",
    "run_in_use",
    "run_busy",
    "run_conflict",
    "run_not_found",
    "run_interrupted",
    "run_state_unavailable",
    "run_moved",
    "token_not_authorized",
    "invalid_params",
    "setting_invalid",
    "setting_not_applicable",
)

ENDING_OPERATIONS: tuple[str, ...] = (
    "run.finish",
    "run.stop",
    "run.abort",
    "run.report",
    "crawl.serve",
)


@pytest.fixture(params=["asyncio", "trio"])
def anyio_backend(request: pytest.FixtureRequest) -> str:
    """Runs every async test on both asyncio and Trio (ADR 0081)."""
    return str(request.param)


class _PlayedEngine(ByteStream):
    """In-memory JSON-RPC transport capturing every client message."""

    def __init__(self) -> None:
        self._to_client_send, self._to_client = anyio.create_memory_object_stream[
            bytes
        ](max_buffer_size=1024)
        self._from_client_send, self._from_client = anyio.create_memory_object_stream[
            bytes
        ](max_buffer_size=1024)
        self._pending = b""
        self.received_methods: list[str] = []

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
        """Reads the next client JSON-RPC frame and records its method."""
        while b"\n" not in self._pending:
            self._pending += await self._from_client.receive()
        line, self._pending = self._pending.split(b"\n", 1)
        message = cast("dict[str, object]", json.loads(line))
        method = message.get("method")
        if isinstance(method, str):
            self.received_methods.append(method)
        return message

    async def play(self, message: Mapping[str, object]) -> None:
        """Sends one JSON-RPC 2.0 message to the client."""
        await self._to_client_send.send(
            json.dumps({"jsonrpc": "2.0", **message}).encode() + b"\n"
        )

    async def play_raw_line(self, raw: bytes) -> None:
        """Sends raw bytes (such as a malformed non-JSON line) to the client."""
        await self._to_client_send.send(raw)


class _ServingRun(AsyncRun):
    """Product-style `AsyncRun` subclass exposing `crawl.serve` via `_host`."""

    async def serve(self) -> object:
        """Invokes `crawl.serve` through the Run's own host."""
        return await self._host.raw("crawl.serve", {"run_id": self.id})


async def _connected(
    engine: _PlayedEngine,
    *,
    max_calls_in_flight: int | None = None,
) -> ClientConnection:
    """Opens a Daemon `ClientConnection` against `engine`."""
    connection: ClientConnection | None = None

    async def open_it() -> None:
        nonlocal connection
        connection = await ClientConnection.open(
            engine,
            needs=Product.collie,
            error_classes=ERROR_CLASSES,
            reached=LOCAL_DAEMON,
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
        if max_calls_in_flight is not None:
            result["max_calls_in_flight"] = max_calls_in_flight
        await engine.play({"id": hello["id"], "result": result})

    assert connection is not None
    return connection


def _run_started(run_id: str, lifecycle: str = "running") -> dict[str, object]:
    return {
        "run_id": run_id,
        "started_as": "new",
        "lifecycle": lifecycle,
        "run_epoch": 1,
    }


def _run_report(run_id: str, lifecycle: str) -> dict[str, object]:
    return {
        "run_id": run_id,
        "lifecycle": lifecycle,
        "verdict": "verified",
        "completeness": "complete" if lifecycle == "finished" else "incomplete",
        "started_at": "2026-12-28T00:00:00Z",
        "ended_at": "2026-12-28T00:00:01Z",
        "usage": {},
        "warnings": [],
    }


def _run_progress(
    run_id: str,
    *,
    position: int,
    lifecycle: str,
    last: bool,
) -> dict[str, object]:
    return {
        "run_id": run_id,
        "position": position,
        "at": "2026-12-28T00:00:01Z",
        "lifecycle": lifecycle,
        "writer": "none" if last else "live",
        "epoch": 1,
        "pauses": [],
        "last": last,
    }


def _engine_error_reply(
    call_id: object,
    code: str,
    message: str | None = None,
) -> dict[str, object]:
    wire_codes = {
        "deadline_exceeded": -32005,
        "invalid_params": -32602,
        "internal": -32007,
    }
    return {
        "id": call_id,
        "error": {
            "code": wire_codes.get(code, -32000),
            "message": message or f"engine replied {code}",
            "data": {
                "code": code,
                "retryable": False,
            },
        },
    }


def _chunk(call_id: object, offset: int, data: bytes) -> dict[str, object]:
    return {
        "method": "$/chunk",
        "params": {
            "id": call_id,
            "offset": offset,
            "data": base64.b64encode(data).decode(),
        },
    }


async def _serve_recording_save(
    engine: _PlayedEngine,
    *,
    data: bytes = WARC_BYTES,
    expect_warning: bool = False,
) -> dict[str, object] | None:
    """Serves one `recording.save_as` stream and optionally a write-failure warning."""
    save_call = await engine.next()
    assert save_call["method"] == "recording.save_as"
    credit = await engine.next()
    assert credit["method"] == "$/credit"
    await engine.play(_chunk(save_call["id"], 0, data))
    if not expect_warning:
        next_msg = await engine.next()
        assert next_msg["method"] == "$/credit"
    await engine.play(
        {
            "id": save_call["id"],
            "result": {"size": len(data), "digest": "0" * 64, "written": False},
        }
    )
    if not expect_warning:
        return None
    warn_call = await engine.next()
    while warn_call.get("method") in ("$/cancel", "$/credit"):
        warn_call = await engine.next()
    assert warn_call["method"] == "recording.report_write_failure"
    params = cast("dict[str, object]", warn_call["params"])
    await engine.play({"id": warn_call["id"], "result": {"run_id": params["run_id"]}})
    return params


async def _start_recording_run(
    engine: _PlayedEngine,
    connection: ClientConnection,
    run_id: str,
    target: Path,
) -> AsyncRun:
    """Starts a Daemon Run armed to automatically publish its recording to `target`."""
    run_holder: list[AsyncRun] = []

    async def start() -> None:
        run_holder.append(
            await connection.start(
                recording=Recording(mode=RecordingMode.record, path=str(target))
            )
        )

    async with anyio.create_task_group() as group:
        group.start_soon(start)
        start_call = await engine.next()
        assert start_call["method"] == "run.start"
        await engine.play({"id": start_call["id"], "result": _run_started(run_id)})

    return run_holder[0]


async def _start_serving_run(
    engine: _PlayedEngine,
    connection: ClientConnection,
    run_id: str,
    target: Path,
) -> _ServingRun:
    """Opens a `_ServingRun` with automatic recording publication armed."""
    run_holder: list[_ServingRun] = []

    async def start() -> None:
        async def send_start() -> RunStarted:
            raw = await connection.call("run.start", RunStartParams())
            return result_of(RunStarted, raw)

        run_holder.append(
            await connection.start_run(
                "run.start",
                send_start,
                lambda started: _ServingRun(
                    connection, started, record_path=str(target)
                ),
            )
        )

    async with anyio.create_task_group() as group:
        group.start_soon(start)
        start_call = await engine.next()
        assert start_call["method"] == "run.start"
        await engine.play({"id": start_call["id"], "result": _run_started(run_id)})

    return run_holder[0]


async def _invoke_ending(run: AsyncRun, operation: str) -> object:
    """Invokes `operation` on `run` through its public handle surface."""
    if operation == "run.finish":
        return await run.finish()
    if operation == "run.stop":
        return await run.stop()
    if operation == "run.abort":
        return await run.abort()
    if operation == "run.report":
        return await run.report()
    if operation == "crawl.serve":
        assert isinstance(run, _ServingRun)
        return await run.serve()
    message = f"unexpected ending operation: {operation}"
    raise AssertionError(message)


async def _teardown(engine: _PlayedEngine, connection: ClientConnection) -> None:
    with contextlib.suppress(Exception):
        await engine.aclose()
    with contextlib.suppress(Exception):
        await connection.close()


@pytest.mark.parametrize("code", NON_TERMINAL_ENDING_CODES)
async def test_non_terminal_engine_errors_keep_recording_armed_until_actual_end(
    tmp_path: Path,
    code: str,
) -> None:
    """All 18 non-terminal engine errors write nothing and keep auto-save armed."""
    engine = _PlayedEngine()
    connection = await _connected(engine)
    target = tmp_path / f"{code}.warc"
    try:
        run = await _start_recording_run(engine, connection, f"run-{code}", target)
        caught: list[GoodfetchError] = []

        async def drive() -> None:
            with pytest.raises(GoodfetchError) as exc_info:
                await run.finish()
            caught.append(exc_info.value)
            assert not target.exists()
            await run.finish()
            await run.report()
            await run.close()

        async with anyio.create_task_group() as group:
            group.start_soon(drive)
            first_finish = await engine.next()
            assert first_finish["method"] == "run.finish"
            await engine.play(_engine_error_reply(first_finish["id"], code))
            # Next call must be the retry `run.finish`, never `recording.save_as`.
            second_finish = await engine.next()
            assert second_finish["method"] == "run.finish"
            await engine.play(
                {
                    "id": second_finish["id"],
                    "result": _run_report(f"run-{code}", "finished"),
                }
            )
            await _serve_recording_save(engine)
            report_call = await engine.next()
            assert report_call["method"] == "run.report"
            await engine.play(
                {
                    "id": report_call["id"],
                    "result": _run_report(f"run-{code}", "finished"),
                }
            )

        assert len(caught) == 1
        assert caught[0].code == code
        assert is_engine_reply_error(caught[0])
        assert target.read_bytes() == WARC_BYTES
        assert engine.received_methods.count("recording.save_as") == 1
        assert "run.abort" not in engine.received_methods
    finally:
        await _teardown(engine, connection)


@pytest.mark.parametrize("operation", ENDING_OPERATIONS)
async def test_wait_only_deadline_exceeded_across_all_ending_operations_keeps_armed(
    tmp_path: Path,
    operation: str,
) -> None:
    """Wait-only `deadline_exceeded` on ending calls writes nothing and stays armed."""
    engine = _PlayedEngine()
    connection = await _connected(engine)
    target = tmp_path / f"deadline-{operation}.warc"
    try:
        run: AsyncRun = (
            await _start_serving_run(engine, connection, f"run-dl-{operation}", target)
            if operation == "crawl.serve"
            else await _start_recording_run(
                engine, connection, f"run-dl-{operation}", target
            )
        )
        caught: list[GoodfetchError] = []

        async def drive() -> None:
            with pytest.raises(GoodfetchError) as exc_info:
                await _invoke_ending(run, operation)
            caught.append(exc_info.value)
            assert not target.exists()
            await _invoke_ending(run, operation)
            await run.close()

        async with anyio.create_task_group() as group:
            group.start_soon(drive)
            first = await engine.next()
            assert first["method"] == operation
            await engine.play(_engine_error_reply(first["id"], "deadline_exceeded"))
            second = await engine.next()
            assert second["method"] == operation
            lifecycle = (
                "stopped" if operation in ("run.stop", "run.abort") else "finished"
            )
            await engine.play(
                {
                    "id": second["id"],
                    "result": _run_report(f"run-dl-{operation}", lifecycle),
                }
            )
            await _serve_recording_save(engine)

        assert len(caught) == 1
        assert caught[0].code == "deadline_exceeded"
        assert target.read_bytes() == WARC_BYTES
        assert engine.received_methods.count("recording.save_as") == 1
        if operation != "run.abort":
            assert "run.abort" not in engine.received_methods
    finally:
        await _teardown(engine, connection)


async def test_client_queue_deadline_exceeded_keeps_recording_armed(
    tmp_path: Path,
) -> None:
    """Client-side queued `deadline_exceeded` (non-engine-reply) stays armed."""
    engine = _PlayedEngine()
    connection = await _connected(engine, max_calls_in_flight=1)
    target = tmp_path / "queue-deadline.warc"
    try:
        run = await _start_recording_run(engine, connection, "run-qdl", target)
        usage_started = anyio.Event()
        release_usage = anyio.Event()
        caught: list[DeadlineExceededError] = []

        async def hold_slot() -> None:
            await run.usage()

        async def drive() -> None:
            await usage_started.wait()
            with pytest.raises(DeadlineExceededError) as exc_info:
                await run.finish(timeout=timedelta(milliseconds=25))
            caught.append(exc_info.value)
            assert not is_engine_reply_error(exc_info.value)
            assert not target.exists()
            release_usage.set()
            await run.finish()
            await run.close()

        async with anyio.create_task_group() as group:
            group.start_soon(hold_slot)
            group.start_soon(drive)
            usage_call = await engine.next()
            assert usage_call["method"] == "run.usage"
            usage_started.set()
            await release_usage.wait()
            await engine.play({"id": usage_call["id"], "result": {}})
            finish_call = await engine.next()
            assert finish_call["method"] == "run.finish"
            await engine.play(
                {"id": finish_call["id"], "result": _run_report("run-qdl", "finished")}
            )
            await _serve_recording_save(engine)

        assert len(caught) == 1
        assert caught[0].code == "deadline_exceeded"
        assert target.read_bytes() == WARC_BYTES
        assert engine.received_methods.count("recording.save_as") == 1
        assert "run.abort" not in engine.received_methods
    finally:
        await _teardown(engine, connection)


async def test_caller_cancellation_and_local_validation_keep_recording_armed(
    tmp_path: Path,
) -> None:
    """Caller cancellation and local pre-send errors keep auto-save armed."""
    engine = _PlayedEngine()
    connection = await _connected(engine)
    target = tmp_path / "cancel-and-local.warc"
    try:
        run = await _start_recording_run(engine, connection, "run-local", target)
        finish_sent = anyio.Event()
        cancelled_caught = False

        async def drive() -> None:
            nonlocal cancelled_caught
            # 1) Caller cancellation while `run.finish` is in flight.
            with anyio.CancelScope() as cancel_scope:

                async def cancel_after_send() -> None:
                    await finish_sent.wait()
                    cancel_scope.cancel()

                async with anyio.create_task_group() as inner:
                    inner.start_soon(cancel_after_send)
                    await run.finish()
            cancelled_caught = cancel_scope.cancelled_caught
            assert not target.exists()

            # 2) Local pre-send validation errors (before and inside `_sent`).
            with pytest.raises(SettingInvalidError) as bad_timeout:
                await run.finish(timeout=timedelta(0))
            assert not is_engine_reply_error(bad_timeout.value)

            with pytest.raises(ProgramError) as bad_meta:
                await run.call("run.finish", {"_meta": {}})
            assert bad_meta.value.code == "invalid_params"
            assert not is_engine_reply_error(bad_meta.value)

            with pytest.raises(ValueError):
                await run.call("run.finish", {"bad": float("nan")})
            assert not target.exists()

            # 3) Real `run.finish` succeeds and publishes once.
            await run.finish()
            await run.close()

        async with anyio.create_task_group() as group:
            group.start_soon(drive)
            first_finish = await engine.next()
            assert first_finish["method"] == "run.finish"
            finish_sent.set()
            cancel_note = await engine.next()
            assert cancel_note["method"] == "$/cancel"
            second_finish = await engine.next()
            assert second_finish["method"] == "run.finish"
            await engine.play(
                {
                    "id": second_finish["id"],
                    "result": _run_report("run-local", "finished"),
                }
            )
            await _serve_recording_save(engine)

        assert cancelled_caught is True
        assert target.read_bytes() == WARC_BYTES
        assert engine.received_methods.count("recording.save_as") == 1
        assert "run.abort" not in engine.received_methods
    finally:
        await _teardown(engine, connection)


async def test_transport_drop_and_malformed_engine_line_write_nothing(
    tmp_path: Path,
) -> None:
    """Transport EOF and non-engine-reply `engine_output_invalid` write nothing."""
    # 1) Transport EOF -> client-side `EngineExitedError` writes nothing.
    engine1 = _PlayedEngine()
    conn1 = await _connected(engine1)
    target1 = tmp_path / "eof.warc"
    try:
        run1 = await _start_recording_run(engine1, conn1, "run-eof", target1)
        eof_err: list[EngineExitedError] = []

        async def drive_eof() -> None:
            with pytest.raises(EngineExitedError) as exc_info:
                await run1.finish()
            eof_err.append(exc_info.value)

        async with anyio.create_task_group() as group:
            group.start_soon(drive_eof)
            call1 = await engine1.next()
            assert call1["method"] == "run.finish"
            await engine1.aclose()

        assert len(eof_err) == 1
        assert eof_err[0].code == "engine_exited"
        assert not is_engine_reply_error(eof_err[0])
        assert not target1.exists()
        assert "recording.save_as" not in engine1.received_methods
    finally:
        await _teardown(engine1, conn1)

    # 2) Malformed engine line -> client-side `EngineOutputInvalidError`
    #    (code outside `_NON_TERMINAL_ENDING_CODES`, but NOT an engine reply!).
    engine2 = _PlayedEngine()
    conn2 = await _connected(engine2)
    target2 = tmp_path / "malformed.warc"
    try:
        run2 = await _start_recording_run(engine2, conn2, "run-badline", target2)
        bad_err: list[EngineOutputInvalidError] = []

        async def drive_badline() -> None:
            with pytest.raises(EngineOutputInvalidError) as exc_info:
                await run2.finish()
            bad_err.append(exc_info.value)

        async with anyio.create_task_group() as group:
            group.start_soon(drive_badline)
            call2 = await engine2.next()
            assert call2["method"] == "run.finish"
            await engine2.play_raw_line(b"not-valid-json\n")

        assert len(bad_err) == 1
        assert bad_err[0].code == "engine_output_invalid"
        assert not is_engine_reply_error(bad_err[0])
        assert not target2.exists()
        assert "recording.save_as" not in engine2.received_methods
    finally:
        await _teardown(engine2, conn2)


@pytest.mark.parametrize("operation", ENDING_OPERATIONS)
async def test_ok_reply_publishes_once_only_when_lifecycle_is_not_running(
    tmp_path: Path,
    operation: str,
) -> None:
    """`Ok` replies publish once only after `lifecycle != 'running'`."""
    engine = _PlayedEngine()
    connection = await _connected(engine)
    target = tmp_path / f"ok-{operation}.warc"
    try:
        run: AsyncRun = (
            await _start_serving_run(engine, connection, f"run-ok-{operation}", target)
            if operation == "crawl.serve"
            else await _start_recording_run(
                engine, connection, f"run-ok-{operation}", target
            )
        )

        async def drive() -> None:
            await _invoke_ending(run, operation)
            assert not target.exists()
            await _invoke_ending(run, operation)
            await run.report()
            await run.close()

        async with anyio.create_task_group() as group:
            group.start_soon(drive)
            still_running = await engine.next()
            assert still_running["method"] == operation
            await engine.play(
                {
                    "id": still_running["id"],
                    "result": _run_report(f"run-ok-{operation}", "running"),
                }
            )
            ended_call = await engine.next()
            assert ended_call["method"] == operation
            lifecycle = (
                "stopped" if operation in ("run.stop", "run.abort") else "finished"
            )
            await engine.play(
                {
                    "id": ended_call["id"],
                    "result": _run_report(f"run-ok-{operation}", lifecycle),
                }
            )
            await _serve_recording_save(engine)
            report_call = await engine.next()
            assert report_call["method"] == "run.report"
            await engine.play(
                {
                    "id": report_call["id"],
                    "result": _run_report(f"run-ok-{operation}", lifecycle),
                }
            )

        assert target.read_bytes() == WARC_BYTES
        assert engine.received_methods.count("recording.save_as") == 1
        if operation != "run.abort":
            assert "run.abort" not in engine.received_methods
    finally:
        await _teardown(engine, connection)


@pytest.mark.parametrize(
    "code",
    ("run_ended", "limit_reached", "resources_exhausted", "internal"),
)
async def test_terminal_engine_errors_publish_once_and_preserve_run_error_precedence(
    tmp_path: Path,
    caplog: pytest.LogCaptureFixture,
    code: str,
) -> None:
    """Terminal errors publish once, preserve Run error, and report RunWarning."""
    engine = _PlayedEngine()
    connection = await _connected(engine)
    ok_target = tmp_path / f"term-ok-{code}.warc"
    dir_target = tmp_path / f"term-dir-{code}"
    dir_target.mkdir()
    try:
        # 1) Terminal error with writable target: publishes once, re-raises Run error.
        run_ok = await _start_recording_run(
            engine, connection, f"run-term-ok-{code}", ok_target
        )
        caught_ok: list[GoodfetchError] = []

        async def drive_ok() -> None:
            with pytest.raises(GoodfetchError) as exc_info:
                await run_ok.finish()
            caught_ok.append(exc_info.value)
            await run_ok.close()

        async with anyio.create_task_group() as group:
            group.start_soon(drive_ok)
            fin = await engine.next()
            assert fin["method"] == "run.finish"
            await engine.play(_engine_error_reply(fin["id"], code))
            await _serve_recording_save(engine)
            ab = await engine.next()
            assert ab["method"] == "run.abort"
            await engine.play(
                {"id": ab["id"], "result": _run_report(f"run-term-ok-{code}", "failed")}
            )

        assert len(caught_ok) == 1
        assert caught_ok[0].code == code
        assert ok_target.read_bytes() == WARC_BYTES
        assert engine.received_methods.count("recording.save_as") == 1
        assert engine.received_methods.count("run.abort") == 1

        # 2) Terminal error with unwritable recording path: Run error wins,
        #    RunWarning reported via `recording.report_write_failure` + warning logged.
        run_warn = await _start_recording_run(
            engine, connection, f"run-term-warn-{code}", dir_target
        )
        caught_warn: list[GoodfetchError] = []
        warn_params: list[dict[str, object]] = []

        async def drive_warn() -> None:
            with pytest.raises(GoodfetchError) as exc_info:
                await run_warn.finish()
            caught_warn.append(exc_info.value)
            await run_warn.close()

        with caplog.at_level(logging.WARNING, logger=CLIENT_LOGGER):
            async with anyio.create_task_group() as group:
                group.start_soon(drive_warn)
                fin2 = await engine.next()
                assert fin2["method"] == "run.finish"
                await engine.play(_engine_error_reply(fin2["id"], code))
                reported = await _serve_recording_save(engine, expect_warning=True)
                assert reported is not None
                warn_params.append(reported)
                ab2 = await engine.next()
                assert ab2["method"] == "run.abort"
                await engine.play(
                    {
                        "id": ab2["id"],
                        "result": _run_report(f"run-term-warn-{code}", "failed"),
                    }
                )

        assert len(caught_warn) == 1
        assert caught_warn[0].code == code
        assert len(warn_params) == 1
        assert warn_params[0]["code"] == "path_not_writable"
        assert warn_params[0]["path"] == str(dir_target)
        assert any(
            "Could not write Response recording after Run failure" in rec.getMessage()
            for rec in caplog.records
        )
        assert engine.received_methods.count("recording.save_as") == 2
        assert engine.received_methods.count("run.abort") == 2
    finally:
        await _teardown(engine, connection)


async def test_terminal_progress_then_close_publishes_once_without_abort(
    tmp_path: Path,
) -> None:
    """Terminal `run.progress()` + `run.close()` publishes once without `run.abort`."""
    engine = _PlayedEngine()
    connection = await _connected(engine)
    target = tmp_path / "progress-close.warc"
    detached_target = tmp_path / "detached-progress-close.warc"
    try:
        # 1) Non-detached Run: terminal progress transitions state to ended;
        #    `run.close()` publishes once without sending `run.abort`.
        run = await _start_recording_run(engine, connection, "run-prog", target)
        seen_lifecycles: list[str] = []

        async def drive_non_detached() -> None:
            seen_lifecycles.extend(
                [str(item.lifecycle) async for item in run.progress()]
            )
            assert not target.exists()
            await run.close()
            await run.close()

        async with anyio.create_task_group() as group:
            group.start_soon(drive_non_detached)
            p1 = await engine.next()
            assert p1["method"] == "run.progress"
            await engine.play(
                {
                    "id": p1["id"],
                    "result": _run_progress(
                        "run-prog", position=1, lifecycle="running", last=False
                    ),
                }
            )
            p2 = await engine.next()
            assert p2["method"] == "run.progress"
            await engine.play(
                {
                    "id": p2["id"],
                    "result": _run_progress(
                        "run-prog", position=2, lifecycle="finished", last=True
                    ),
                }
            )
            await _serve_recording_save(engine)

        assert seen_lifecycles == ["running", "finished"]
        assert target.read_bytes() == WARC_BYTES
        assert engine.received_methods.count("recording.save_as") == 1
        assert "run.abort" not in engine.received_methods

        # 2) Detached Run: terminal progress + `run.close()` sends neither
        #    `run.abort` nor `recording.save_as`.
        detached_holder: list[AsyncRun] = []

        async def start_detached() -> None:
            detached_holder.append(
                await connection.start_recipe(
                    "demo",
                    detached=True,
                    recording=Recording(
                        mode=RecordingMode.record, path=str(detached_target)
                    ),
                )
            )

        async with anyio.create_task_group() as group:
            group.start_soon(start_detached)
            rs = await engine.next()
            assert rs["method"] == "recipe.start"
            await engine.play(
                {"id": rs["id"], "result": _run_started("run-detached-prog")}
            )

        detached_run = detached_holder[0]

        async def drive_detached() -> None:
            async for _ in detached_run.progress():
                pass
            await detached_run.close()

        async with anyio.create_task_group() as group:
            group.start_soon(drive_detached)
            dp = await engine.next()
            assert dp["method"] == "run.progress"
            await engine.play(
                {
                    "id": dp["id"],
                    "result": _run_progress(
                        "run-detached-prog", position=1, lifecycle="finished", last=True
                    ),
                }
            )

        assert not detached_target.exists()
        assert engine.received_methods.count("recording.save_as") == 1
        assert "run.abort" not in engine.received_methods
    finally:
        await _teardown(engine, connection)


@pytest.mark.parametrize(
    "code",
    (
        "deadline_exceeded",
        "call_cancelled",
        "run_in_use",
        "connection_lost",
        "engine_exited",
    ),
)
async def test_close_non_terminal_abort_writes_nothing(
    tmp_path: Path,
    code: str,
) -> None:
    """Non-terminal `run.abort` failure inside `run.close()` writes nothing."""
    engine = _PlayedEngine()
    connection = await _connected(engine)
    target = tmp_path / f"close-nonterm-{code}.warc"
    try:
        run = await _start_recording_run(
            engine, connection, f"run-close-{code}", target
        )
        caught: list[GoodfetchError] = []

        async def drive() -> None:
            with pytest.raises(GoodfetchError) as exc_info:
                await run.close()
            caught.append(exc_info.value)

        async with anyio.create_task_group() as group:
            group.start_soon(drive)
            ab = await engine.next()
            assert ab["method"] == "run.abort"
            if code == "engine_exited":
                await engine.aclose()
            else:
                await engine.play(_engine_error_reply(ab["id"], code))

        assert len(caught) == 1
        assert caught[0].code == code
        assert not target.exists()
        assert "recording.save_as" not in engine.received_methods
    finally:
        await _teardown(engine, connection)


async def test_close_confirmed_abort_and_terminal_abort_failure(
    tmp_path: Path,
    caplog: pytest.LogCaptureFixture,
) -> None:
    """`run.close()` publishes on confirmed `run.abort` Ok or terminal failure."""
    engine = _PlayedEngine()
    connection = await _connected(engine)
    ok_target = tmp_path / "close-abort-ok.warc"
    dir_target = tmp_path / "close-abort-dir"
    dir_target.mkdir()
    try:
        # 1) `run.abort` returns Ok (`stopped`): publishes once.
        run_ok = await _start_recording_run(
            engine, connection, "run-close-ok", ok_target
        )

        async def drive_ok() -> None:
            await run_ok.close()

        async with anyio.create_task_group() as group:
            group.start_soon(drive_ok)
            ab = await engine.next()
            assert ab["method"] == "run.abort"
            await engine.play(
                {"id": ab["id"], "result": _run_report("run-close-ok", "stopped")}
            )
            await _serve_recording_save(engine)

        assert ok_target.read_bytes() == WARC_BYTES
        assert engine.received_methods.count("recording.save_as") == 1

        # 2) `run.abort` fails terminally (`resources_exhausted`) + unwritable target:
        #    publishes once, reports RunWarning, preserves `resources_exhausted`.
        run_fail = await _start_recording_run(
            engine, connection, "run-close-fail", dir_target
        )
        caught: list[ResourcesExhaustedError] = []
        warn_params: list[dict[str, object]] = []

        async def drive_fail() -> None:
            with pytest.raises(ResourcesExhaustedError) as exc_info:
                await run_fail.close()
            caught.append(exc_info.value)

        with caplog.at_level(logging.WARNING, logger=CLIENT_LOGGER):
            async with anyio.create_task_group() as group:
                group.start_soon(drive_fail)
                ab2 = await engine.next()
                assert ab2["method"] == "run.abort"
                await engine.play(_engine_error_reply(ab2["id"], "resources_exhausted"))
                reported = await _serve_recording_save(engine, expect_warning=True)
                assert reported is not None
                warn_params.append(reported)

        assert len(caught) == 1
        assert caught[0].code == "resources_exhausted"
        assert warn_params[0]["code"] == "path_not_writable"
        assert warn_params[0]["path"] == str(dir_target)
        assert any(
            "Could not write Response recording after Run failure" in rec.getMessage()
            for rec in caplog.records
        )
        assert engine.received_methods.count("recording.save_as") == 2
    finally:
        await _teardown(engine, connection)


def test_sync_run_recording_lifecycle_parity(tmp_path: Path) -> None:
    """Sync `Run` matches async recording lifecycle semantics across all endings."""
    loop = PrivateLoop()
    try:
        engine = _PlayedEngine()
        conn = loop.call(lambda: _connected(engine))
        driver_errors: list[BaseException] = []

        def spawn_driver(coro_fn: Callable[[], Awaitable[None]]) -> threading.Thread:
            def target() -> None:
                try:
                    loop.call(coro_fn)
                except BaseException as exc:
                    driver_errors.append(exc)

            thread = threading.Thread(target=target)
            thread.start()
            return thread

        def start_sync_run(run_id: str, path: Path) -> Run:
            async def start_it() -> Run:
                async_run = await _start_recording_run(engine, conn, run_id, path)
                return Run(loop, async_run)

            return loop.call(start_it)

        # 1) Non-terminal `deadline_exceeded`, `run_in_use`, and local validation keep
        #    armed until real `finish()` ends the Run; `close()` sends no `run.abort`.
        ok_path = tmp_path / "sync-ok.warc"
        run1 = start_sync_run("sync-ok", ok_path)

        async def drive1() -> None:
            f1 = await engine.next()
            assert f1["method"] == "run.finish"
            await engine.play(_engine_error_reply(f1["id"], "deadline_exceeded"))
            f2 = await engine.next()
            assert f2["method"] == "run.finish"
            await engine.play(_engine_error_reply(f2["id"], "run_in_use"))
            f3 = await engine.next()
            assert f3["method"] == "run.finish"
            await engine.play(
                {"id": f3["id"], "result": _run_report("sync-ok", "finished")}
            )
            await _serve_recording_save(engine)

        t1 = spawn_driver(drive1)
        try:
            with pytest.raises(DeadlineExceededError):
                run1.finish()
            assert not ok_path.exists()
            with pytest.raises(GoodfetchError) as in_use:
                run1.finish()
            assert in_use.value.code == "run_in_use"
            assert not ok_path.exists()
            with pytest.raises(SettingInvalidError):
                run1.finish(timeout=timedelta(0))
            assert not ok_path.exists()
            run1.finish()
            run1.close()
        except BaseException:
            with contextlib.suppress(Exception):
                loop.call(engine.aclose)
            raise
        finally:
            t1.join()
        assert not driver_errors
        assert ok_path.read_bytes() == WARC_BYTES

        # 2) Terminal `resources_exhausted` + unwritable dir preserves Run error
        #    precedence and reports RunWarning; `close()` sends `run.abort` without
        #    publishing a second time.
        dir_path = tmp_path / "sync-dir"
        dir_path.mkdir()
        run2 = start_sync_run("sync-term", dir_path)
        reported_warnings: list[dict[str, object]] = []

        async def drive2() -> None:
            f = await engine.next()
            assert f["method"] == "run.finish"
            await engine.play(_engine_error_reply(f["id"], "resources_exhausted"))
            reported = await _serve_recording_save(engine, expect_warning=True)
            assert reported is not None
            reported_warnings.append(reported)
            ab = await engine.next()
            assert ab["method"] == "run.abort"
            await engine.play(
                {"id": ab["id"], "result": _run_report("sync-term", "failed")}
            )

        t2 = spawn_driver(drive2)
        try:
            with pytest.raises(ResourcesExhaustedError):
                run2.finish()
            run2.close()
        except BaseException:
            with contextlib.suppress(Exception):
                loop.call(engine.aclose)
            raise
        finally:
            t2.join()
        assert not driver_errors
        assert len(reported_warnings) == 1
        assert reported_warnings[0]["code"] == "path_not_writable"
        assert reported_warnings[0]["path"] == str(dir_path)

        # 3) Terminal `progress()` + `close()` publishes once without `run.abort`.
        prog_path = tmp_path / "sync-progress.warc"
        run3 = start_sync_run("sync-prog", prog_path)

        async def drive3() -> None:
            p1 = await engine.next()
            assert p1["method"] == "run.progress"
            await engine.play(
                {
                    "id": p1["id"],
                    "result": _run_progress(
                        "sync-prog", position=1, lifecycle="finished", last=True
                    ),
                }
            )
            await _serve_recording_save(engine)

        t3 = spawn_driver(drive3)
        try:
            items = list(run3.progress())
            assert len(items) == 1
            assert not prog_path.exists()
            run3.close()
        except BaseException:
            with contextlib.suppress(Exception):
                loop.call(engine.aclose)
            raise
        finally:
            t3.join()
        assert not driver_errors
        assert prog_path.read_bytes() == WARC_BYTES

        # 4) Non-terminal `deadline_exceeded` on `run.abort` in `close()` writes zero.
        abort_path = tmp_path / "sync-abort-dl.warc"
        run4 = start_sync_run("sync-abort-dl", abort_path)

        async def drive4() -> None:
            ab = await engine.next()
            assert ab["method"] == "run.abort"
            await engine.play(_engine_error_reply(ab["id"], "deadline_exceeded"))

        t4 = spawn_driver(drive4)
        try:
            with pytest.raises(DeadlineExceededError):
                run4.close()
        except BaseException:
            with contextlib.suppress(Exception):
                loop.call(engine.aclose)
            raise
        finally:
            t4.join()
        assert not driver_errors
        assert not abort_path.exists()
        assert engine.received_methods.count("recording.save_as") == 3
        assert engine.received_methods.count("run.abort") == 2

        with contextlib.suppress(Exception):
            loop.call(engine.aclose)
        with contextlib.suppress(Exception):
            loop.call(conn.close)
    finally:
        loop.stop()

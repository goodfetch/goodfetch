"""Foxhound `AsyncExport.save_as` and sync `Export.save_as` over a Daemon (#4920)."""

from __future__ import annotations

import base64
import json
import os
import sys
import threading
from typing import TYPE_CHECKING, cast

import anyio
import pytest
from anyio.abc import ByteStream
from goodfetch_collie_client._file_saving import CHUNKS_AHEAD
from goodfetch_collie_client.connection import ClientConnection, Reached
from goodfetch_collie_client.generated.errors import (
    ERROR_CLASSES,
    FileWriteFailedError,
    PathNotWritableError,
)
from goodfetch_collie_client.generated.models import (
    Product,
    WriteDurability,
    WriteSide,
)
from goodfetch_collie_client.portal import PrivateLoop
from goodfetch_foxhound.export import AsyncExport, Export
from goodfetch_foxhound.generated.models import (
    Export as WireExport,
)
from goodfetch_foxhound.generated.models import (
    ExportCompression,
    ExportFormat,
    ExportId,
)

if TYPE_CHECKING:
    from collections.abc import Callable, Mapping
    from pathlib import Path

    from goodfetch_collie_client.sequence import AsyncSequence

RUNS_AS_ROOT = hasattr(os, "getuid") and os.getuid() == 0
LOCAL_DAEMON = Reached("daemon", "/tmp/goodfetch-home", "/tmp/goodfetch.sock")


@pytest.fixture(params=["asyncio", "trio"])
def anyio_backend(request: pytest.FixtureRequest) -> str:
    """Runs async tests under both asyncio and Trio (ADR 0081)."""
    return str(request.param)


class _DaemonStub(ByteStream):
    def __init__(self) -> None:
        self._in_tx, self._in_rx = anyio.create_memory_object_stream[bytes](1024)
        self._out_tx, self._out_rx = anyio.create_memory_object_stream[bytes](1024)
        self._buf = b""

    async def receive(self, max_bytes: int = 65536) -> bytes:
        del max_bytes
        return await self._in_rx.receive()

    async def send(self, item: bytes) -> None:
        await self._out_tx.send(item)

    async def send_eof(self) -> None:
        await self._out_tx.aclose()
        await self._in_tx.aclose()

    async def aclose(self) -> None:
        await self.send_eof()

    async def next_msg(self) -> dict[str, object]:
        while b"\n" not in self._buf:
            self._buf += await self._out_rx.receive()
        line, self._buf = self._buf.split(b"\n", 1)
        return cast("dict[str, object]", json.loads(line))

    async def send_msg(self, body: dict[str, object]) -> None:
        await self._in_tx.send(json.dumps({"jsonrpc": "2.0", **body}).encode() + b"\n")


def _unused_stream(
    _op: str,
    _params: Mapping[str, object],
    _item_of: Callable[[str, object], bytes | None],
) -> AsyncSequence[bytes]:
    raise AssertionError("stream() not expected in save_as test")


async def _open_foxhound_daemon(stub: _DaemonStub) -> ClientConnection:
    conn: ClientConnection | None = None

    async def do_open() -> None:
        nonlocal conn
        conn = await ClientConnection.open(
            stub,
            needs=Product.foxhound,
            error_classes=ERROR_CLASSES,
            reached=LOCAL_DAEMON,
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
                    "product_version": "0.1.0",
                    "engine_instance": "0123456789abcdef",
                },
            }
        )
    assert conn is not None
    return conn


def _descriptor(export_id: str) -> WireExport:
    return WireExport(
        export_id=ExportId(export_id),
        format=ExportFormat.jsonl,
        compression=ExportCompression.none,
        records=1,
        last_number=1,
        size=9,
        sha256="0" * 64,
        run_epoch=1,
    )


@pytest.mark.anyio
async def test_async_export_save_as_over_daemon_and_post_install_eacces(
    tmp_path: Path,
) -> None:
    """AsyncExport.save_as omits path over Daemon and reports post-install EACCES."""
    stub = _DaemonStub()
    conn = await _open_foxhound_daemon(stub)
    exported = AsyncExport(conn, _descriptor("exp-1"), _unused_stream)
    target = tmp_path / "nested" / "items.jsonl"

    async def do_save() -> None:
        saved = await exported.save_as(target)
        assert saved.written is False

    async with anyio.create_task_group() as group:
        group.start_soon(do_save)
        call = await stub.next_msg()
        assert call["method"] == "export.save_as"
        assert call["params"] == {"export_id": "exp-1"}
        assert (await stub.next_msg())["params"] == {
            "id": call["id"],
            "credits": CHUNKS_AHEAD,
        }
        await stub.send_msg(
            {
                "method": "$/chunk",
                "params": {
                    "id": call["id"],
                    "offset": 0,
                    "data": base64.b64encode(b'{"id":1}\n').decode(),
                },
            }
        )
        assert (await stub.next_msg())["params"] == {"id": call["id"], "credits": 1}
        await stub.send_msg(
            {
                "id": call["id"],
                "result": {
                    "size": 9,
                    "sha256": "0" * 64,
                    "run_epoch": 1,
                    "written": False,
                },
            }
        )
    assert target.read_bytes() == b'{"id":1}\n'

    if not RUNS_AS_ROOT and sys.platform != "win32":
        write_only = tmp_path / "write-only"
        write_only.mkdir()
        blocked = write_only / "items.jsonl"
        blocked.write_bytes(b'{"old":true}\n')
        write_only.chmod(0o300)
        caught: BaseException | None = None
        try:

            async def do_blocked() -> None:
                nonlocal caught
                try:
                    await exported.save_as(blocked)
                except Exception as exc:
                    caught = exc

            async with anyio.create_task_group() as group:
                group.start_soon(do_blocked)
                call = await stub.next_msg()
                assert call["params"] == {"export_id": "exp-1"}
                await stub.next_msg()
                await stub.send_msg(
                    {
                        "method": "$/chunk",
                        "params": {
                            "id": call["id"],
                            "offset": 0,
                            "data": base64.b64encode(b'{"id":2}\n').decode(),
                        },
                    }
                )
                await stub.next_msg()
                await stub.send_msg(
                    {
                        "id": call["id"],
                        "result": {
                            "size": 9,
                            "sha256": "0" * 64,
                            "run_epoch": 1,
                            "written": False,
                        },
                    }
                )

            assert isinstance(caught, FileWriteFailedError)
            assert not isinstance(caught, PathNotWritableError)
            assert caught.typed_details is not None
            assert caught.typed_details.replaced is True
            assert caught.typed_details.durability == WriteDurability.uncertain
            assert caught.typed_details.side == WriteSide.program
            assert caught.typed_details.os_code == "EACCES"
            assert blocked.read_bytes() == b'{"id":2}\n'
        finally:
            write_only.chmod(0o700)

    await conn.close()


def test_sync_export_save_as_over_daemon(tmp_path: Path) -> None:
    """Sync Export.save_as streams credited chunks without path over Daemon."""
    loop = PrivateLoop()
    try:
        stub = _DaemonStub()
        conn = loop.call(lambda: _open_foxhound_daemon(stub))
        sync_export = Export(
            loop, AsyncExport(conn, _descriptor("exp-sync"), _unused_stream)
        )
        target = tmp_path / "sync-export.jsonl"

        async def drive() -> None:
            call = await stub.next_msg()
            assert call["params"] == {"export_id": "exp-sync"}
            await stub.next_msg()
            await stub.send_msg(
                {
                    "method": "$/chunk",
                    "params": {
                        "id": call["id"],
                        "offset": 0,
                        "data": base64.b64encode(b'{"sync":1}\n').decode(),
                    },
                }
            )
            await stub.next_msg()
            await stub.send_msg(
                {
                    "id": call["id"],
                    "result": {
                        "size": 11,
                        "sha256": "0" * 64,
                        "run_epoch": 1,
                        "written": False,
                    },
                }
            )

        driver_errors: list[BaseException] = []

        def run_drive() -> None:
            try:
                loop.call(drive)
            except BaseException as exc:
                driver_errors.append(exc)

        thread = threading.Thread(target=run_drive)
        thread.start()
        saved = sync_export.save_as(target)
        thread.join()
        assert not driver_errors
        assert saved.written is False
        assert target.read_bytes() == b'{"sync":1}\n'
        loop.call(conn.close)
    finally:
        loop.stop()

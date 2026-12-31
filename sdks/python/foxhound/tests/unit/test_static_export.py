"""Foxhound `AsyncStaticExport.save_as` and sync `StaticExport.save_as` (ADR 0116).

Verifies Attached direct-path switching, Daemon credited `GFSE` chunk streaming
with atomic folder switch, post-switch `0o300` parent `EACCES` reporting
(`replaced=True`, `durability="uncertain"`, nonretryable `FileWriteFailedError`),
and sync `StaticExport.save_as` via `PrivateLoop` under both `asyncio` and
`trio` (spec #4758, #4867). Mirrors `test_export_daemon.py` and TypeScript's
`static-export.test.ts`.
"""

from __future__ import annotations

import base64
import os
import struct
import sys
import threading
from typing import TYPE_CHECKING

import anyio
import pytest
from goodfetch_collie_client._file_saving import CHUNKS_AHEAD
from goodfetch_collie_client.connection import ATTACHED_ELSEWHERE, Reached
from goodfetch_collie_client.generated.errors import (
    FileWriteFailedError,
    PathNotWritableError,
)
from goodfetch_collie_client.generated.models import (
    WriteDurability,
    WriteSide,
)
from goodfetch_collie_client.portal import PrivateLoop
from goodfetch_foxhound.export import AsyncStaticExport, StaticExport
from goodfetch_foxhound.generated.models import (
    ExportId,
    StaticExportSaved,
)
from goodfetch_foxhound.generated.models import (
    StaticExport as WireStaticExport,
)

from ._fake_engine import InteractiveFakeEngine, open_foxhound_connection

if TYPE_CHECKING:
    from collections.abc import Sequence
    from pathlib import Path

RUNS_AS_ROOT = hasattr(os, "getuid") and os.getuid() == 0
LOCAL_DAEMON = Reached("daemon", "/tmp/goodfetch-home", "/tmp/goodfetch.sock")
_BUNDLE_MAGIC = b"GFSE\x00\x01"


@pytest.fixture(params=["asyncio", "trio"])
def anyio_backend(request: pytest.FixtureRequest) -> str:
    """Runs async tests under both asyncio and Trio (ADR 0081)."""
    return str(request.param)


def _encode_bundle(entries: Sequence[tuple[str, bytes]]) -> bytes:
    parts = [_BUNDLE_MAGIC]
    for rel_path, body in entries:
        path_bytes = rel_path.encode("utf-8")
        parts.append(struct.pack(">I", len(path_bytes)))
        parts.append(path_bytes)
        parts.append(struct.pack(">Q", len(body)))
        parts.append(body)
    parts.append(struct.pack(">I", 0))
    return b"".join(parts)


def _descriptor(export_id: str, digest_char: str) -> WireStaticExport:
    return WireStaticExport(
        export_id=ExportId(export_id),
        run_epoch=1,
        snapshot_sequence=3,
        captured_files=1,
        entry_point="index.html",
        manifest_sha256=digest_char * 64,
        total_bytes=42,
        files=[],
        missing=[],
        written=False,
    )


@pytest.mark.anyio
async def test_async_static_export_save_as_over_attached_sends_absolute_path(
    tmp_path: Path,
) -> None:
    """Attached `AsyncStaticExport.save_as` sends absolute `path` for direct switch."""
    stub = InteractiveFakeEngine()
    conn = await open_foxhound_connection(stub, reached=ATTACHED_ELSEWHERE)
    export_id = f"run-1:1:{'a' * 64}"
    exported = AsyncStaticExport(conn, _descriptor(export_id, "a"))
    target = tmp_path / "attached-out"
    saved_result: StaticExportSaved | None = None

    async def do_save() -> None:
        nonlocal saved_result
        saved_result = await exported.save_as(target)

    async with anyio.create_task_group() as group:
        group.start_soon(do_save)
        call = await stub.next_msg()
        assert call["method"] == "static_export.save_as"
        assert call["params"] == {
            "export_id": export_id,
            "path": str(target.absolute()),
        }
        assert (await stub.next_msg())["params"] == {
            "id": call["id"],
            "credits": CHUNKS_AHEAD,
        }
        await stub.send_msg(
            {
                "id": call["id"],
                "result": {
                    "size": 64,
                    "manifest_sha256": "a" * 64,
                    "files": 2,
                    "written": True,
                    "run_epoch": 1,
                },
            }
        )

    assert saved_result is not None
    assert saved_result.written is True
    assert saved_result.files == 2
    assert saved_result.manifest_sha256 == "a" * 64
    await conn.close()


@pytest.mark.anyio
async def test_async_static_export_save_as_over_daemon_and_post_switch_eacces(
    tmp_path: Path,
) -> None:
    """Daemon `AsyncStaticExport.save_as` unpacks `GFSE` chunks & flags 0o300 EACCES."""
    stub = InteractiveFakeEngine()
    conn = await open_foxhound_connection(stub, reached=LOCAL_DAEMON)
    export_id = f"run-2:1:{'b' * 64}"
    exported = AsyncStaticExport(conn, _descriptor(export_id, "b"))
    target = tmp_path / "nested" / "site"
    bundle = _encode_bundle(
        [
            ("index.html", b"<h1>Offline</h1>"),
            ("missing.json", b"[]"),
            ("manifest.json", b'{"version":1}'),
        ]
    )
    mid = len(bundle) // 2

    async def do_save() -> None:
        saved = await exported.save_as(target)
        assert saved.written is False
        assert saved.files == 3
        assert saved.manifest_sha256 == "b" * 64

    async with anyio.create_task_group() as group:
        group.start_soon(do_save)
        call = await stub.next_msg()
        assert call["method"] == "static_export.save_as"
        assert call["params"] == {"export_id": export_id}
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
                    "data": base64.b64encode(bundle[:mid]).decode(),
                },
            }
        )
        assert (await stub.next_msg())["params"] == {"id": call["id"], "credits": 1}
        await stub.send_msg(
            {
                "method": "$/chunk",
                "params": {
                    "id": call["id"],
                    "offset": mid,
                    "data": base64.b64encode(bundle[mid:]).decode(),
                },
            }
        )
        assert (await stub.next_msg())["params"] == {"id": call["id"], "credits": 1}
        await stub.send_msg(
            {
                "id": call["id"],
                "result": {
                    "size": 42,
                    "manifest_sha256": "b" * 64,
                    "files": 3,
                    "written": False,
                    "run_epoch": 1,
                },
            }
        )

    assert (target / "index.html").read_text() == "<h1>Offline</h1>"
    assert (target / "missing.json").read_text() == "[]"
    assert sorted(p.name for p in (tmp_path / "nested").iterdir()) == ["site"]

    if not RUNS_AS_ROOT and sys.platform != "win32":
        write_only = tmp_path / "write-only"
        write_only.mkdir()
        blocked = write_only / "site"
        blocked.mkdir()
        (blocked / "index.html").write_text("<h1>Old</h1>")
        write_only.chmod(0o300)
        caught: BaseException | None = None
        new_bundle = _encode_bundle([("index.html", b"<h1>New</h1>")])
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
                assert call["params"] == {"export_id": export_id}
                await stub.next_msg()
                await stub.send_msg(
                    {
                        "method": "$/chunk",
                        "params": {
                            "id": call["id"],
                            "offset": 0,
                            "data": base64.b64encode(new_bundle).decode(),
                        },
                    }
                )
                await stub.next_msg()
                await stub.send_msg(
                    {
                        "id": call["id"],
                        "result": {
                            "size": 12,
                            "manifest_sha256": "b" * 64,
                            "files": 1,
                            "written": False,
                            "run_epoch": 1,
                        },
                    }
                )

            assert isinstance(caught, FileWriteFailedError)
            assert not isinstance(caught, PathNotWritableError)
            assert (caught.code, caught.retryable) == ("file_write_failed", False)
            assert caught.typed_details is not None
            assert caught.typed_details.replaced is True
            assert caught.typed_details.durability == WriteDurability.uncertain
            assert caught.typed_details.side == WriteSide.program
            assert caught.typed_details.os_code == "EACCES"
            assert (blocked / "index.html").read_text() == "<h1>New</h1>"
        finally:
            write_only.chmod(0o700)

    await conn.close()


def test_sync_static_export_save_as_over_daemon(tmp_path: Path) -> None:
    """Sync `StaticExport.save_as` streams credited `GFSE` chunks via `PrivateLoop`."""
    loop = PrivateLoop()
    try:
        stub = InteractiveFakeEngine()
        conn = loop.call(lambda: open_foxhound_connection(stub, reached=LOCAL_DAEMON))
        export_id = f"run-sync:1:{'c' * 64}"
        sync_export = StaticExport(
            loop, AsyncStaticExport(conn, _descriptor(export_id, "c"))
        )
        target = tmp_path / "sync-site"
        bundle = _encode_bundle([("index.html", b"<h1>Sync</h1>")])

        async def drive() -> None:
            call = await stub.next_msg()
            assert call["method"] == "static_export.save_as"
            assert call["params"] == {"export_id": export_id}
            await stub.next_msg()
            await stub.send_msg(
                {
                    "method": "$/chunk",
                    "params": {
                        "id": call["id"],
                        "offset": 0,
                        "data": base64.b64encode(bundle).decode(),
                    },
                }
            )
            await stub.next_msg()
            await stub.send_msg(
                {
                    "id": call["id"],
                    "result": {
                        "size": 13,
                        "manifest_sha256": "c" * 64,
                        "files": 1,
                        "written": False,
                        "run_epoch": 1,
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
        assert saved.files == 1
        assert (target / "index.html").read_text() == "<h1>Sync</h1>"
        loop.call(conn.close)
    finally:
        loop.stop()

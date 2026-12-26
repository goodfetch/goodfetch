"""Deterministic T1 Python wheel-size and `tracemalloc` flat-memory tests (#4710)."""

from __future__ import annotations

import base64
import gc
import json
import os
import shutil
import subprocess
import sys
import tracemalloc
import zipfile
from pathlib import Path
from typing import TYPE_CHECKING

import anyio
import anyio.lowlevel
import anyio.to_thread
import pytest
from anyio.abc import ByteStream
from goodfetch_collie_client._file_saving import CHUNKS_AHEAD, save_file
from goodfetch_collie_client._framing import LineReader, Result, object_members
from goodfetch_collie_client.connection import ClientConnection
from goodfetch_collie_client.generated.connection import PROTOCOL_VERSION
from goodfetch_collie_client.generated.errors import ERROR_CLASSES

if TYPE_CHECKING:
    from anyio.streams.memory import MemoryObjectReceiveStream, MemoryObjectSendStream

WORKSPACE_ROOT = Path(__file__).resolve().parents[5]

# Absolute compressed wheel budgets (bytes) for pure-Python SDK packages.
WHEEL_BUDGETS_BYTES: dict[str, tuple[Path, int]] = {
    "goodfetch_collie_client": (
        WORKSPACE_ROOT / "sdks" / "python" / "collie-client",
        640 * 1024,
    ),
    "goodfetch_collie": (
        WORKSPACE_ROOT / "sdks" / "python" / "collie",
        64 * 1024,
    ),
    "goodfetch_foxhound": (
        WORKSPACE_ROOT / "sdks" / "python" / "foxhound",
        384 * 1024,
    ),
}

COMPILED_SUFFIXES = (".so", ".pyd", ".dll", ".dylib")


def test_python_sdk_wheel_size_budgets(tmp_path: Path) -> None:
    """Pure-Python SDK wheels stay pure and within deterministic size ceilings."""
    uv = shutil.which("uv")
    assert uv is not None, "uv executable not found on PATH"
    env = {
        **os.environ,
        "UV_CACHE_DIR": str(tmp_path / "uv-cache"),
        "UV_PYTHON_DOWNLOADS": "never",
    }

    for dist_prefix, (pkg_dir, max_bytes) in WHEEL_BUDGETS_BYTES.items():
        out_dir = tmp_path / dist_prefix
        out_dir.mkdir(parents=True, exist_ok=True)
        built = subprocess.run(
            [
                uv,
                "build",
                "--wheel",
                "--offline",
                "--no-config",
                "--python",
                sys.executable,
                "--out-dir",
                str(out_dir),
                str(pkg_dir),
            ],
            capture_output=True,
            text=True,
            env=env,
            timeout=60,
            check=False,
        )
        assert built.returncode == 0, f"uv build failed for {pkg_dir}:\n{built.stderr}"
        wheels = list(out_dir.glob(f"{dist_prefix}-*.whl"))
        assert len(wheels) == 1, f"expected one wheel for {dist_prefix}, got {wheels}"
        wheel = wheels[0]
        size = wheel.stat().st_size
        assert size <= max_bytes, (
            f"{wheel.name} size {size} B exceeds budget {max_bytes} B"
        )
        with zipfile.ZipFile(wheel) as archive:
            compiled = [
                name
                for name in archive.namelist()
                if name.lower().endswith(COMPILED_SUFFIXES)
            ]
            assert not compiled, f"{wheel.name} contains compiled files: {compiled}"


class _InMemoryStream(ByteStream):
    """Minimal paired AnyIO ByteStream for in-process RPC/file-save tests."""

    def __init__(
        self,
        recv: MemoryObjectReceiveStream[bytes],
        send: MemoryObjectSendStream[bytes],
    ) -> None:
        self._recv = recv
        self._send = send

    async def receive(self, max_bytes: int = 65536) -> bytes:
        del max_bytes
        return await self._recv.receive()

    async def send(self, item: bytes) -> None:
        await self._send.send(bytes(item))

    async def send_eof(self) -> None:
        await self._send.aclose()

    async def aclose(self) -> None:
        await self._recv.aclose()
        await self._send.aclose()


class _PlayedSaveEngine:
    """In-memory RPC responder that streams base64 `$/chunk` payloads."""

    def __init__(self) -> None:
        self.c2e_send, self.c2e_recv = anyio.create_memory_object_stream[bytes](64)
        self.e2c_send, self.e2c_recv = anyio.create_memory_object_stream[bytes](64)
        self._buf = b""

    def client_stream(self) -> ByteStream:
        return _InMemoryStream(self.e2c_recv, self.c2e_send)

    async def next_msg(self) -> dict[str, object]:
        while b"\n" not in self._buf:
            chunk = await self.c2e_recv.receive()
            self._buf += chunk
        line, self._buf = self._buf.split(b"\n", 1)
        parsed = object_members(json.loads(line.decode("utf-8")))
        assert parsed is not None
        return parsed

    async def send_msg(self, payload: dict[str, object]) -> None:
        raw = json.dumps({"jsonrpc": "2.0", **payload}, separators=(",", ":")) + "\n"
        await self.e2c_send.send(raw.encode("utf-8"))


async def _run_save_cycle(
    connection: ClientConnection,
    engine: _PlayedSaveEngine,
    target: Path,
    chunks_b64: list[str],
    chunk_bytes: int,
) -> None:
    async def do_save() -> None:
        await save_file(
            connection,
            "download.save_as",
            {"download_id": "d-mem"},
            target,
            call="save_as",
        )

    async with anyio.create_task_group() as tg:
        tg.start_soon(do_save)
        call = await engine.next_msg()
        credit = await engine.next_msg()
        assert credit["params"] == {"id": call["id"], "credits": CHUNKS_AHEAD}
        for idx, encoded in enumerate(chunks_b64):
            await engine.send_msg(
                {
                    "method": "$/chunk",
                    "params": {
                        "id": call["id"],
                        "offset": idx * chunk_bytes,
                        "data": encoded,
                    },
                }
            )
        for _ in chunks_b64:
            await engine.next_msg()
        await engine.send_msg({"id": call["id"], "result": {"written": False}})


async def _settle_for_memory_snapshot() -> None:
    """Yields loop handles, flushes the LIFO AnyIO worker, and collects GC.

    On free-threaded CPython 3.14t, transient worker frames and wakeup handles
    from `save_file` can still hold a 128 KiB chunk across a single bare
    `gc.collect()`.
    """
    await anyio.lowlevel.checkpoint()
    await anyio.to_thread.run_sync(lambda: None)
    gc.collect()
    gc.collect()


@pytest.mark.anyio
async def test_tracemalloc_flat_memory_across_rpc_decode_and_file_save_cycles(
    tmp_path: Path,
) -> None:
    """Retained heap stays flat across repeated RPC decode and file-save cycles."""
    engine = _PlayedSaveEngine()

    async def greet() -> None:
        hello = await engine.next_msg()
        await engine.send_msg(
            {
                "id": hello["id"],
                "result": {
                    "protocol_version": PROTOCOL_VERSION,
                    "product": "collie",
                    "product_version": "0.0.0",
                },
            }
        )

    connection: ClientConnection | None = None
    async with anyio.create_task_group() as tg:
        tg.start_soon(greet)
        connection = await ClientConnection.open(
            engine.client_stream(),
            needs="collie",
            error_classes=ERROR_CLASSES,
        )
    assert connection is not None

    reader = LineReader()
    sample_frame = (
        json.dumps(
            {
                "jsonrpc": "2.0",
                "id": 42,
                "result": {
                    "url": "https://example.test/page",
                    "status": 200,
                    "headers": {
                        "content-type": "text/html",
                        "cache-control": "no-cache",
                    },
                },
            },
            separators=(",", ":"),
        )
        + "\n"
    ).encode("utf-8")

    chunk_bytes = 32 * 1024
    raw_part = b"goodfetch-flat-memory-payload!!!" * (chunk_bytes // 32)
    part_b64 = base64.b64encode(raw_part).decode("ascii")
    chunks_b64 = [part_b64] * 4  # 128 KiB per save cycle
    target = tmp_path / "cycle.bin"

    # Warmup to populate caches, thread pool, and module state before measuring.
    frames: list[object] = []
    for _ in range(300):
        frames = list(reader.feed(sample_frame))
        assert len(frames) == 1 and isinstance(frames[0], Result)
    for _ in range(3):
        await _run_save_cycle(connection, engine, target, chunks_b64, chunk_bytes)
    assert target.read_bytes() == raw_part * 4

    frames = []
    await _settle_for_memory_snapshot()
    tracemalloc.start()
    try:
        before_current, _ = tracemalloc.get_traced_memory()

        for _ in range(3000):
            frames = list(reader.feed(sample_frame))
            assert len(frames) == 1 and isinstance(frames[0], Result)
            assert object_members(frames[0].result) is frames[0].result
        frames = []

        for _ in range(20):
            await _run_save_cycle(connection, engine, target, chunks_b64, chunk_bytes)

        await _settle_for_memory_snapshot()
        after_current, _ = tracemalloc.get_traced_memory()
    finally:
        tracemalloc.stop()

    await engine.e2c_send.aclose()
    await connection.close()
    assert target.read_bytes() == raw_part * 4
    retained_growth = after_current - before_current
    assert retained_growth < 256 * 1024, (
        f"retained heap grew by {retained_growth} B across 3000 RPC frames and "
        "20 x 128 KiB file-save cycles (budget < 262144 B)"
    )

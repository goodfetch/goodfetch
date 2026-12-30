"""The program's side of file saving (ADR 0116) against the real filesystem.

A file lands whole or not at all, and a failure is `path_not_writable` or
`file_write_failed` with side `program`, its `OSError` chained as the cause.
The save helper over a Connection whose engine the test plays: the engine
writes the path, or streams the bytes for the SDK to write. TypeScript's
`file-saving.test.ts` is its twin.
"""

from __future__ import annotations

import base64
import contextlib
import errno
import hashlib
import json
import os
import shutil
import subprocess
import sys
import threading
import tracemalloc
from datetime import UTC, datetime
from pathlib import Path
from typing import TYPE_CHECKING, cast

import anyio
import pytest
from anyio.abc import ByteStream
from goodfetch_collie_client._file_saving import (
    CHUNKS_AHEAD,
    FileSaving,
    is_unsupported_dir_sync_errno,
    iter_decoded_base64_chunks,
    save_file,
    sync_folder,
    write_file_whole,
)
from goodfetch_collie_client._relink import Reconnect
from goodfetch_collie_client.connection import (
    ATTACHED_ELSEWHERE,
    ClientConnection,
    Reached,
)
from goodfetch_collie_client.generated.errors import (
    ERROR_CLASSES,
    ConnectionLostError,
    EngineOutputInvalidError,
    FileWriteFailedError,
    PathNotWritableError,
    RunNotFoundError,
)
from goodfetch_collie_client.generated.models import (
    Checkpoint as WireCheckpoint,
)
from goodfetch_collie_client.generated.models import (
    Product,
    RunId,
    WriteDurability,
    WriteSide,
)
from goodfetch_collie_client.generated.models import (
    RunTrace as WireRunTrace,
)
from goodfetch_collie_client.generated.operations import OPERATION_CLASSES
from goodfetch_collie_client.goodfetch_error import GoodfetchError
from goodfetch_collie_client.portal import PrivateLoop
from goodfetch_collie_client.run_copies import (
    AsyncCheckpoint,
    AsyncRunTrace,
    Checkpoint,
    RunTrace,
)

if TYPE_CHECKING:
    from collections.abc import AsyncIterator, Awaitable, Callable, Generator

pytestmark = pytest.mark.anyio

RUNS_AS_ROOT = hasattr(os, "getuid") and os.getuid() == 0

TEST_UNSHARE = "/usr/local/libexec/goodfetch-test-tools/unshare"
"""The test-only `unshare` that `ci/os-services.sh setup` installs."""


@pytest.fixture(params=["asyncio", "trio"])
def anyio_backend(request: pytest.FixtureRequest) -> str:
    """Each test runs on asyncio and on Trio (ADR 0081)."""
    return str(request.param)


async def failure(awaitable: object) -> BaseException:
    """The error `awaitable` raises."""
    try:
        await awaitable  # type: ignore[misc]
    except Exception as error:
        return error
    message = "the write succeeded"
    raise AssertionError(message)


def names_in(folder: Path) -> list[str]:
    """The names in `folder`, the temporary files among them."""
    return sorted(entry.name for entry in folder.iterdir())


async def csv_parts() -> AsyncIterator[bytes]:
    """A small CSV file in two parts."""
    yield b"a,b\n"
    yield b"1,2\n"


async def test_makes_the_missing_folders_and_leaves_only_the_file(
    tmp_path: Path,
) -> None:
    """Missing parent folders are made, and no temporary file is left."""
    path = tmp_path / "a" / "b" / "report.pdf"

    await write_file_whole(path, b"%PDF", call="save_as")

    assert path.read_bytes() == b"%PDF"
    assert names_in(path.parent) == ["report.pdf"]


async def test_resolves_a_relative_path_against_the_working_directory(
    tmp_path: Path,
) -> None:
    """A relative path lands under the working directory."""
    before = Path.cwd()
    os.chdir(tmp_path)
    try:
        await write_file_whole(Path("out") / "page.html", b"<html>", call="save_as")
    finally:
        os.chdir(before)

    assert (tmp_path / "out" / "page.html").read_bytes() == b"<html>"


async def test_replaces_a_file_at_the_path_whole_from_parts(tmp_path: Path) -> None:
    """A repeat write replaces the earlier file whole."""
    path = tmp_path / "data.csv"
    path.write_text("what it held, and longer than the new file")

    await write_file_whole(path, csv_parts(), call="save_as")

    assert path.read_bytes() == b"a,b\n1,2\n"
    assert names_in(tmp_path) == ["data.csv"]


async def test_bounds_partial_sibling_name_for_245_byte_filename(
    tmp_path: Path,
) -> None:
    """A 245-byte filename falls back to `.gf.<hex>.partial` to stay <= 255 bytes."""
    long_name = f"{'a' * 245}.bin"
    path = tmp_path / long_name

    await write_file_whole(path, b"long-name-bytes", call="save_as")

    assert path.read_bytes() == b"long-name-bytes"
    assert names_in(tmp_path) == [long_name]


@pytest.mark.skipif(
    RUNS_AS_ROOT or sys.platform == "win32", reason="permissions bind a user, not root"
)
async def test_raises_path_not_writable_in_a_folder_the_user_cannot_write(
    tmp_path: Path,
) -> None:
    """An unwritable folder: `path_not_writable`, the `OSError` its cause."""
    locked = tmp_path / "locked"
    locked.mkdir()
    locked.chmod(0o500)
    path = locked / "report.pdf"
    try:
        error = await failure(write_file_whole(path, b"%PDF", call="save_as"))
    finally:
        locked.chmod(0o700)

    assert isinstance(error, PathNotWritableError)
    assert (error.code, error.retryable) == ("path_not_writable", False)
    assert error.fix == "Give `save_as` a path in a folder this user can write."
    assert error.details == {
        "reason": "permission_denied",
        "os_code": "EACCES",
        "path": str(path),
    }
    assert isinstance(error.__cause__, PermissionError)
    assert names_in(locked) == []


async def test_raises_path_not_writable_naming_a_folder_at_the_path(
    tmp_path: Path,
) -> None:
    """A folder at the path: `path_not_writable`, `is_a_directory`."""
    path = tmp_path / "taken"
    path.mkdir()

    error = await failure(write_file_whole(path, b"x", call="save_as"))

    assert isinstance(error, PathNotWritableError)
    assert error.fix == "Give `save_as` a file name, not a folder."
    assert error.details["reason"] == "is_a_directory"


async def test_raises_path_not_writable_when_a_parent_folder_is_a_file(
    tmp_path: Path,
) -> None:
    """A file where a folder should be: `path_not_writable`, `not_a_directory`."""
    (tmp_path / "plain").write_text("a file")
    path = tmp_path / "plain" / "inner" / "report.pdf"

    error = await failure(write_file_whole(path, b"x", call="save_as"))

    assert isinstance(error, PathNotWritableError)
    assert (
        error.fix
        == "Give `save_as` a path whose parent folders are folders, not files."
    )
    assert error.details["reason"] == "not_a_directory"
    assert isinstance(error.__cause__, OSError)


async def test_leaves_the_path_as_it_was_when_cancelled_mid_write(
    tmp_path: Path,
) -> None:
    """A deadline mid-write removes the temporary file."""
    path = tmp_path / "data.csv"
    path.write_text("what it held")

    async def endless() -> AsyncIterator[bytes]:
        yield b"first part\n"
        await anyio.sleep_forever()
        yield b"never"

    with anyio.move_on_after(0.2):
        await write_file_whole(path, endless(), call="save_as")

    assert path.read_text() == "what it held"
    assert names_in(tmp_path) == ["data.csv"]


async def test_abort_removes_the_temporary_file(tmp_path: Path) -> None:
    """An aborted write leaves the path as it was."""
    path = tmp_path / "data.csv"
    path.write_text("what it held")

    saving = await FileSaving.create(path, call="save_as")
    await saving.write(b"half a file")
    assert len([name for name in names_in(tmp_path) if name.endswith(".partial")]) == 1
    await saving.abort()

    assert path.read_text() == "what it held"
    assert names_in(tmp_path) == ["data.csv"]


@contextlib.contextmanager
def small_filesystem(folder: Path, size: int) -> Generator[Path]:
    """A tmpfs of `size` bytes over `folder`, as this process reaches it."""
    folder.mkdir()
    unshare = TEST_UNSHARE if Path(TEST_UNSHARE).exists() else shutil.which("unshare")
    assert unshare is not None, "no `unshare`: run `ci/os-services.sh setup`"
    sleeper = subprocess.Popen(
        [
            unshare,
            "--user",
            "--map-root-user",
            "--mount",
            "sh",
            "-c",
            'mount -t tmpfs -o size="$2" tmpfs "$1" && touch "$1/.mounted" '
            "&& exec sleep 600",
            "sh",
            str(folder),
            str(size),
        ],
        stdin=subprocess.DEVNULL,
    )
    try:
        inside = Path("/proc", str(sleeper.pid), "root", *folder.parts[1:])
        marker = inside / ".mounted"
        for _ in range(500):
            if marker.exists():
                marker.unlink()
                break
            subprocess.run(["sleep", "0.01"], check=True)
        else:
            pytest.fail(
                f"`{unshare}` mounted no tmpfs over {folder}: "
                "run `ci/os-services.sh setup`"
            )
        yield inside
    finally:
        sleeper.kill()
        sleeper.wait()


@pytest.mark.skipif(
    sys.platform != "linux", reason="a tmpfs in a user namespace is Linux's"
)
async def test_raises_file_write_failed_on_a_full_filesystem_keeping_the_file(
    tmp_path: Path,
) -> None:
    """A full filesystem: `file_write_failed`, side `program`, nothing replaced."""
    with small_filesystem(tmp_path / "small", 64 * 1024) as inside:
        path = inside / "data.bin"
        path.write_text("what it held")

        error = await failure(write_file_whole(path, bytes(256 * 1024), call="save_as"))

        assert isinstance(error, FileWriteFailedError)
        assert (error.code, error.retryable) == ("file_write_failed", False)
        assert error.details == {
            "reason": "storage_full",
            "os_code": "ENOSPC",
            "path": str(path),
            "side": "program",
        }
        assert isinstance(error.__cause__, OSError)
        assert path.read_text() == "what it held"
        assert names_in(inside) == ["data.bin"]


class PlayedEngine(ByteStream):
    """The engine's side of an in-memory transport the test plays."""

    def __init__(self) -> None:
        """Opens both directions."""
        self._to_client_send, self._to_client = anyio.create_memory_object_stream[
            bytes
        ](max_buffer_size=1024)
        self._from_client_send, self._from_client = anyio.create_memory_object_stream[
            bytes
        ](max_buffer_size=1024)
        self._pending = b""

    # The Client's side.
    async def receive(self, max_bytes: int = 65536) -> bytes:
        """The engine's next bytes."""
        del max_bytes
        return await self._to_client.receive()

    async def send(self, item: bytes) -> None:
        """Takes the Client's bytes."""
        await self._from_client_send.send(item)

    async def send_eof(self) -> None:
        """Closes the Client's end; the engine's ends with it."""
        await self._from_client_send.aclose()
        await self._to_client_send.aclose()

    async def aclose(self) -> None:
        """Closes both ends."""
        await self.send_eof()

    # The engine's side.
    async def next(self) -> dict[str, object]:
        """The next message the Client wrote."""
        while b"\n" not in self._pending:
            self._pending += await self._from_client.receive()
        line, self._pending = self._pending.split(b"\n", 1)
        message: dict[str, object] = json.loads(line)
        return message

    async def play(self, message: dict[str, object]) -> None:
        """Sends the Client one message."""
        await self._to_client_send.send(
            json.dumps({"jsonrpc": "2.0", **message}).encode() + b"\n"
        )

    async def play_raw(self, payload: bytes) -> None:
        """Sends the Client raw framed bytes in one transport burst."""
        await self._to_client_send.send(payload)


LOCAL_DAEMON = Reached("daemon", "/tmp/goodfetch-home", "/tmp/goodfetch.sock")
REMOTE_DAEMON = Reached("remote", None, "https://daemon.example/rpc")


async def connected(
    engine: PlayedEngine, *, reached: Reached = ATTACHED_ELSEWHERE
) -> ClientConnection:
    """A Connection to `engine`, past its hello."""
    connection: ClientConnection | None = None

    async def open_it() -> None:
        nonlocal connection
        connection = await ClientConnection.open(
            engine,
            needs=Product.collie,
            error_classes=ERROR_CLASSES,
            reached=reached,
        )

    async with anyio.create_task_group() as group:
        group.start_soon(open_it)
        hello = await engine.next()
        await engine.play(
            {
                "id": hello["id"],
                "result": {
                    "protocol_version": "0.1",
                    "product": "collie",
                    "product_version": "0.1.0",
                    "engine_instance": "0123456789abcdef",
                },
            }
        )
    assert connection is not None
    return connection


def chunk(call_id: object, offset: int, data: bytes) -> dict[str, object]:
    """A `$/chunk` notification of the call `call_id`."""
    return {
        "method": "$/chunk",
        "params": {
            "id": call_id,
            "offset": offset,
            "data": base64.b64encode(data).decode(),
        },
    }


async def test_gives_a_local_engine_the_absolute_path_and_writes_nothing_when_it_wrote(
    tmp_path: Path,
) -> None:
    """A local engine gets the absolute path; its write is the file."""
    engine = PlayedEngine()
    connection = await connected(engine)
    path = tmp_path / "report.pdf"
    result: object = None
    call: dict[str, object] = {}
    credit: dict[str, object] = {}

    async def save() -> None:
        nonlocal result
        result = await save_file(
            connection, "download.save_as", {"download_id": "d1"}, path, call="save_as"
        )

    async with anyio.create_task_group() as group:
        group.start_soon(save)
        call = await engine.next()
        credit = await engine.next()
        await engine.play({"id": call["id"], "result": {"written": True}})

    assert result == {"written": True}
    assert call["method"] == "download.save_as"
    assert call["params"] == {"download_id": "d1", "path": str(path)}
    assert credit["params"] == {"id": call["id"], "credits": 16}
    assert names_in(tmp_path) == []
    await connection.close()


async def test_writes_the_chunks_the_engine_streams_when_it_did_not_write(
    tmp_path: Path,
) -> None:
    """The chunks the engine streams under credits are written whole."""
    engine = PlayedEngine()
    connection = await connected(engine)
    path = tmp_path / "out" / "data.csv"

    async def save() -> None:
        await save_file(
            connection, "download.save_as", {"download_id": "d1"}, path, call="save_as"
        )

    async with anyio.create_task_group() as group:
        group.start_soon(save)
        call = await engine.next()
        await engine.next()
        await engine.play(chunk(call["id"], 0, b"a,b\n"))
        await engine.play(chunk(call["id"], 4, b"1,2\n"))
        # Each chunk written grants one more credit.
        assert (await engine.next())["params"] == {"id": call["id"], "credits": 1}
        assert (await engine.next())["params"] == {"id": call["id"], "credits": 1}
        await engine.play({"id": call["id"], "result": {"written": False}})

    assert path.read_bytes() == b"a,b\n1,2\n"
    assert names_in(path.parent) == ["data.csv"]
    await connection.close()


async def test_leaves_the_path_as_it_was_when_the_engine_fails_the_call_mid_stream(
    tmp_path: Path,
) -> None:
    """The engine's failure mid-stream leaves the path as it was."""
    engine = PlayedEngine()
    connection = await connected(engine)
    path = tmp_path / "data.csv"
    path.write_text("what it held")
    error: BaseException | None = None

    async def save() -> None:
        nonlocal error
        error = await failure(
            save_file(
                connection,
                "download.save_as",
                {"download_id": "d1"},
                path,
                call="save_as",
            )
        )

    async with anyio.create_task_group() as group:
        group.start_soon(save)
        call = await engine.next()
        await engine.next()
        await engine.play(chunk(call["id"], 0, b"half"))
        await engine.next()
        await engine.play(
            {
                "id": call["id"],
                "error": {
                    "code": -32000,
                    "message": "the page crashed",
                    "data": {"code": "page_crashed", "retryable": True},
                },
            }
        )

    assert getattr(error, "code", None) == "page_crashed"
    assert path.read_text() == "what it held"
    assert names_in(tmp_path) == ["data.csv"]
    await connection.close()


async def test_rejects_hostile_paths_before_calling_engine_or_writing(
    tmp_path: Path,
) -> None:
    """Hostile paths fail with `path_not_writable` in local and streamed saves."""
    engine = PlayedEngine()
    connection = await connected(engine)
    hostile_paths = [
        "../escape.json",
        str(tmp_path / ".." / "escape.json"),
        str(tmp_path / "CON"),
        str(tmp_path / "aux.txt"),
        f"{tmp_path}/trailing.",
        f"{tmp_path}/trailing ",
        f"{tmp_path}/bad\x00name.json",
        f"{tmp_path}/bad\x07name.json",
        "\\\\?\\C:\\evil.json",
        "\\\\.\\pipe\\evil",
        "\\\\host\\share\\evil.json",
        f"{tmp_path}/file.json:stream",
        f"{tmp_path}/bad<name>.json",
        f"{tmp_path}/{'a' * 256}.json",
        f"{tmp_path}/cafe\u0301.json",
        ".",
        f"{tmp_path}/.",
    ]

    for hostile in hostile_paths:
        write_error = await failure(write_file_whole(hostile, b"{}", call="save_as"))
        assert isinstance(write_error, PathNotWritableError), hostile
        assert write_error.details["reason"] == "invalid_filename", hostile
        assert write_error.details["path"] == hostile

        save_error = await failure(
            save_file(
                connection,
                "export.save_as",
                {"export_id": "e1"},
                hostile,
                call="save_as",
            )
        )
        assert isinstance(save_error, PathNotWritableError), hostile
        assert save_error.details["reason"] == "invalid_filename", hostile

    assert names_in(tmp_path) == []
    await connection.close()


async def test_allows_leading_and_intermediate_current_dir_segments(
    tmp_path: Path,
) -> None:
    """`./out.json` and `dir/./nested.json` are accepted save paths (ADR 0116)."""
    before = Path.cwd()
    os.chdir(tmp_path)
    try:
        await write_file_whole("./out.json", b"{}", call="save_as")
        await write_file_whole("dir/./nested.json", b"[]", call="save_as")
    finally:
        os.chdir(before)

    assert (tmp_path / "out.json").read_bytes() == b"{}"
    assert (tmp_path / "dir" / "nested.json").read_bytes() == b"[]"


async def test_streams_multi_megabyte_base64_transfer_with_bounded_decode_peak(
    tmp_path: Path,
) -> None:
    """Multi-megabyte transfers stream cleanly and decode in bounded slices."""
    engine = PlayedEngine()
    connection = await connected(engine)
    path = tmp_path / "large.bin"
    # 4 MiB across 8 x 512 KiB chunks, with varied bytes to check integrity.
    chunk_size = 512 * 1024
    total_chunks = 8
    expected_hash = hashlib.sha256()
    raw_chunks = [
        bytes((i * 31 + j) & 0xFF for j in range(chunk_size))
        for i in range(total_chunks)
    ]
    for raw in raw_chunks:
        expected_hash.update(raw)

    async def save() -> None:
        await save_file(
            connection,
            "download.save_as",
            {"download_id": "d-mb"},
            path,
            call="save_as",
        )

    async with anyio.create_task_group() as group:
        group.start_soon(save)
        call = await engine.next()
        credit = await engine.next()
        assert credit["params"] == {"id": call["id"], "credits": CHUNKS_AHEAD}
        offset = 0
        for raw in raw_chunks:
            await engine.play(chunk(call["id"], offset, raw))
            offset += len(raw)
        for _ in range(total_chunks):
            assert (await engine.next())["params"] == {"id": call["id"], "credits": 1}
        await engine.play({"id": call["id"], "result": {"written": False}})

    written = path.read_bytes()
    assert len(written) == chunk_size * total_chunks
    assert hashlib.sha256(written).hexdigest() == expected_hash.hexdigest()
    assert names_in(tmp_path) == ["large.bin"]
    await connection.close()

    # Decoding a single 3 MiB base64 payload must slice incrementally rather than
    # allocating a single 3 MiB decoded bytes object at once.
    big_raw = (b"0123456789abcdef" * 64) * (3 * 1024)
    big_b64 = base64.b64encode(big_raw).decode("ascii")
    sliced_path = tmp_path / "sliced.bin"
    saving = await FileSaving.create(sliced_path, call="save_as")
    tracemalloc.start()
    try:
        tracemalloc.reset_peak()
        await saving.write_base64(big_b64)
        _, peak_bytes = tracemalloc.get_traced_memory()
    finally:
        tracemalloc.stop()
    await saving.finish()
    assert sliced_path.read_bytes() == big_raw
    # Full-payload decode would allocate >= 3 MiB; bounded slicing stays < 1 MiB.
    assert peak_bytes < 1024 * 1024, f"base64 decode peak too high: {peak_bytes} B"


async def test_rejects_unbounded_chunk_flood_past_credit_bound(
    tmp_path: Path,
) -> None:
    """Flooding more than `CHUNKS_AHEAD` chunks without credits aborts cleanly."""
    engine = PlayedEngine()
    connection = await connected(engine)
    path = tmp_path / "bounded.bin"
    path.write_bytes(b"original")
    error: BaseException | None = None

    async def save() -> None:
        nonlocal error
        error = await failure(
            save_file(
                connection,
                "download.save_as",
                {"download_id": "d-flood"},
                path,
                call="save_as",
            )
        )

    async with anyio.create_task_group() as group:
        group.start_soon(save)
        call = await engine.next()
        await engine.next()
        # Deliver CHUNKS_AHEAD + 4 chunks in a single transport burst so the
        # synchronous notification callback cannot drain before exceeding bound.
        burst = b"".join(
            (
                json.dumps(
                    {"jsonrpc": "2.0", **chunk(call["id"], idx * 4, b"abcd")},
                    separators=(",", ":"),
                )
                + "\n"
            ).encode()
            for idx in range(CHUNKS_AHEAD + 4)
        )
        await engine.play_raw(burst)
        # Answer any cancel or finish so the task group terminates promptly.
        await engine.play({"id": call["id"], "result": {"written": False}})

    assert isinstance(error, EngineOutputInvalidError)
    assert path.read_bytes() == b"original"
    assert names_in(tmp_path) == ["bounded.bin"]
    await connection.close()


def test_iter_decoded_base64_chunks_matches_b64decode_across_edge_cases() -> None:
    """Sliced decoding matches `base64.b64decode` on whitespace, padding, and empty."""
    samples = [
        b"",
        b"a",
        b"ab",
        b"abc",
        b"hello world! " * 37,
    ]
    for raw in samples:
        encoded = base64.b64encode(raw).decode("ascii")
        assert b"".join(iter_decoded_base64_chunks(encoded, slice_chars=12)) == raw
        wrapped = "\n".join(encoded[i : i + 7] for i in range(0, len(encoded), 7))
        assert b"".join(iter_decoded_base64_chunks(wrapped, slice_chars=8)) == raw


@pytest.mark.parametrize(
    "reached",
    [
        pytest.param(LOCAL_DAEMON, id="local-daemon"),
        pytest.param(REMOTE_DAEMON, id="remote-daemon"),
    ],
)
async def test_omits_path_for_daemon_via_checkpoint_and_trace(
    tmp_path: Path,
    reached: Reached,
) -> None:
    """Local and remote Daemons receive no `path` and stream credited chunks."""
    engine = PlayedEngine()
    connection = await connected(engine, reached=reached)
    cp_path = tmp_path / reached.kind / "cp.sqlite"
    trace_path = tmp_path / reached.kind / "trace.zip"

    checkpoint = AsyncCheckpoint(
        connection,
        WireCheckpoint(
            run_id=RunId("run-1"),
            location="/engine/cp.sqlite",
            size=8,
            digest="0" * 64,
            run_epoch=1,
            journal_position=2,
            time=datetime(2026, 12, 15, tzinfo=UTC),
        ),
    )
    cp_call: dict[str, object] = {}

    async def save_cp(cp: AsyncCheckpoint = checkpoint, target: Path = cp_path) -> None:
        saved = await cp.save_as(target)
        assert saved.written is False

    async with anyio.create_task_group() as group:
        group.start_soon(save_cp)
        cp_call = await engine.next()
        credit = await engine.next()
        assert credit["params"] == {"id": cp_call["id"], "credits": CHUNKS_AHEAD}
        await engine.play(chunk(cp_call["id"], 0, b"cp-bytes"))
        assert (await engine.next())["params"] == {
            "id": cp_call["id"],
            "credits": 1,
        }
        await engine.play(
            {
                "id": cp_call["id"],
                "result": {
                    "size": 8,
                    "digest": "0" * 64,
                    "run_epoch": 1,
                    "written": False,
                },
            }
        )

    assert cp_call["method"] == "checkpoint.save_as"
    assert cp_call["params"] == {
        "run_id": "run-1",
        "location": "/engine/cp.sqlite",
    }
    assert cp_path.read_bytes() == b"cp-bytes"

    trace = AsyncRunTrace(
        connection,
        WireRunTrace(
            run_id=RunId("run-1"),
            location="/engine/trace.zip",
            size=11,
            digest="1" * 64,
        ),
    )
    trace_call: dict[str, object] = {}

    async def save_trace(tr: AsyncRunTrace = trace, target: Path = trace_path) -> None:
        saved = await tr.save_as(target)
        assert saved.written is False

    async with anyio.create_task_group() as group:
        group.start_soon(save_trace)
        trace_call = await engine.next()
        credit = await engine.next()
        assert credit["params"] == {
            "id": trace_call["id"],
            "credits": CHUNKS_AHEAD,
        }
        await engine.play(chunk(trace_call["id"], 0, b"trace-bytes"))
        assert (await engine.next())["params"] == {
            "id": trace_call["id"],
            "credits": 1,
        }
        await engine.play(
            {
                "id": trace_call["id"],
                "result": {
                    "size": 11,
                    "digest": "1" * 64,
                    "written": False,
                },
            }
        )

    assert trace_call["method"] == "trace.save_as"
    assert trace_call["params"] == {
        "run_id": "run-1",
        "location": "/engine/trace.zip",
    }
    assert trace_path.read_bytes() == b"trace-bytes"
    assert names_in(tmp_path / reached.kind) == ["cp.sqlite", "trace.zip"]
    await connection.close()


def require_write_only_folder() -> None:
    """The test needs a folder the caller can write but cannot open for reading."""
    if RUNS_AS_ROOT or sys.platform == "win32":
        pytest.skip("Simulating EACCES with chmod needs a non-root POSIX user")


async def test_post_install_dir_open_eacces_reports_replaced_durability_uncertain(
    tmp_path: Path,
) -> None:
    """Post-install dir-open EACCES reports file_write_failed with replaced=True."""
    require_write_only_folder()
    write_only = tmp_path / "write-only"
    write_only.mkdir()
    target = write_only / "checkpoint.sqlite"
    target.write_bytes(b"prior-bytes")
    write_only.chmod(0o300)

    try:
        engine = PlayedEngine()
        connection = await connected(engine, reached=LOCAL_DAEMON)
        checkpoint = AsyncCheckpoint(
            connection,
            WireCheckpoint(
                run_id=RunId("run-1"),
                location="/engine/cp.sqlite",
                size=9,
                digest="0" * 64,
                run_epoch=1,
                journal_position=2,
                time=datetime(2026, 12, 15, tzinfo=UTC),
            ),
        )
        error: BaseException | None = None

        async def save() -> None:
            nonlocal error
            error = await failure(checkpoint.save_as(target))

        async with anyio.create_task_group() as group:
            group.start_soon(save)
            call = await engine.next()
            await engine.next()
            await engine.play(chunk(call["id"], 0, b"new-bytes"))
            await engine.next()
            await engine.play(
                {
                    "id": call["id"],
                    "result": {
                        "size": 9,
                        "digest": "0" * 64,
                        "run_epoch": 1,
                        "written": False,
                    },
                }
            )

        assert isinstance(error, FileWriteFailedError)
        assert not isinstance(error, PathNotWritableError)
        assert (error.code, error.retryable) == ("file_write_failed", False)
        assert error.details == {
            "reason": "permission_denied",
            "os_code": "EACCES",
            "path": str(target),
            "side": "program",
            "replaced": True,
            "durability": "uncertain",
        }
        typed = error.typed_details
        assert typed is not None
        assert typed.reason == "permission_denied"
        assert typed.os_code == "EACCES"
        assert typed.path == str(target)
        assert typed.side == WriteSide.program
        assert typed.replaced is True
        assert typed.durability == WriteDurability.uncertain
        assert isinstance(error.__cause__, PermissionError)
        assert "holds what it held before" not in str(error)
        assert "nothing was written there" not in str(error)
        assert error.fix is not None
        assert "save_as" in error.fix
        # Independent reader sees newly installed bytes; zero partial files remain.
        assert target.read_bytes() == b"new-bytes"
        write_only.chmod(0o700)
        assert names_in(write_only) == ["checkpoint.sqlite"]
        await connection.close()
    finally:
        write_only.chmod(0o700)


async def test_intervening_writer_untouched_after_post_install_sync_failure_and_abort(
    tmp_path: Path,
) -> None:
    """Writer B's replacement is never rolled back or unlinked by Writer A."""
    require_write_only_folder()
    write_only = tmp_path / "intervening"
    write_only.mkdir()
    target = write_only / "data.bin"
    target.write_bytes(b"prior")
    write_only.chmod(0o300)

    try:
        saving = await FileSaving.create(target, call="save_as")
        await saving.write(b"writer-A")
        error = await failure(saving.finish())
        assert isinstance(error, FileWriteFailedError)
        assert error.details.get("replaced") is True
        assert error.details.get("durability") == "uncertain"

        target.write_bytes(b"writer-B")
        await saving.abort()
        assert target.read_bytes() == b"writer-B"
    finally:
        write_only.chmod(0o700)


async def test_pre_install_rename_failure_and_cancel_before_finish_preserve_prior(
    tmp_path: Path,
) -> None:
    """Rename failure and pre-finish cancel keep prior state and clean partials."""
    dir_target = tmp_path / "becomes-dir"
    saving_dir = await FileSaving.create(dir_target, call="save_as")
    await saving_dir.write(b"payload")
    dir_target.mkdir()
    rename_err = await failure(saving_dir.finish())
    assert isinstance(rename_err, PathNotWritableError)
    assert names_in(tmp_path) == ["becomes-dir"]

    # Cancelled before finish starts: prior bytes preserved, partial removed.
    target = tmp_path / "cancel-before-finish.bin"
    target.write_bytes(b"keep-me")
    saving_cancel = await FileSaving.create(target, call="save_as")
    await saving_cancel.write(b"discard-me")
    with anyio.CancelScope() as scope:
        scope.cancel()
        await saving_cancel.finish()
    assert target.read_bytes() == b"keep-me"
    assert names_in(tmp_path) == ["becomes-dir", "cancel-before-finish.bin"]


def test_sync_checkpoint_and_run_trace_over_daemon(tmp_path: Path) -> None:
    """Sync Checkpoint/RunTrace stream credited chunks and report sync EACCES."""
    loop = PrivateLoop()
    try:
        engine = PlayedEngine()

        async def open_and_serve() -> tuple[
            ClientConnection, AsyncCheckpoint, AsyncRunTrace
        ]:
            conn = await connected(engine, reached=LOCAL_DAEMON)
            cp = AsyncCheckpoint(
                conn,
                WireCheckpoint(
                    run_id=RunId("run-sync"),
                    location="/engine/cp.sqlite",
                    size=9,
                    digest="0" * 64,
                    run_epoch=1,
                    journal_position=2,
                    time=datetime(2026, 12, 15, tzinfo=UTC),
                ),
            )
            tr = AsyncRunTrace(
                conn,
                WireRunTrace(
                    run_id=RunId("run-sync"),
                    location="/engine/trace.zip",
                    size=10,
                    digest="1" * 64,
                ),
            )
            return conn, cp, tr

        conn, async_cp, async_tr = loop.call(open_and_serve)
        sync_cp = Checkpoint(loop, async_cp)
        sync_tr = RunTrace(loop, async_tr)

        cp_path = tmp_path / "sync-cp.sqlite"
        tr_path = tmp_path / "sync-trace.zip"

        async def drive_cp() -> None:
            call = await engine.next()
            assert "path" not in cast("dict[str, object]", call["params"])
            await engine.next()
            await engine.play(chunk(call["id"], 0, b"sync-data"))
            await engine.next()
            await engine.play(
                {
                    "id": call["id"],
                    "result": {
                        "size": 9,
                        "digest": "0" * 64,
                        "run_epoch": 1,
                        "written": False,
                    },
                }
            )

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

        thread_cp = run_driver(drive_cp)
        saved_cp = sync_cp.save_as(cp_path)
        thread_cp.join()
        assert not driver_errors
        assert saved_cp.written is False
        assert cp_path.read_bytes() == b"sync-data"

        if not RUNS_AS_ROOT and sys.platform != "win32":
            write_only = tmp_path / "sync-write-only"
            write_only.mkdir()
            tr_target = write_only / "trace.zip"
            tr_target.write_bytes(b"old-trace")
            write_only.chmod(0o300)
            try:

                async def drive_tr() -> None:
                    call = await engine.next()
                    assert "path" not in cast("dict[str, object]", call["params"])
                    await engine.next()
                    await engine.play(chunk(call["id"], 0, b"new-trace!"))
                    await engine.next()
                    await engine.play(
                        {
                            "id": call["id"],
                            "result": {
                                "size": 10,
                                "digest": "1" * 64,
                                "written": False,
                            },
                        }
                    )

                thread_tr = run_driver(drive_tr)
                with pytest.raises(FileWriteFailedError) as exc_info:
                    sync_tr.save_as(tr_target)
                thread_tr.join()
                assert not driver_errors
                assert exc_info.value.details["replaced"] is True
                assert exc_info.value.details["durability"] == "uncertain"
                assert tr_target.read_bytes() == b"new-trace!"
            finally:
                write_only.chmod(0o700)
        else:
            del tr_path

        loop.call(conn.close)
    finally:
        loop.stop()


_DIR_SYNC_ERRNO_CASES = [
    pytest.param(code, expected, id=name)
    for name, expected in (
        ("EINVAL", True),
        ("ENOTSUP", True),
        ("EOPNOTSUPP", True),
        ("ENOSYS", True),
        ("EIO", False),
        ("ENOSPC", False),
        ("EDQUOT", False),
        ("EROFS", False),
        ("EACCES", False),
        ("EPERM", False),
        ("EBADF", False),
        ("ENOENT", False),
    )
    if isinstance(code := getattr(errno, name, None), int)
] + [pytest.param(None, False, id="none")]


@pytest.mark.parametrize(("code", "expected"), _DIR_SYNC_ERRNO_CASES)
def test_unsupported_dir_sync_errno_filter(
    code: int | None,
    expected: bool,
) -> None:
    """Only documented unsupported fsync errnos are ignored."""
    assert is_unsupported_dir_sync_errno(code) is expected


def test_sync_folder_real_os_controls(tmp_path: Path) -> None:
    """Real OS controls: EINVAL on /dev/null is ignored; open errors propagate."""
    if sys.platform == "win32":
        sync_folder(tmp_path)
        return
    sync_folder(Path("/dev/null"))
    with pytest.raises(FileNotFoundError):
        sync_folder(tmp_path / "missing-dir")


async def test_bounded_wire_messages_across_three_credited_daemon_saves_and_control(
    tmp_path: Path,
) -> None:
    """Three Daemon saves emit bounded messages; disabled control emits no credits."""
    engine = PlayedEngine()
    connection = await connected(engine, reached=LOCAL_DAEMON)

    for idx in range(3):
        target = tmp_path / f"credited-{idx}.bin"

        async def save(i: int = idx, path: Path = target) -> None:
            await save_file(
                connection,
                "checkpoint.save_as",
                {"run_id": "run-e1", "location": f"/engine/cp-{i}.sqlite"},
                path,
                call="save_as",
            )

        async with anyio.create_task_group() as group:
            group.start_soon(save)
            call = await engine.next()
            assert "path" not in cast("dict[str, object]", call["params"])
            assert (await engine.next())["params"] == {
                "id": call["id"],
                "credits": CHUNKS_AHEAD,
            }
            for chunk_idx in range(2):
                await engine.play(
                    chunk(call["id"], chunk_idx * 4, f"p{idx}-{chunk_idx}".encode())
                )
                assert (await engine.next())["params"] == {
                    "id": call["id"],
                    "credits": 1,
                }
            await engine.play(
                {
                    "id": call["id"],
                    "result": {
                        "size": 8,
                        "digest": "0" * 64,
                        "run_epoch": 1,
                        "written": False,
                    },
                }
            )
        assert target.read_text() == f"p{idx}-0p{idx}-1"

    # Disabled control: 3 non-save RPCs emit zero $/credit notifications.
    for _ in range(3):

        async def info() -> None:
            await connection.raw("engine.info", {})

        async with anyio.create_task_group() as group:
            group.start_soon(info)
            call = await engine.next()
            assert call["method"] == "engine.info"
            await engine.play({"id": call["id"], "result": {"product": "collie"}})

    await connection.close()


async def test_remote_drop_interrupts_credited_save_without_auto_resend(
    tmp_path: Path,
) -> None:
    """Mid-transfer remote drop raises connection_lost, never auto-resends."""
    first = PlayedEngine()
    second = PlayedEngine()
    connection: ClientConnection | None = None

    async def reopen() -> ByteStream:
        return second

    async def open_it() -> None:
        nonlocal connection
        connection = await ClientConnection.open(
            first,
            needs=Product.collie,
            error_classes=ERROR_CLASSES,
            reached=REMOTE_DAEMON,
            reconnect=Reconnect(
                operation_classes=OPERATION_CLASSES,
                reopen=reopen,
            ),
        )

    async with anyio.create_task_group() as group:
        group.start_soon(open_it)
        hello1 = await first.next()
        await first.play(
            {
                "id": hello1["id"],
                "result": {
                    "protocol_version": "0.1",
                    "product": "collie",
                    "product_version": "0.1.0",
                    "engine_instance": "0123456789abcdef",
                },
            }
        )
    assert connection is not None

    cp_bytes = b"cp-bytes!!"
    cp_digest = hashlib.sha256(cp_bytes).hexdigest()
    checkpoint = AsyncCheckpoint(
        connection,
        WireCheckpoint(
            run_id=RunId("run-4921"),
            location="/engine/cp.sqlite",
            size=len(cp_bytes),
            digest=cp_digest,
            run_epoch=1,
            journal_position=2,
            time=datetime(2026, 12, 16, tzinfo=UTC),
        ),
    )

    target = tmp_path / "cp.sqlite"
    target.write_bytes(b"prior-bytes")

    # 1. Mid-transfer link drop: connection_lost, prior bytes intact, zero .partial.
    drop_error: BaseException | None = None

    async def first_save() -> None:
        nonlocal drop_error
        drop_error = await failure(checkpoint.save_as(target))

    async with anyio.create_task_group() as group:
        group.start_soon(first_save)
        call1 = await first.next()
        await first.next()
        await first.play(chunk(call1["id"], 0, b"partial-"))
        await first.next()
        await first.aclose()

    assert isinstance(drop_error, ConnectionLostError)
    assert not isinstance(drop_error, FileWriteFailedError)
    assert drop_error.code == "connection_lost"
    assert target.read_bytes() == b"prior-bytes"
    assert names_in(tmp_path) == ["cp.sqlite"]

    # 2. Explicit re-request drives reconnect on `second` with zero auto-resend.
    second_calls: list[dict[str, object]] = []
    saved_digest: str | None = None

    async def explicit_rerequest() -> None:
        nonlocal saved_digest
        saved = await checkpoint.save_as(target)
        assert saved.written is False
        saved_digest = saved.digest

    async with anyio.create_task_group() as group:
        group.start_soon(explicit_rerequest)
        hello2 = await second.next()
        assert hello2["method"] == "hello"
        await second.play(
            {
                "id": hello2["id"],
                "result": {
                    "protocol_version": "0.1",
                    "product": "collie",
                    "product_version": "0.1.0",
                    "engine_instance": "0123456789abcdef",
                },
            }
        )
        call2 = await second.next()
        second_calls.append(call2)
        assert call2["method"] == "checkpoint.save_as"
        assert "path" not in cast("dict[str, object]", call2["params"])
        await second.next()
        await second.play(chunk(call2["id"], 0, cp_bytes))
        await second.next()
        await second.play(
            {
                "id": call2["id"],
                "result": {
                    "size": len(cp_bytes),
                    "digest": cp_digest,
                    "run_epoch": 1,
                    "written": False,
                },
            }
        )

    assert saved_digest == cp_digest
    assert hashlib.sha256(target.read_bytes()).hexdigest() == cp_digest

    # 3. Explicit request after source removal/revocation is refused.
    revoked_error: BaseException | None = None

    async def revoked_save() -> None:
        nonlocal revoked_error
        revoked_error = await failure(checkpoint.save_as(target))

    async with anyio.create_task_group() as group:
        group.start_soon(revoked_save)
        call3 = await second.next()
        second_calls.append(call3)
        await second.next()
        await second.play(
            {
                "id": call3["id"],
                "error": {
                    "code": -32001,
                    "message": "No Run has ID `run-4921`.",
                    "data": {
                        "code": "run_not_found",
                        "retryable": False,
                        "run_id": "run-4921",
                    },
                },
            }
        )

    assert isinstance(revoked_error, RunNotFoundError)
    assert target.read_bytes() == cp_bytes
    assert names_in(tmp_path) == ["cp.sqlite"]
    assert len(second_calls) == 2
    await connection.close()


async def test_preserves_simulated_browser_download_failed_verbatim(
    tmp_path: Path,
) -> None:
    """Simulated browser `download_failed` stays distinct from link/file failures."""
    engine = PlayedEngine()
    connection = await connected(engine, reached=LOCAL_DAEMON)
    target = tmp_path / "report.pdf"
    target.write_bytes(b"prior-pdf")
    error: BaseException | None = None

    async def save() -> None:
        nonlocal error
        error = await failure(
            save_file(
                connection,
                "download.save_as",
                {"download_id": "run-1.download-1"},
                target,
                call="save_as",
            )
        )

    async with anyio.create_task_group() as group:
        group.start_soon(save)
        call = await engine.next()
        await engine.next()
        await engine.play(chunk(call["id"], 0, b"partial"))
        await engine.next()
        await engine.play(
            {
                "id": call["id"],
                "error": {
                    "code": -32000,
                    "message": "The browser download failed before completion.",
                    "data": {
                        "code": "download_failed",
                        "group": "unavailable",
                        "retryable": False,
                        "reason": "browser_aborted",
                    },
                },
            }
        )

    assert isinstance(error, GoodfetchError)
    assert not isinstance(error, ConnectionLostError)
    assert not isinstance(error, FileWriteFailedError)
    assert (error.code, error.retryable) == ("download_failed", False)
    assert target.read_bytes() == b"prior-pdf"
    assert names_in(tmp_path) == ["report.pdf"]
    await connection.close()


async def test_lost_ack_after_attached_replacement_keeps_outcome_unknown(
    tmp_path: Path,
) -> None:
    """Lost ack after Attached write keeps outcome unknown, not replaced=True."""
    engine = PlayedEngine()
    connection = await connected(engine, reached=ATTACHED_ELSEWHERE)
    target = tmp_path / "attached-cp.sqlite"
    target.write_bytes(b"before-attached")
    error: BaseException | None = None

    async def save() -> None:
        nonlocal error
        error = await failure(
            save_file(
                connection,
                "checkpoint.save_as",
                {"run_id": "run-1", "location": "/engine/cp.sqlite"},
                target,
                call="save_as",
            )
        )

    async with anyio.create_task_group() as group:
        group.start_soon(save)
        call = await engine.next()
        await engine.next()
        assert cast("dict[str, object]", call["params"])["path"] == str(target)
        target.write_bytes(b"installed-before-ack-lost")
        await engine.aclose()

    assert isinstance(error, GoodfetchError)
    assert not isinstance(error, FileWriteFailedError)
    assert not isinstance(error, PathNotWritableError)
    assert "holds what it held before" not in str(error)
    assert "nothing was written there" not in str(error)
    assert target.read_bytes() == b"installed-before-ack-lost"


async def test_capture_bytes_with_path_writer_returns_no_bytes_on_failure(
    tmp_path: Path,
) -> None:
    """Capture-bytes+path writer raises typed error without returning bytes."""
    png = b"\x89PNG\r\n\x1a\ncapture-payload"

    async def capture_to_path(target_path: Path) -> None:
        await write_file_whole(target_path, png, call="page.screenshot")

    ok_path = tmp_path / "shot.png"
    await capture_to_path(ok_path)
    assert ok_path.read_bytes() == png

    dir_target = tmp_path / "shot-dir"
    dir_target.mkdir()
    pre_err = await failure(capture_to_path(dir_target))
    assert isinstance(pre_err, PathNotWritableError)
    assert pre_err.details["reason"] == "is_a_directory"
    assert pre_err.fix is not None
    assert "page.screenshot" in pre_err.fix

    if not RUNS_AS_ROOT and sys.platform != "win32":
        write_only = tmp_path / "capture-write-only"
        write_only.mkdir()
        post_path = write_only / "shot.png"
        post_path.write_bytes(b"prior-shot")
        write_only.chmod(0o300)
        try:
            post_err = await failure(capture_to_path(post_path))
            assert isinstance(post_err, FileWriteFailedError)
            assert (post_err.code, post_err.retryable) == ("file_write_failed", False)
            assert post_err.details == {
                "reason": "permission_denied",
                "os_code": "EACCES",
                "path": str(post_path),
                "side": "program",
                "replaced": True,
                "durability": "uncertain",
            }
            assert post_err.fix is not None
            assert "page.screenshot" in post_err.fix
            assert post_path.read_bytes() == png
            write_only.chmod(0o700)
            assert names_in(write_only) == ["shot.png"]
        finally:
            write_only.chmod(0o700)


async def test_daemon_recording_run_endings_report_warnings_without_masking_run_error(
    tmp_path: Path,
) -> None:
    """Daemon recording Run endings report RunWarning without masking Run errors."""
    from goodfetch_collie_client.generated.models import (
        Recording,
        RecordingMode,
        RunReport,
    )

    def run_started(run_id: str) -> dict[str, object]:
        return {
            "run_id": run_id,
            "started_as": "new",
            "lifecycle": "running",
            "run_epoch": 1,
        }

    def run_report(
        run_id: str,
        lifecycle: str,
        error: dict[str, object] | None = None,
        warnings: list[dict[str, object]] | None = None,
    ) -> dict[str, object]:
        payload: dict[str, object] = {
            "run_id": run_id,
            "lifecycle": lifecycle,
            "verdict": "needs_review" if lifecycle == "failed" else "verified",
            "completeness": "complete" if lifecycle == "finished" else "incomplete",
            "started_at": "2026-12-16T00:00:00Z",
            "ended_at": "2026-12-16T00:00:01Z",
            "usage": {},
            "warnings": warnings or [],
        }
        if error is not None:
            payload["error"] = error
        return payload

    engine = PlayedEngine()
    connection = await connected(engine, reached=LOCAL_DAEMON)
    dir_target = tmp_path / "py-rec-dir"
    dir_target.mkdir()
    ok_path = tmp_path / "py-healthy.warc"
    reported_calls: list[dict[str, object]] = []

    # 1. Clean Daemon recording Run with pre-replacement failure (directory at target)
    clean_err: BaseException | None = None

    async def drive_clean() -> None:
        nonlocal clean_err
        run = await connection.start(
            recording=Recording(mode=RecordingMode.record, path=str(dir_target))
        )
        clean_err = await failure(run.finish())

    async with anyio.create_task_group() as group:
        group.start_soon(drive_clean)
        start_call = await engine.next()
        await engine.play(
            {"id": start_call["id"], "result": run_started("py-clean-pre")}
        )
        finish_call = await engine.next()
        await engine.play(
            {"id": finish_call["id"], "result": run_report("py-clean-pre", "finished")}
        )
        save_call = await engine.next()
        assert save_call["method"] == "recording.save_as"
        await engine.next()  # credits
        await engine.play(chunk(save_call["id"], 0, b"WARC/1.1\r\n"))
        await engine.play(
            {
                "id": save_call["id"],
                "result": {"size": 10, "digest": "0" * 64, "written": False},
            }
        )
        warn_call = await engine.next()
        while warn_call.get("method") in ("$/cancel", "$/credit"):
            warn_call = await engine.next()
        assert warn_call["method"] == "recording.report_write_failure"
        reported_calls.append(cast("dict[str, object]", warn_call["params"]))
        await engine.play({"id": warn_call["id"], "result": {"run_id": "py-clean-pre"}})

    assert isinstance(clean_err, PathNotWritableError)
    assert len(reported_calls) == 1
    assert reported_calls[0]["code"] == "path_not_writable"
    assert reported_calls[0]["path"] == str(dir_target)
    pre_details = cast("dict[str, object]", reported_calls[0]["details"])
    assert pre_details["reason"] == "is_a_directory"
    assert "replaced" not in pre_details

    # 2. Healthy recording and ordinary Runs send no write-failure warnings.
    async def drive_healthy() -> None:
        ok_run = await connection.start(
            recording=Recording(mode=RecordingMode.record, path=str(ok_path))
        )
        await ok_run.finish()
        ord_run = await connection.start()
        await ord_run.finish()

    async with anyio.create_task_group() as group:
        group.start_soon(drive_healthy)
        s1 = await engine.next()
        await engine.play({"id": s1["id"], "result": run_started("py-ok")})
        f1 = await engine.next()
        await engine.play({"id": f1["id"], "result": run_report("py-ok", "finished")})
        sv = await engine.next()
        assert sv["method"] == "recording.save_as"
        await engine.next()
        await engine.play(chunk(sv["id"], 0, b"WARC/1.1\r\n"))
        await engine.next()
        await engine.play(
            {
                "id": sv["id"],
                "result": {"size": 10, "digest": "0" * 64, "written": False},
            }
        )
        s2 = await engine.next()
        await engine.play({"id": s2["id"], "result": run_started("py-ord")})
        f2 = await engine.next()
        await engine.play({"id": f2["id"], "result": run_report("py-ord", "finished")})

    assert ok_path.read_bytes() == b"WARC/1.1\r\n"

    # 3. Failed Run with post-install dir-open EACCES (0o300): raises Run's own error,
    #    reports RunWarning with replaced=True, durability="uncertain".
    if not RUNS_AS_ROOT and sys.platform != "win32":
        write_only = tmp_path / "py-failed-post"
        write_only.mkdir()
        post_target = write_only / "failed.warc"
        post_target.write_bytes(b"prior-warc")
        write_only.chmod(0o300)
        try:
            fail_err: BaseException | None = None
            fail_report: RunReport | None = None
            post_warn_params: dict[str, object] = {}

            async def drive_failed() -> None:
                nonlocal fail_err, fail_report
                run = await connection.start(
                    recording=Recording(
                        mode=RecordingMode.record, path=str(post_target)
                    )
                )
                fail_err = await failure(run.finish())
                view = await connection.open_run("py-fail-post")
                fail_report = await view.report()
                await run.close()

            async with anyio.create_task_group() as group:
                group.start_soon(drive_failed)
                sf = await engine.next()
                await engine.play(
                    {"id": sf["id"], "result": run_started("py-fail-post")}
                )
                ff = await engine.next()
                await engine.play(
                    {
                        "id": ff["id"],
                        "error": {
                            "code": -32000,
                            "message": "the Run hit its limit",
                            "data": {
                                "code": "limit_reached",
                                "group": "limit",
                                "retryable": False,
                            },
                        },
                    }
                )
                svf = await engine.next()
                assert svf["method"] == "recording.save_as"
                await engine.next()
                await engine.play(chunk(svf["id"], 0, b"WARC/1.1\r\n"))
                await engine.next()
                await engine.play(
                    {
                        "id": svf["id"],
                        "result": {"size": 10, "digest": "0" * 64, "written": False},
                    }
                )
                wf = await engine.next()
                assert wf["method"] == "recording.report_write_failure"
                post_warn_params = cast("dict[str, object]", wf["params"])
                await engine.play(
                    {"id": wf["id"], "result": {"run_id": "py-fail-post"}}
                )
                rp = await engine.next()
                assert rp["method"] == "run.report"
                await engine.play(
                    {
                        "id": rp["id"],
                        "result": run_report(
                            "py-fail-post",
                            "failed",
                            error={
                                "code": "limit_reached",
                                "message": "the Run hit its limit",
                            },
                            warnings=[
                                {
                                    "code": post_warn_params["code"],
                                    "message": post_warn_params["message"],
                                    "path": post_warn_params["path"],
                                    "details": post_warn_params["details"],
                                }
                            ],
                        ),
                    }
                )
                ab = await engine.next()
                assert ab["method"] == "run.abort"
                await engine.play(
                    {
                        "id": ab["id"],
                        "result": run_report(
                            "py-fail-post",
                            "failed",
                            error={
                                "code": "limit_reached",
                                "message": "the Run hit its limit",
                            },
                        ),
                    }
                )

            assert isinstance(fail_err, GoodfetchError)
            assert fail_err.code == "limit_reached"
            assert post_warn_params["code"] == "file_write_failed"
            assert post_warn_params["path"] == str(post_target)
            post_details = cast("dict[str, object]", post_warn_params["details"])
            assert post_details["replaced"] is True
            assert post_details["durability"] == "uncertain"
            assert post_details["os_code"] == "EACCES"
            assert post_target.read_bytes() == b"WARC/1.1\r\n"
            assert fail_report is not None
            assert fail_report.error is not None
            assert fail_report.error.code == "limit_reached"
            warnings = fail_report.warnings or []
            assert len(warnings) == 1
            assert warnings[0].code == "file_write_failed"
            assert warnings[0].path == str(post_target)
            assert warnings[0].details is not None
            assert warnings[0].details["replaced"] is True
            assert warnings[0].details["durability"] == "uncertain"
        finally:
            write_only.chmod(0o700)

    await connection.close()


async def test_plan_json_bytes_publication_leaves_intervening_writer_untouched(
    tmp_path: Path,
) -> None:
    """Common writer publishes Plan JSON bytes without disturbing later writers."""
    require_write_only_folder()
    write_only = tmp_path / "py-plan-dir"
    write_only.mkdir()
    plan_path = write_only / "site.plan.json"
    plan_a = json.dumps({"version": 2, "steps": ["open"]}).encode()
    plan_b = json.dumps({"version": 3, "steps": ["submit"]}).encode()
    plan_path.write_bytes(json.dumps({"version": 1}).encode())
    write_only.chmod(0o300)
    try:
        err = await failure(write_file_whole(plan_path, plan_a, call="plan.save"))
        assert isinstance(err, FileWriteFailedError)
        assert err.details.get("replaced") is True
        assert err.details.get("durability") == "uncertain"
        assert err.details.get("os_code") == "EACCES"
        assert plan_path.read_bytes() == plan_a

        plan_path.write_bytes(plan_b)
        assert plan_path.read_bytes() == plan_b
        write_only.chmod(0o700)
        assert names_in(write_only) == ["site.plan.json"]
    finally:
        write_only.chmod(0o700)


@pytest.mark.parametrize(
    ("err_num", "platform", "expected"),
    [
        pytest.param(errno.ENODEV, "darwin", True, id="enodev_darwin"),
        pytest.param(errno.ENODEV, "linux", False, id="enodev_linux"),
        pytest.param(errno.ENODEV, "freebsd", False, id="enodev_freebsd"),
        pytest.param(errno.EINVAL, "darwin", True, id="einval_darwin"),
        pytest.param(errno.EINVAL, "linux", True, id="einval_linux"),
        pytest.param(errno.ENOTSUP, "darwin", True, id="enotsup_darwin"),
        pytest.param(errno.ENOTSUP, "linux", True, id="enotsup_linux"),
        pytest.param(errno.EOPNOTSUPP, "darwin", True, id="eopnotsupp_darwin"),
        pytest.param(errno.EOPNOTSUPP, "linux", True, id="eopnotsupp_linux"),
        pytest.param(errno.ENOSYS, "darwin", True, id="enosys_darwin"),
        pytest.param(errno.ENOSYS, "linux", True, id="enosys_linux"),
        pytest.param(errno.EIO, "darwin", False, id="eio_darwin"),
        pytest.param(errno.EIO, "linux", False, id="eio_linux"),
        pytest.param(errno.ENOSPC, "darwin", False, id="enospc_darwin"),
        pytest.param(errno.ENOSPC, "linux", False, id="enospc_linux"),
        pytest.param(errno.EACCES, "darwin", False, id="eacces_darwin"),
        pytest.param(errno.EACCES, "linux", False, id="eacces_linux"),
        pytest.param(errno.EBADF, "darwin", False, id="ebadf_darwin"),
        pytest.param(errno.EBADF, "linux", False, id="ebadf_linux"),
        pytest.param(errno.EROFS, "darwin", False, id="erofs_darwin"),
        pytest.param(errno.EROFS, "linux", False, id="erofs_linux"),
    ],
)
def test_is_unsupported_dir_sync_errno_handles_apple_enodev_only_on_darwin(
    err_num: int, platform: str, expected: bool
) -> None:
    """ADR 0116 (2026-12-21): ENODEV is an unsupported dir-sync no-op on darwin only."""
    assert is_unsupported_dir_sync_errno(err_num, platform=platform) is expected


def test_generated_saved_file_tables_hold_canonical_adr_0116_parity() -> None:
    """Generated `saved_file` tables match Rust and TypeScript ADR 0116 tables."""
    from goodfetch_collie_client.generated import saved_file

    assert saved_file.PATH_REASONS == frozenset(
        {
            "permission_denied",
            "read_only_filesystem",
            "is_a_directory",
            "not_a_directory",
            "invalid_filename",
            "file_too_large",
            "not_found",
        }
    )
    assert saved_file.NAME_MAX_BYTES == 255
    assert saved_file.FORBIDDEN_CHARS == frozenset('<>"|?*')
    assert len(saved_file.WINDOWS_RESERVED_DEVICE_NAMES) == 32
    assert "COM\u00b9" in saved_file.WINDOWS_RESERVED_DEVICE_NAMES
    assert "LPT\u00b3" in saved_file.WINDOWS_RESERVED_DEVICE_NAMES
    assert "CONIN$" in saved_file.WINDOWS_RESERVED_DEVICE_NAMES
    assert "CONOUT$" in saved_file.WINDOWS_RESERVED_DEVICE_NAMES
    assert saved_file.POSIX_ERROR_REASONS["ENOSPC"] == "storage_full"
    assert saved_file.POSIX_ERROR_REASONS["EDQUOT"] == "quota_exceeded"
    assert saved_file.POSIX_COMMON_OS_CODES[9] == "EBADF"
    assert saved_file.LINUX_OS_CODES[36] == "ENAMETOOLONG"
    assert saved_file.APPLE_OS_CODES[63] == "ENAMETOOLONG"
    assert saved_file.WINDOWS_ERROR_REASONS[112] == "storage_full"
    assert saved_file.WINDOWS_ERROR_NAMES[112] == "ERROR_DISK_FULL"
    assert saved_file.UNSUPPORTED_DIR_SYNC_POSIX_CODES == frozenset(
        {"EINVAL", "ENOTSUP", "EOPNOTSUPP", "ENOSYS"}
    )
    assert saved_file.UNSUPPORTED_DIR_SYNC_APPLE_CODES == frozenset({"ENODEV"})
    assert saved_file.CALL_PLACEHOLDER == "{call}"
    assert (
        saved_file.FILE_CALL_PATH_FIX_TEMPLATES["is_a_directory"]
        == "Give `{call}` a file name, not a folder."
    )
    assert (
        saved_file.FOLDER_CALL_PATH_FIX_TEMPLATES["invalid_filename"]
        == "Give `{call}` a folder name this filesystem accepts."
    )
    assert (
        saved_file.FOLDER_PATH_FIX_MESSAGES["invalid_filename"]
        == "Give a folder path this filesystem accepts."
    )

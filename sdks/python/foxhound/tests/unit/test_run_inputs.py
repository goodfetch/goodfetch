"""Shared Run-input preparation across `read`, `start_batch`, and `start_crawl`."""

from __future__ import annotations

import json
import os
import subprocess
import sys
from datetime import timedelta
from typing import TYPE_CHECKING, Any, cast

import anyio
import pytest
from anyio.abc import ByteStream
from goodfetch_collie_client.generated.errors import SettingInvalidError
from goodfetch_collie_client.generated.models import Recording, RecordingMode
from goodfetch_collie_client.limits import Limits
from goodfetch_foxhound import CrawlDeclaration, seed
from goodfetch_foxhound.testing import async_connect_over, connect_over

if TYPE_CHECKING:
    from collections.abc import Callable
    from pathlib import Path


_DECLARATION = CrawlDeclaration.model_validate(
    {
        "labels": [
            {
                "name": "listing",
                "extract": [
                    {
                        "dataset": "pages",
                        "fields": {
                            "title": {"locator": {"kind": "css", "selector": "h1"}}
                        },
                    }
                ],
            }
        ],
        "datasets": [{"name": "pages"}],
    }
)


class _CustomCheckpoint(os.PathLike[str]):
    """An `os.PathLike` whose `__str__` differs from its `__fspath__`."""

    def __init__(self, fspath: str) -> None:
        self._fspath = fspath

    def __fspath__(self) -> str:
        return self._fspath

    def __str__(self) -> str:
        return "<custom-checkpoint-not-a-path>"


class _BytesCheckpoint(os.PathLike[bytes]):
    """An `os.PathLike[bytes]` returning raw bytes (including non-UTF-8 POSIX paths)."""

    def __init__(self, fspath: bytes) -> None:
        self._fspath = fspath

    def __fspath__(self) -> bytes:
        return self._fspath


class _RunInputFakeEngine(ByteStream):
    """Fake engine answering `crawl.read`, `batch.start`, and `crawl.start`."""

    def __init__(
        self,
        *,
        on_call: Callable[[str, dict[str, object]], dict[str, object]] | None = None,
    ) -> None:
        self._on_call = on_call
        self._tx, self._rx = anyio.create_memory_object_stream[bytes](64)
        self._buf = bytearray()
        self.calls: list[tuple[str, dict[str, object]]] = []

    async def _reply(self, payload: dict[str, object]) -> None:
        await self._tx.send((json.dumps(payload) + "\n").encode("utf-8"))

    async def receive(self, max_bytes: int = 65536) -> bytes:
        del max_bytes
        return await self._rx.receive()

    async def send(self, item: bytes) -> None:
        self._buf.extend(item)
        while b"\n" in self._buf:
            idx = self._buf.index(b"\n")
            raw = bytes(self._buf[:idx])
            del self._buf[: idx + 1]
            if not raw.strip():
                continue
            frame = json.loads(raw.decode("utf-8"))
            method = str(frame.get("method", ""))
            req_id = frame.get("id")
            if method == "hello":
                await self._reply(
                    {
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": {
                            "protocol_version": "0.1",
                            "product": "foxhound",
                            "product_version": "0.0.0",
                            "engine_instance": "01J0000000000000000000099",
                            "resolved_settings": [],
                        },
                    }
                )
            elif method == "bye":
                await self._reply({"jsonrpc": "2.0", "id": req_id, "result": {}})
                await self._tx.aclose()
            elif method == "run.abort":
                params = frame.get("params", {})
                await self._reply(
                    {
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": {
                            "run_id": params.get("run_id", "run-1"),
                            "lifecycle": "stopped",
                            "verdict": "stopped",
                        },
                    }
                )
            else:
                params = frame.get("params", {})
                self.calls.append((method, params))
                reply = (
                    self._on_call(method, params)
                    if self._on_call is not None
                    else _default_reply(method, params)
                )
                await self._reply({"jsonrpc": "2.0", "id": req_id, **reply})

    async def send_eof(self) -> None:
        await self._tx.aclose()

    async def aclose(self) -> None:
        await self._tx.aclose()
        await self._rx.aclose()


def _default_reply(method: str, params: dict[str, object]) -> dict[str, object]:
    run_id = str(params.get("run_id") or "run-1")
    if method == "crawl.read":
        return {
            "result": {
                "run_id": run_id,
                "source_url": "https://example.test/start",
                "final_url": "https://example.test/start",
                "base_url": "https://example.test/start",
                "status": 200,
                "fetched_at": "2026-12-28T00:00:00Z",
                "main_content": "found",
                "seed": {
                    "kind": "added",
                    "id": "req-1",
                    "url": "https://example.test/start",
                },
            }
        }
    if method == "batch.start":
        return {
            "result": {
                "run_id": run_id,
                "run_epoch": 1,
                "accepted_positions": 1,
                "initial_upper_bound": 0,
                "positions": [
                    {
                        "position": 0,
                        "input_url": "https://example.test/a",
                        "correlation": {
                            "kind": "admitted",
                            "crawl_request_id": "req-a",
                        },
                    }
                ],
            }
        }
    if method == "crawl.start":
        return {
            "result": {
                "run_id": run_id,
                "started_as": "new",
                "lifecycle": "running",
                "needs": "foxhound",
                "seeds": [],
            }
        }
    return {"error": {"code": -32601, "message": f"unexpected {method}"}}


@pytest.mark.anyio
async def test_async_checkpoint_uses_os_fspath_for_batch_and_crawl() -> None:
    """Both `start_batch` and `start_crawl` resolve `os.PathLike` via `os.fspath`."""
    engine = _RunInputFakeEngine()
    checkpoint = _CustomCheckpoint("/tmp/foxhound-checkpoint.sqlite")
    async with async_connect_over(engine) as foxhound:
        async with await foxhound.start_batch(
            ["https://example.test/a"],
            run_id="batch-cp",
            checkpoint=checkpoint,
        ):
            pass
        async with await foxhound.start_crawl(
            _DECLARATION,
            seeds=[seed("https://example.test/a", "listing")],
            run_id="crawl-cp",
            checkpoint=checkpoint,
            detached=True,
        ):
            pass

        calls_before = len(engine.calls)
        with pytest.raises(TypeError):
            await foxhound.start_batch(
                ["https://example.test/a"],
                run_id="batch-bad-cp",
                checkpoint=cast("Any", 12345),
            )
        with pytest.raises(TypeError):
            await foxhound.start_crawl(
                _DECLARATION,
                seeds=[seed("https://example.test/a", "listing")],
                run_id="crawl-bad-cp",
                checkpoint=cast("Any", 12345),
                detached=True,
            )
        assert len(engine.calls) == calls_before

    assert engine.calls[0][0] == "batch.start"
    assert engine.calls[0][1]["checkpoint"] == "/tmp/foxhound-checkpoint.sqlite"
    assert engine.calls[1][0] == "crawl.start"
    assert engine.calls[1][1]["checkpoint"] == "/tmp/foxhound-checkpoint.sqlite"


def test_sync_checkpoint_uses_os_fspath_for_batch_and_crawl() -> None:
    """Sync `start_batch` and `start_crawl` resolve `os.PathLike` via `os.fspath`."""
    engine = _RunInputFakeEngine()
    checkpoint = _CustomCheckpoint("/tmp/foxhound-sync-checkpoint.sqlite")
    with connect_over(engine) as foxhound:
        with foxhound.start_batch(
            ["https://example.test/a"],
            run_id="batch-sync-cp",
            checkpoint=checkpoint,
        ):
            pass
        with foxhound.start_crawl(
            _DECLARATION,
            seeds=[seed("https://example.test/a", "listing")],
            run_id="crawl-sync-cp",
            checkpoint=checkpoint,
            detached=True,
        ):
            pass

        calls_before = len(engine.calls)
        with pytest.raises(TypeError):
            foxhound.start_batch(
                ["https://example.test/a"],
                run_id="batch-sync-bad-cp",
                checkpoint=cast("Any", 12345),
            )
        with pytest.raises(TypeError):
            foxhound.start_crawl(
                _DECLARATION,
                seeds=[seed("https://example.test/a", "listing")],
                run_id="crawl-sync-bad-cp",
                checkpoint=cast("Any", 12345),
                detached=True,
            )
        assert len(engine.calls) == calls_before

    assert engine.calls[0][0] == "batch.start"
    assert engine.calls[0][1]["checkpoint"] == "/tmp/foxhound-sync-checkpoint.sqlite"
    assert engine.calls[1][0] == "crawl.start"
    assert engine.calls[1][1]["checkpoint"] == "/tmp/foxhound-sync-checkpoint.sqlite"


@pytest.mark.anyio
@pytest.mark.parametrize(
    "bad_checkpoint",
    [
        pytest.param(b"/tmp/raw-bytes.sqlite", id="raw-bytes"),
        pytest.param(
            _BytesCheckpoint(b"/tmp/pathlike-bytes.sqlite"),
            id="pathlike-bytes",
        ),
        pytest.param(
            _BytesCheckpoint(b"/tmp/\xff\xfe-non-utf8.sqlite"),
            id="non-utf8-pathlike-bytes",
        ),
    ],
)
async def test_async_checkpoint_rejects_bytes_before_recording_and_wire(
    tmp_path: Path,
    bad_checkpoint: object,
) -> None:
    """`bytes` and `os.PathLike[bytes]` fail fast with `TypeError` before I/O."""
    engine = _RunInputFakeEngine()
    missing_replay = Recording(
        mode=RecordingMode.replay, path=str(tmp_path / "missing.gfr")
    )
    async with async_connect_over(engine) as foxhound:
        with pytest.raises(TypeError):
            await foxhound.start_batch(
                ["https://example.test/a"],
                run_id="batch-bytes-cp",
                checkpoint=cast("Any", bad_checkpoint),
                recording=missing_replay,
            )
        with pytest.raises(TypeError):
            await foxhound.start_crawl(
                _DECLARATION,
                seeds=[seed("https://example.test/a", "listing")],
                run_id="crawl-bytes-cp",
                checkpoint=cast("Any", bad_checkpoint),
                recording=missing_replay,
                detached=True,
            )
    assert engine.calls == []


@pytest.mark.parametrize(
    "bad_checkpoint",
    [
        pytest.param(b"/tmp/raw-bytes.sqlite", id="raw-bytes"),
        pytest.param(
            _BytesCheckpoint(b"/tmp/pathlike-bytes.sqlite"),
            id="pathlike-bytes",
        ),
        pytest.param(
            _BytesCheckpoint(b"/tmp/\xff\xfe-non-utf8.sqlite"),
            id="non-utf8-pathlike-bytes",
        ),
    ],
)
def test_sync_checkpoint_rejects_bytes_before_recording_and_wire(
    tmp_path: Path,
    bad_checkpoint: object,
) -> None:
    """Sync `start_batch`/`start_crawl` reject `bytes`/`PathLike[bytes]` before I/O."""
    engine = _RunInputFakeEngine()
    missing_replay = Recording(
        mode=RecordingMode.replay, path=str(tmp_path / "missing.gfr")
    )
    with connect_over(engine) as foxhound:
        with pytest.raises(TypeError):
            foxhound.start_batch(
                ["https://example.test/a"],
                run_id="batch-sync-bytes-cp",
                checkpoint=cast("Any", bad_checkpoint),
                recording=missing_replay,
            )
        with pytest.raises(TypeError):
            foxhound.start_crawl(
                _DECLARATION,
                seeds=[seed("https://example.test/a", "listing")],
                run_id="crawl-sync-bytes-cp",
                checkpoint=cast("Any", bad_checkpoint),
                recording=missing_replay,
                detached=True,
            )
    assert engine.calls == []


@pytest.mark.anyio
async def test_shared_run_inputs_framing_across_read_batch_and_crawl(
    tmp_path: Path,
) -> None:
    """`read`, `start_batch`, and `start_crawl` share identical Run-input framing."""
    engine = _RunInputFakeEngine()
    rec_path = str(tmp_path / "out.gfr")
    recording = Recording(mode=RecordingMode.record, path=rec_path)
    tags = ["alpha", "beta"]
    async with async_connect_over(engine) as foxhound:
        await foxhound.read(
            "https://example.test/start",
            run_id="read-inputs",
            tags=tags,
            limits=Limits(requests=10),
            timeout=None,
            settings={"timeout": {"action": timedelta(seconds=2)}},
            recording=recording,
        )
        async with await foxhound.start_batch(
            ["https://example.test/a"],
            run_id="batch-inputs",
            tags=tags,
            limits=Limits(requests=10),
            timeout=timedelta(seconds=4),
            settings={"timeout": {"action": timedelta(seconds=2)}},
            recording=recording,
            detached=True,
        ):
            pass
        async with await foxhound.start_crawl(
            _DECLARATION,
            seeds=[seed("https://example.test/a", "listing")],
            run_id="crawl-inputs",
            tags=tags,
            limits=Limits(requests=10),
            timeout=None,
            settings={"timeout": {"action": timedelta(seconds=2)}},
            recording=recording,
            detached=True,
        ):
            pass
        tags.append("mutated-after-call")

        # Empty limits and omitted timeout stay omitted; negative timeout fails fast.
        await foxhound.read("https://example.test/start", limits=Limits())
        calls_before = len(engine.calls)
        with pytest.raises(SettingInvalidError):
            await foxhound.read(
                "https://example.test/start", timeout=timedelta(milliseconds=-1)
            )
        with pytest.raises(SettingInvalidError):
            await foxhound.start_batch(
                ["https://example.test/a"], timeout=timedelta(milliseconds=-1)
            )
        with pytest.raises(SettingInvalidError):
            await foxhound.start_crawl(
                _DECLARATION,
                seeds=[seed("https://example.test/a", "listing")],
                timeout=timedelta(milliseconds=-1),
                detached=True,
            )
        assert len(engine.calls) == calls_before

    read_params, batch_params, crawl_params, bare_read = (
        engine.calls[0][1],
        engine.calls[1][1],
        engine.calls[2][1],
        engine.calls[3][1],
    )
    for params, expected_id, expected_timeout in (
        (read_params, "read-inputs", None),
        (batch_params, "batch-inputs", 4000),
        (crawl_params, "crawl-inputs", None),
    ):
        assert params["run_id"] == expected_id
        assert params["tags"] == ["alpha", "beta"]
        assert params["limits"] == [{"usage_kind": "requests", "amount": 10}]
        assert "timeout" in params
        assert params["timeout"] == expected_timeout
        assert params["settings"] == {"timeout": {"action": 2000}}
        assert params["recording"] == {"mode": "record", "path": rec_path}
    assert batch_params["detached"] is True
    assert crawl_params["detached"] is True
    assert "limits" not in bare_read
    assert "timeout" not in bare_read


_SUBPROCESS_ENGINE_SCRIPT = """
import json
import anyio
from anyio.abc import ByteStream
from goodfetch_collie_client.generated.errors import RecordingInvalidError
from goodfetch_collie_client.generated.models import Recording, RecordingMode
from goodfetch_foxhound import CrawlDeclaration, seed
from goodfetch_foxhound.testing import async_connect_over, connect_over

DECL = CrawlDeclaration.model_validate({
    "labels": [{"name": "listing"}],
    "datasets": [{"name": "pages"}],
})

class Fake(ByteStream):
    def __init__(self):
        self._tx, self._rx = anyio.create_memory_object_stream(64)
        self._buf = bytearray()
        self.calls = []
    async def _reply(self, payload):
        await self._tx.send((json.dumps(payload) + "\\n").encode())
    async def receive(self, max_bytes=65536):
        return await self._rx.receive()
    async def send(self, item):
        self._buf.extend(item)
        while b"\\n" in self._buf:
            idx = self._buf.index(b"\\n")
            raw = bytes(self._buf[:idx])
            del self._buf[:idx + 1]
            if not raw.strip():
                continue
            frame = json.loads(raw.decode())
            method = frame.get("method")
            req_id = frame.get("id")
            if method == "hello":
                await self._reply({"jsonrpc": "2.0", "id": req_id, "result": {
                    "protocol_version": "0.1", "product": "foxhound",
                    "product_version": "0.0.0",
                    "engine_instance": "01J0000000000000000000098",
                    "resolved_settings": [],
                }})
            elif method == "bye":
                await self._reply({"jsonrpc": "2.0", "id": req_id, "result": {}})
                await self._tx.aclose()
            elif method == "run.abort":
                await self._reply({"jsonrpc": "2.0", "id": req_id, "result": {
                    "run_id": frame["params"]["run_id"],
                    "lifecycle": "stopped", "verdict": "stopped",
                }})
            elif method == "crawl.read":
                self.calls.append(method)
                await self._reply({"jsonrpc": "2.0", "id": req_id, "result": {
                    "run_id": "r1", "source_url": "https://e.test/",
                    "final_url": "https://e.test/", "base_url": "https://e.test/",
                    "status": 200, "fetched_at": "2026-12-28T00:00:00Z",
                    "main_content": "found",
                    "seed": {"kind": "added", "id": "1", "url": "https://e.test/"},
                }})
            elif method == "batch.start":
                self.calls.append(method)
                await self._reply({"jsonrpc": "2.0", "id": req_id, "result": {
                    "run_id": "b1", "run_epoch": 1, "accepted_positions": 1,
                    "initial_upper_bound": 0, "positions": [{
                        "position": 0, "input_url": "https://e.test/",
                        "correlation": {"kind": "admitted", "crawl_request_id": "1"},
                    }],
                }})
            elif method == "batch.retry":
                self.calls.append(method)
                await self._reply({"jsonrpc": "2.0", "id": req_id, "result": {
                    "run_id": "b1", "retried_requests": 1,
                    "retried_positions": [0],
                }})
            elif method == "crawl.map":
                self.calls.append(method)
                await self._reply({"jsonrpc": "2.0", "id": req_id, "result": {
                    "status": "complete", "seed_url": "https://e.test/",
                    "final_seed_url": "https://e.test/", "candidates": [],
                    "sources_read": [], "limits_applied": {},
                }})
            elif method == "crawl.start":
                self.calls.append(method)
                await self._reply({"jsonrpc": "2.0", "id": req_id, "result": {
                    "run_id": "c1", "started_as": "new", "lifecycle": "running",
                    "needs": "foxhound", "seeds": [],
                }})
    async def send_eof(self):
        await self._tx.aclose()
    async def aclose(self):
        await self._tx.aclose()
        await self._rx.aclose()

SETTINGS = {"sample": {"echo_repeats": 2}}
"""


def _entry_call_snippet(
    entry: str,
    mode: str,
    *,
    recording_expr: str | None = None,
) -> str:
    rec_arg = "" if recording_expr is None else f", recording={recording_expr}"
    indent = "                "
    if mode == "async":
        if entry == "read":
            return (
                f'await fh.read("https://e.test/", settings=SETTINGS{rec_arg})'
                "  # CALL_LINE"
            )
        if entry == "start_batch":
            return (
                'async with await fh.start_batch(["https://e.test/"], '
                f"settings=SETTINGS{rec_arg}):  # CALL_LINE\n{indent}pass"
            )
        return (
            "async with await fh.start_crawl("
            'DECL, seeds=[seed("https://e.test/", "listing")], '
            f"settings=SETTINGS, detached=True{rec_arg}):  # CALL_LINE\n"
            f"{indent}pass"
        )
    if entry == "read":
        return f'fh.read("https://e.test/", settings=SETTINGS{rec_arg})  # CALL_LINE'
    if entry == "start_batch":
        return (
            'with fh.start_batch(["https://e.test/"], '
            f"settings=SETTINGS{rec_arg}):  # CALL_LINE\n{indent}pass"
        )
    return (
        "with fh.start_crawl("
        'DECL, seeds=[seed("https://e.test/", "listing")], '
        f"settings=SETTINGS, detached=True{rec_arg}):  # CALL_LINE\n"
        f"{indent}pass"
    )


def _call_line_of(script: str) -> int:
    return next(
        idx
        for idx, line in enumerate(script.splitlines(), start=1)
        if "# CALL_LINE" in line
    )


@pytest.mark.parametrize("entry", ["read", "start_batch", "start_crawl"])
@pytest.mark.parametrize("mode", ["async", "sync"])
def test_deprecated_settings_warning_normalized_per_entry_in_subprocess(
    tmp_path: Path,
    entry: str,
    mode: str,
) -> None:
    """`read`, `start_batch`, and `start_crawl` warn once at the `__main__` call site.

    Verified purely through the public interface in fresh subprocesses (zero
    private imports, zero monkeypatching):
    1. Under Python's default warning filter, `__main__` receives the
       `DeprecationWarning` attributed to `<string>:<call_line>`.
    2. Under `-W always`, two calls still warn once per process (zero doubling)
       and `read` emits only one `ExperimentalWarning`.
    3. Passing a missing replay `Recording` raises `RecordingInvalidError` with
       zero wire RPCs while still emitting the `DeprecationWarning` first.
    """
    call_stmt = _entry_call_snippet(entry, mode)
    if mode == "async":
        twice_body = f"""
engine = Fake()
async def main():
    async with async_connect_over(engine) as fh:
        for _ in range(2):
            {call_stmt}
anyio.run(main)
print(json.dumps({{"calls": engine.calls}}))
"""
    else:
        twice_body = f"""
engine = Fake()
with connect_over(engine) as fh:
    for _ in range(2):
        {call_stmt}
print(json.dumps({{"calls": engine.calls}}))
"""
    twice_script = _SUBPROCESS_ENGINE_SCRIPT + twice_body
    expected_line = _call_line_of(twice_script)
    expected_prefix = (
        f"<string>:{expected_line}: DeprecationWarning: "
        "The setting `sample.echo_repeats` is deprecated."
    )

    # 1. Default Python warning filter: __main__ DeprecationWarning must be visible.
    default_ran = subprocess.run(
        [sys.executable, "-c", twice_script],
        capture_output=True,
        text=True,
        timeout=60,
        check=True,
    )
    default_dep_lines = [
        line
        for line in default_ran.stderr.splitlines()
        if "DeprecationWarning:" in line and "sample.echo_repeats" in line
    ]
    assert len(default_dep_lines) == 1, default_ran.stderr
    assert default_dep_lines[0].startswith(expected_prefix), default_dep_lines
    assert len(json.loads(default_ran.stdout)["calls"]) == 2

    # 2. `-W always`: once per process across two calls; single ExperimentalWarning.
    always_ran = subprocess.run(
        [sys.executable, "-W", "always", "-c", twice_script],
        capture_output=True,
        text=True,
        timeout=60,
        check=True,
    )
    always_dep_lines = [
        line
        for line in always_ran.stderr.splitlines()
        if "DeprecationWarning:" in line and "sample.echo_repeats" in line
    ]
    assert len(always_dep_lines) == 1, always_ran.stderr
    assert always_dep_lines[0].startswith(expected_prefix), always_dep_lines
    if entry == "read":
        exp_lines = [
            line
            for line in always_ran.stderr.splitlines()
            if "ExperimentalWarning:" in line and "`crawl.read`" in line
        ]
        assert len(exp_lines) == 1, always_ran.stderr

    # 3. Warning precedes `prepare_recording` and wire send (missing replay file).
    missing_path = str(tmp_path / "missing-replay.gfr")
    rec_expr = f"Recording(mode=RecordingMode.replay, path={missing_path!r})"
    order_call = _entry_call_snippet(entry, mode, recording_expr=rec_expr)
    if mode == "async":
        order_body = f"""
engine = Fake()
async def main():
    async with async_connect_over(engine) as fh:
        try:
            {order_call}
        except RecordingInvalidError:
            return True
    return False
raised = anyio.run(main)
print(json.dumps({{"raised": raised, "calls": engine.calls}}))
"""
    else:
        order_body = f"""
engine = Fake()
raised = False
with connect_over(engine) as fh:
    try:
        {order_call}
    except RecordingInvalidError:
        raised = True
print(json.dumps({{"raised": raised, "calls": engine.calls}}))
"""
    order_script = _SUBPROCESS_ENGINE_SCRIPT + order_body
    order_line = _call_line_of(order_script)
    order_ran = subprocess.run(
        [sys.executable, "-c", order_script],
        capture_output=True,
        text=True,
        timeout=60,
        check=True,
    )
    order_data = json.loads(order_ran.stdout)
    assert order_data == {"raised": True, "calls": []}
    order_dep_lines = [
        line
        for line in order_ran.stderr.splitlines()
        if "DeprecationWarning:" in line and "sample.echo_repeats" in line
    ]
    assert len(order_dep_lines) == 1, order_ran.stderr
    assert order_dep_lines[0].startswith(
        f"<string>:{order_line}: DeprecationWarning: "
        "The setting `sample.echo_repeats` is deprecated."
    ), order_dep_lines


def test_start_crawl_does_not_warn_upstream_before_crawl_validation() -> None:
    """`start_crawl` warns in shared prep, never before `LabelUnhandledError`."""
    script = (
        _SUBPROCESS_ENGINE_SCRIPT
        + """
import warnings
from goodfetch_foxhound import AsyncCrawl, Crawl
from goodfetch_foxhound.generated.errors import LabelUnhandledError

caught = []
async_engine = Fake()
sync_engine = Fake()
valid_engine = Fake()

async def run_async_invalid():
    crawl = AsyncCrawl()
    listing = crawl.label("listing")
    async with async_connect_over(async_engine) as fh:
        try:
            await fh.start_crawl(
                crawl, seeds=[seed("https://e.test/", listing)], settings=SETTINGS
            )
        except LabelUnhandledError:
            caught.append("async")

def run_sync_invalid():
    crawl = Crawl()
    listing = crawl.label("listing")
    with connect_over(sync_engine) as fh:
        try:
            fh.start_crawl(
                crawl, seeds=[seed("https://e.test/", listing)], settings=SETTINGS
            )
        except LabelUnhandledError:
            caught.append("sync")

def run_sync_valid():
    with connect_over(valid_engine) as fh:
        with fh.start_crawl(
            DECL,
            seeds=[seed("https://e.test/", "listing")],
            settings=SETTINGS,
            detached=True,
        ):
            pass

with warnings.catch_warnings(record=True) as invalid_warnings:
    warnings.simplefilter("always")
    anyio.run(run_async_invalid)
    run_sync_invalid()

with warnings.catch_warnings(record=True) as valid_warnings:
    warnings.simplefilter("always")
    run_sync_valid()

invalid_deps = [
    str(w.message)
    for w in invalid_warnings
    if issubclass(w.category, DeprecationWarning)
    and "sample.echo_repeats" in str(w.message)
]
valid_deps = [
    str(w.message)
    for w in valid_warnings
    if issubclass(w.category, DeprecationWarning)
    and "sample.echo_repeats" in str(w.message)
]
print(json.dumps({
    "caught": caught,
    "invalid_calls": async_engine.calls + sync_engine.calls,
    "invalid_deps": invalid_deps,
    "valid_deps": len(valid_deps),
}))
"""
    )
    completed = subprocess.run(
        [sys.executable, "-c", script],
        capture_output=True,
        text=True,
        timeout=60,
        check=True,
    )
    assert json.loads(completed.stdout) == {
        "caught": ["async", "sync"],
        "invalid_calls": [],
        "invalid_deps": [],
        "valid_deps": 1,
    }


@pytest.mark.parametrize(
    ("body", "expected_calls", "check_default", "check_call_line"),
    [
        pytest.param(
            """
engine = Fake()
async def main():
    async with async_connect_over(engine) as fh:
        urls = ["https://e.test/"]
        async with await fh.start_batch(urls, settings=SETTINGS) as b:  # CALL_LINE
            await b.retry(positions=[0], settings=SETTINGS)
anyio.run(main)
print(json.dumps({"calls": engine.calls}))
""",
            ["batch.start", "batch.retry"],
            True,
            True,
            id="async-start-batch-then-retry",
        ),
        pytest.param(
            """
engine = Fake()
with connect_over(engine) as fh:
    urls = ["https://e.test/"]
    with fh.start_batch(urls, settings=SETTINGS) as b:  # CALL_LINE
        b.retry(positions=[0], settings=SETTINGS)
print(json.dumps({"calls": engine.calls}))
""",
            ["batch.start", "batch.retry"],
            True,
            True,
            id="sync-start-batch-then-retry",
        ),
        pytest.param(
            """
engine = Fake()
async def main():
    async with async_connect_over(engine) as fh:
        await fh.map("https://e.test/", settings=SETTINGS)
        await fh.read("https://e.test/", settings=SETTINGS)
anyio.run(main)
print(json.dumps({"calls": engine.calls}))
""",
            ["crawl.map", "crawl.read"],
            False,
            False,
            id="async-map-then-read",
        ),
        pytest.param(
            """
from goodfetch_foxhound.generated.models import CrawlStartParams
from goodfetch_foxhound.generated.operations import FoxhoundOperations

class StubCaller:
    def __init__(self):
        self.calls = []
    def call(self, operation, params):
        self.calls.append(operation)
        return {
            "run_id": "c0", "started_as": "new", "lifecycle": "running",
            "needs": "foxhound", "seeds": [],
        }

caller = StubCaller()
ops = FoxhoundOperations(caller)
params = CrawlStartParams.model_validate({
    "seeds": [{"label": "listing", "url": "https://e.test/"}],
    "settings": SETTINGS,
})
ops.crawl_start(params)  # CALL_LINE
engine = Fake()
with connect_over(engine) as fh:
    with fh.start_crawl(
        DECL,
        seeds=[seed("https://e.test/", "listing")],
        settings=SETTINGS,
        detached=True,
    ):
        pass
print(json.dumps({"calls": caller.calls + engine.calls}))
""",
            ["crawl.start", "crawl.start"],
            True,
            True,
            id="ops-crawl-start-then-sync-start-crawl",
        ),
    ],
)
def test_deprecated_settings_dedup_shared_with_collie_markers_in_subprocess(
    body: str,
    expected_calls: list[str],
    *,
    check_default: bool,
    check_call_line: bool,
) -> None:
    """Shared ADR 0099 dedup holds across `_run_inputs` and `collie_client.markers`."""
    script = _SUBPROCESS_ENGINE_SCRIPT + body
    expected_prefix = (
        f"<string>:{_call_line_of(script)}: DeprecationWarning: "
        "The setting `sample.echo_repeats` is deprecated."
        if check_call_line
        else None
    )

    cmds: list[list[str]] = (
        [
            [sys.executable, "-c", script],
            [sys.executable, "-W", "always", "-c", script],
        ]
        if check_default
        else [[sys.executable, "-W", "always", "-c", script]]
    )
    for cmd in cmds:
        ran = subprocess.run(
            cmd,
            capture_output=True,
            text=True,
            timeout=60,
            check=True,
        )
        assert json.loads(ran.stdout) == {"calls": expected_calls}
        dep_lines = [
            line
            for line in ran.stderr.splitlines()
            if "DeprecationWarning:" in line and "sample.echo_repeats" in line
        ]
        assert len(dep_lines) == 1, ran.stderr
        if expected_prefix is not None:
            assert dep_lines[0].startswith(expected_prefix), dep_lines

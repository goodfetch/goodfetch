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


@pytest.mark.parametrize("entry", ["read", "start_batch", "start_crawl"])
@pytest.mark.parametrize("mode", ["async", "sync"])
def test_deprecated_settings_warning_normalized_per_entry_in_subprocess(
    entry: str,
    mode: str,
) -> None:
    """`read`, `start_batch`, and `start_crawl` warn once per call from shared prep.

    Runs in a fresh subprocess so the shared pytest process's `markers._warned`
    registry stays clean for `test_raw_run_layer.py`.
    """
    script = f"""
import json
import warnings
import anyio
from anyio.abc import ByteStream
import goodfetch_collie_client.markers as markers
from goodfetch_collie_client.connection import ClientConnection
import goodfetch_foxhound.read as read_mod
import goodfetch_foxhound.batch as batch_mod
import goodfetch_foxhound.foxhound as foxhound_mod
from goodfetch_foxhound import CrawlDeclaration, seed
from goodfetch_foxhound.testing import async_connect_over, connect_over

events = []
orig_warn_settings = markers.warn_deprecated_settings
orig_warn_experimental = markers.warn_experimental
orig_warn_entry = markers.warn_entry
orig_prepare_recording = ClientConnection.prepare_recording

def spy_warn_settings(settings, deprecated):
    events.append("warn_deprecated_settings")
    return orig_warn_settings(settings, deprecated)

def spy_warn_experimental(name):
    events.append(f"warn_experimental:{{name}}")
    return orig_warn_experimental(name)

def spy_warn_entry(name, experimental, deprecated):
    events.append(f"warn_entry:{{name}}")
    return orig_warn_entry(name, experimental, deprecated)

async def spy_prepare_recording(self, recording):
    events.append("prepare_recording")
    return await orig_prepare_recording(self, recording)

markers.warn_deprecated_settings = spy_warn_settings
markers.warn_experimental = spy_warn_experimental
markers.warn_entry = spy_warn_entry
ClientConnection.prepare_recording = spy_prepare_recording

# Also patch already-bound module references if any module imported them directly.
import sys
for mod_name, mod in list(sys.modules.items()):
    if mod is None or not mod_name.startswith("goodfetch_foxhound"):
        continue
    if getattr(mod, "warn_deprecated_settings", None) is orig_warn_settings:
        setattr(mod, "warn_deprecated_settings", spy_warn_settings)
    if getattr(mod, "warn_experimental", None) is orig_warn_experimental:
        setattr(mod, "warn_experimental", spy_warn_experimental)
    if getattr(mod, "warn_entry", None) is orig_warn_entry:
        setattr(mod, "warn_entry", spy_warn_entry)

DECL = CrawlDeclaration.model_validate({{
    "labels": [{{"name": "listing"}}],
    "datasets": [{{"name": "pages"}}],
}})

class Fake(ByteStream):
    def __init__(self):
        self._tx, self._rx = anyio.create_memory_object_stream(64)
        self._buf = bytearray()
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
                await self._reply({{"jsonrpc": "2.0", "id": req_id, "result": {{
                    "protocol_version": "0.1", "product": "foxhound",
                    "product_version": "0.0.0",
                    "engine_instance": "01J0000000000000000000098",
                    "resolved_settings": [],
                }}}})
            elif method == "bye":
                await self._reply({{"jsonrpc": "2.0", "id": req_id, "result": {{}}}})
                await self._tx.aclose()
            elif method == "run.abort":
                await self._reply({{"jsonrpc": "2.0", "id": req_id, "result": {{
                    "run_id": frame["params"]["run_id"],
                    "lifecycle": "stopped", "verdict": "stopped",
                }}}})
            elif method == "crawl.read":
                events.append("wire:crawl.read")
                await self._reply({{"jsonrpc": "2.0", "id": req_id, "result": {{
                    "run_id": "r1", "source_url": "https://e.test/",
                    "final_url": "https://e.test/", "base_url": "https://e.test/",
                    "status": 200, "fetched_at": "2026-12-28T00:00:00Z",
                    "main_content": "found",
                    "seed": {{"kind": "added", "id": "1", "url": "https://e.test/"}},
                }}}})
            elif method == "batch.start":
                events.append("wire:batch.start")
                await self._reply({{"jsonrpc": "2.0", "id": req_id, "result": {{
                    "run_id": "b1", "run_epoch": 1, "accepted_positions": 1,
                    "initial_upper_bound": 0, "positions": [{{
                        "position": 0, "input_url": "https://e.test/",
                        "correlation": {{"kind": "admitted", "crawl_request_id": "1"}},
                    }}],
                }}}})
            elif method == "crawl.start":
                events.append("wire:crawl.start")
                await self._reply({{"jsonrpc": "2.0", "id": req_id, "result": {{
                    "run_id": "c1", "started_as": "new", "lifecycle": "running",
                    "needs": "foxhound", "seeds": [],
                }}}})
    async def send_eof(self):
        await self._tx.aclose()
    async def aclose(self):
        await self._tx.aclose()
        await self._rx.aclose()

SETTINGS = {{"sample": {{"echo_repeats": 2}}}}

async def run_async():
    async with async_connect_over(Fake()) as fh:
        for _ in range(2):
            if "{entry}" == "read":
                await fh.read("https://e.test/", settings=SETTINGS)
            elif "{entry}" == "start_batch":
                async with await fh.start_batch(["https://e.test/"], settings=SETTINGS):
                    pass
            else:
                async with await fh.start_crawl(
                    DECL, seeds=[seed("https://e.test/", "listing")],
                    settings=SETTINGS, detached=True,
                ):
                    pass

def run_sync():
    with connect_over(Fake()) as fh:
        for _ in range(2):
            if "{entry}" == "read":
                fh.read("https://e.test/", settings=SETTINGS)
            elif "{entry}" == "start_batch":
                with fh.start_batch(["https://e.test/"], settings=SETTINGS):
                    pass
            else:
                with fh.start_crawl(
                    DECL, seeds=[seed("https://e.test/", "listing")],
                    settings=SETTINGS, detached=True,
                ):
                    pass

with warnings.catch_warnings(record=True) as caught:
    warnings.simplefilter("always")
    if "{mode}" == "async":
        anyio.run(run_async)
    else:
        run_sync()

dep_warnings = [
    str(w.message) for w in caught
    if issubclass(w.category, DeprecationWarning)
    and "sample.echo_repeats" in str(w.message)
]
print(json.dumps({{"dep_warnings": dep_warnings, "events": events}}))
"""
    completed = subprocess.run(
        [sys.executable, "-c", script],
        capture_output=True,
        text=True,
        check=True,
    )
    data = json.loads(completed.stdout)
    assert len(data["dep_warnings"]) == 1
    assert "sample.echo_repeats" in data["dep_warnings"][0]
    events: list[str] = data["events"]
    # Two calls => exactly 2 warn_deprecated_settings calls (1 per call, zero doubling).
    assert events.count("warn_deprecated_settings") == 2
    # No duplicate warn_experimental from generated AsyncFoxhoundOperations.crawl_read.
    assert not any(ev.startswith("warn_experimental:") for ev in events)
    # First warn_deprecated_settings precedes prepare_recording and wire send.
    first_warn = events.index("warn_deprecated_settings")
    first_rec = events.index("prepare_recording")
    first_wire = next(i for i, ev in enumerate(events) if ev.startswith("wire:"))
    assert first_warn < first_rec < first_wire


def test_start_crawl_does_not_warn_upstream_before_crawl_validation() -> None:
    """`start_crawl` warns inside shared prep, not redundantly in `foxhound.py`."""
    script = """
import json
import anyio
from anyio.abc import ByteStream
import goodfetch_collie_client.markers as markers
import goodfetch_foxhound._run_inputs as run_inputs_mod
from goodfetch_foxhound import AsyncCrawl, Crawl, seed
from goodfetch_foxhound.generated.errors import LabelUnhandledError
from goodfetch_foxhound.testing import async_connect_over, connect_over

calls = []
orig = markers.warn_deprecated_settings
def spy(settings, deprecated):
    calls.append(settings)
    return orig(settings, deprecated)

markers.warn_deprecated_settings = spy
run_inputs_mod.warn_deprecated_settings = spy

class Fake(ByteStream):
    def __init__(self):
        self._tx, self._rx = anyio.create_memory_object_stream(16)
        self._buf = bytearray()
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
            if frame.get("method") == "hello":
                await self._reply({"jsonrpc": "2.0", "id": frame["id"], "result": {
                    "protocol_version": "0.1", "product": "foxhound",
                    "product_version": "0.0.0",
                    "engine_instance": "01J0000000000000000000097",
                    "resolved_settings": [],
                }})
            elif frame.get("method") == "bye":
                await self._reply({"jsonrpc": "2.0", "id": frame["id"], "result": {}})
                await self._tx.aclose()
    async def send_eof(self):
        await self._tx.aclose()
    async def aclose(self):
        await self._tx.aclose()
        await self._rx.aclose()

SETTINGS = {"sample": {"echo_repeats": 2}}

caught = []

async def run_async():
    crawl = AsyncCrawl()
    listing = crawl.label("listing")
    async with async_connect_over(Fake()) as fh:
        try:
            await fh.start_crawl(
                crawl, seeds=[seed("https://e.test/", listing)], settings=SETTINGS
            )
        except LabelUnhandledError:
            caught.append("async")

def run_sync():
    crawl = Crawl()
    listing = crawl.label("listing")
    with connect_over(Fake()) as fh:
        try:
            fh.start_crawl(
                crawl, seeds=[seed("https://e.test/", listing)], settings=SETTINGS
            )
        except LabelUnhandledError:
            caught.append("sync")

anyio.run(run_async)
run_sync()
assert caught == ["async", "sync"], caught
print(json.dumps({"calls": len(calls)}))
"""
    completed = subprocess.run(
        [sys.executable, "-c", script],
        capture_output=True,
        text=True,
        check=True,
    )
    assert json.loads(completed.stdout) == {"calls": 0}

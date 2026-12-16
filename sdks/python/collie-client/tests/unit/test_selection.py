"""Multi-Run inspection, stopping, and Needs you ordering (#4833)."""

from __future__ import annotations

import json
import math
from typing import TYPE_CHECKING, cast

import anyio
import anyio.lowlevel
import pytest
from anyio.abc import ByteStream
from goodfetch_collie_client._relink import ChannelRelinking
from goodfetch_collie_client._rpc import Channel, ServedRequest, TransportEnd
from goodfetch_collie_client.connection import ClientConnection
from goodfetch_collie_client.generated.errors import (
    ERROR_CLASSES,
    CallCancelledError,
    ConnectionLostError,
)
from goodfetch_collie_client.generated.models import NeedsYouItem, RunId, RunReport
from goodfetch_collie_client.generated.operations import OPERATION_CLASSES
from goodfetch_collie_client.run_view import AsyncRunView, RunView
from goodfetch_collie_client.selection import (
    StopRunTarget,
    async_inspect_runs,
    async_stop_runs,
    inspect_runs,
    sort_needs_you_items,
    stop_runs,
)

if TYPE_CHECKING:
    from collections.abc import Mapping

    from goodfetch_collie_client.goodfetch_error import GoodfetchError


class _ScriptedPeer(ByteStream):
    """In-memory peer recording every JSON-RPC frame written by the SDK."""

    def __init__(self) -> None:
        self.written: list[dict[str, object]] = []
        self._in_send, self._in_recv = anyio.create_memory_object_stream[
            dict[str, object]
        ](math.inf)
        self._out_send, self._out_recv = anyio.create_memory_object_stream[bytes](
            math.inf
        )

    async def receive(self, max_bytes: int = 65536) -> bytes:
        del max_bytes
        try:
            return await self._out_recv.receive()
        except anyio.ClosedResourceError:
            raise anyio.EndOfStream from None

    async def send(self, item: bytes) -> None:
        await anyio.lowlevel.checkpoint()
        for line in item.decode().splitlines():
            frame = cast("dict[str, object]", json.loads(line))
            self.written.append(frame)
            self._in_send.send_nowait(frame)

    async def next_frame(self) -> dict[str, object]:
        return await self._in_recv.receive()

    def reply(self, payload: Mapping[str, object]) -> None:
        encoded = (json.dumps(payload) + "\n").encode()
        self._out_send.send_nowait(encoded)

    async def send_eof(self) -> None:
        self._out_send.close()

    async def aclose(self) -> None:
        self._out_send.close()
        self._in_send.close()


class _FakeAsyncConnection:
    """Minimal AsyncConnection adapter over a scripted ClientConnection."""

    def __init__(self, conn: ClientConnection) -> None:
        self._conn = conn

    async def call(
        self,
        operation: str,
        params: Mapping[str, object] | None = None,
    ) -> object:
        return await self._conn.raw(operation, params or {})

    async def open_run(self, run_id: str) -> AsyncRunView:
        return await self._conn.open_run(run_id)


def _wire_report(run_id: str, lifecycle: str) -> dict[str, object]:
    return {
        "run_id": run_id,
        "lifecycle": lifecycle,
        "verdict": "verified",
        "verdict_reasons": [],
        "completeness": "complete" if lifecycle == "finished" else "incomplete",
        "completeness_reasons": [],
        "started_at": "2026-12-01T09:00:00Z",
        "ended_at": "2026-12-01T09:05:00Z",
        "usage": {
            "model": {
                "calls": 0,
                "tokens": 0,
                "input_tokens": 0,
                "cache_read_tokens": 0,
                "cache_write_tokens": 0,
                "output_tokens": 0,
                "reasoning_tokens": 0,
                "price": None,
            },
            "browser_time": 0,
            "proxy_bytes": 0,
            "requests": 0,
        },
        "weakened": [],
        "warnings": [],
    }


async def _open_client(peer: _ScriptedPeer) -> ClientConnection:
    async def greet() -> None:
        hello = await peer.next_frame()
        assert hello["method"] == "hello"
        peer.reply(
            {
                "jsonrpc": "2.0",
                "id": hello["id"],
                "result": {
                    "protocol_version": "0.1",
                    "product": "collie",
                    "product_version": "0.0.0",
                    "engine_instance": "0123456789abcdef",
                },
            }
        )

    conn: ClientConnection | None = None

    async def opening() -> None:
        nonlocal conn
        conn = await ClientConnection.open(
            peer,
            needs="collie",
            error_classes=ERROR_CLASSES,
        )

    async with anyio.create_task_group() as group:
        group.start_soon(greet)
        group.start_soon(opening)
    assert conn is not None
    return conn


@pytest.mark.anyio
async def test_channel_resend_false_suppresses_replay_across_reconnect() -> None:
    """resend=False fails with connection_lost without replaying on reconnect."""
    first = _ScriptedPeer()
    second = _ScriptedPeer()

    class _Owner:
        async def ended(self, end: TransportEnd) -> GoodfetchError:
            del end
            return CallCancelledError("ended")

        def notified(self, method: str, params: object) -> None:
            del method, params

        def serves(self, request: ServedRequest) -> bool:
            del request
            return False

    channel = Channel(first, _Owner(), ERROR_CLASSES)

    async def reopen() -> ByteStream:
        return second

    async def greet(ahead: object) -> None:
        del ahead

    channel.relink_with(
        ChannelRelinking(
            resends=lambda method: (
                OPERATION_CLASSES.get(method) in {"read", "idempotent_write"}
            ),
            within=5.0,
            closing=lambda: False,
            reopen=reopen,
            greet=greet,
            gave_up=lambda _: CallCancelledError("gave up"),
        )
    )

    caught: list[BaseException] = []

    async def invoke() -> None:
        try:
            await channel.call(
                "run.stop",
                {
                    "run_id": "r-1",
                    "expected_instance": "00000000000000000000000000000001",
                },
                resend=False,
            )
        except BaseException as err:
            caught.append(err)

    async def drive() -> None:
        frame = await first.next_frame()
        assert frame["method"] == "run.stop"
        # Drop the first link without replying; relink opens `second`.
        await first.send_eof()
        await anyio.sleep(0.35)
        await channel.close()

    async with anyio.create_task_group() as group:
        group.start_soon(invoke)
        group.start_soon(drive)

    assert len(caught) == 1
    assert isinstance(caught[0], ConnectionLostError)
    # ZERO replay of run.stop reached the reconnected link!
    assert [f.get("method") for f in second.written] == []


@pytest.mark.anyio
async def test_async_inspect_and_stop_runs_ac1_ac2_ac3() -> None:
    """Inspect preserves missing/erased; stop enforces continuity and cancel."""
    peer = _ScriptedPeer()
    conn = await _open_client(peer)
    adapter = _FakeAsyncConnection(conn)

    # Empty selections -> 0 wire calls.
    assert await async_inspect_runs(adapter, []) == []  # type: ignore[arg-type]
    assert await async_stop_runs(adapter, []) == []  # type: ignore[arg-type]
    assert len(peer.written) == 1  # Only hello

    async def drive_inspect() -> None:
        req = await peer.next_frame()
        assert req["method"] == "run.list"
        assert cast("dict[str, object]", req["params"])["run_ids"] == [
            "r-missing",
            "r-erased",
            "r-none",
        ]
        peer.reply(
            {
                "jsonrpc": "2.0",
                "id": req["id"],
                "result": {
                    "runs": [
                        {
                            "run_id": "r-missing",
                            "location": "runs/r-missing",
                            "kind": "collie",
                            "needs": "collie",
                            "tags": [],
                            "lifecycle": "stopped",
                            "verdict": "rejected",
                            "completeness": "incomplete",
                            "started_at": "2026-12-01T09:00:00Z",
                            "ended_at": "2026-12-01T09:02:00Z",
                            "presence": "missing",
                            "replayed": False,
                        },
                        {
                            "run_id": "r-erased",
                            "location": "runs/r-erased",
                            "kind": "collie",
                            "needs": "collie",
                            "tags": [],
                            "lifecycle": "finished",
                            "verdict": "verified",
                            "completeness": "unverified",
                            "started_at": "2026-12-01T09:00:00Z",
                            "ended_at": "2026-12-01T09:03:00Z",
                            "presence": "erased",
                            "replayed": False,
                        },
                    ]
                },
            }
        )

    inspect_result = []

    async def run_inspect() -> None:
        inspect_result.extend(
            await async_inspect_runs(adapter, ["r-missing", "r-erased", "r-none"])  # type: ignore[arg-type]
        )

    async with anyio.create_task_group() as group:
        group.start_soon(drive_inspect)
        group.start_soon(run_inspect)

    assert [o.kind for o in inspect_result] == ["inspected", "inspected", "not_found"]
    assert inspect_result[0].row is not None
    assert inspect_result[0].row.presence == "missing"
    assert inspect_result[1].row is not None
    assert inspect_result[1].row.presence == "erased"

    # Stop with finished-report race, continuity refusal, and midway cancel -> unsent.
    cancel_flag = False

    async def drive_stop() -> None:
        nonlocal cancel_flag
        stop1 = await peer.next_frame()
        assert stop1["method"] == "run.stop"
        assert cast("dict[str, object]", stop1["params"]) == {
            "run_id": "r-finished",
            "expected_instance": "00000000000000000000000000000001",
        }
        peer.reply(
            {
                "jsonrpc": "2.0",
                "id": stop1["id"],
                "result": _wire_report("r-finished", "finished"),
            }
        )

        stop2 = await peer.next_frame()
        assert stop2["method"] == "run.stop"
        cancel_flag = True
        peer.reply(
            {
                "jsonrpc": "2.0",
                "id": stop2["id"],
                "error": {
                    "code": -32000,
                    "message": "Run was replaced",
                    "data": {
                        "code": "run_conflict",
                        "group": "program",
                        "retryable": False,
                        "run_id": "r-replaced",
                        "differences": [],
                        "reason": "run_replaced",
                    },
                },
            }
        )

    stop_result = []

    async def run_stop() -> None:
        stop_result.extend(
            await async_stop_runs(
                adapter,  # type: ignore[arg-type]
                [
                    StopRunTarget(
                        run_id="r-finished",
                        expected_instance="00000000000000000000000000000001",
                    ),
                    StopRunTarget(
                        run_id="r-replaced",
                        expected_instance="00000000000000000000000000000002",
                    ),
                    StopRunTarget(
                        run_id="r-unsent",
                        expected_instance="00000000000000000000000000000003",
                    ),
                ],
                cancelled=lambda: cancel_flag,
            )
        )

    async with anyio.create_task_group() as group:
        group.start_soon(drive_stop)
        group.start_soon(run_stop)

    assert [(o.run_id, o.kind) for o in stop_result] == [
        ("r-finished", "stopped"),
        ("r-replaced", "refused"),
        ("r-unsent", "unsent"),
    ]
    assert stop_result[0].report is not None
    assert stop_result[0].report.lifecycle == "finished"
    assert stop_result[1].continuity_failed is True
    assert [f.get("method") for f in peer.written].count("run.start") == 0
    assert [f.get("method") for f in peer.written].count("run.stop") == 2

    await peer.aclose()
    await conn.close()


def test_sort_needs_you_items_by_parsed_instant_then_id() -> None:
    """Needs you ordering parses offsets and sub-seconds before ID tie-break."""
    items = [
        NeedsYouItem.model_validate(
            {
                "id": "b-later",
                "kind": "storage_level",
                "since": "2026-11-03T09:30:00.600Z",
                "summary": "later",
                "actions": [],
            }
        ),
        NeedsYouItem.model_validate(
            {
                "id": "z-earliest",
                "kind": "storage_level",
                "since": "2026-11-03T11:30:00.500+02:00",
                "summary": "offset tie",
                "actions": [],
            }
        ),
        NeedsYouItem.model_validate(
            {
                "id": "a-tie",
                "kind": "storage_level",
                "since": "2026-11-03T09:30:00.500Z",
                "summary": "utc tie",
                "actions": [],
            }
        ),
    ]
    ordered = sort_needs_you_items(items)
    assert [item.id for item in ordered] == ["a-tie", "z-earliest", "b-later"]


def test_sync_inspect_and_stop_runs_parity() -> None:
    """Sync inspect_runs and stop_runs mirror async behavior cleanly."""

    class _SyncFakeView:
        def __init__(self, run_id: str) -> None:
            self.run_id = run_id

        def stop(
            self,
            *,
            timeout: int | None = None,
            expected_instance: str | None = None,
            resend: bool = True,
        ) -> RunReport:
            assert resend is False
            assert expected_instance == "00000000000000000000000000000009"
            del timeout
            return RunReport.model_validate(_wire_report(self.run_id, "stopped"))

        def close(self) -> None:
            pass

    class _SyncFakeConn:
        def call(
            self,
            operation: str,
            params: Mapping[str, object] | None = None,
            *,
            timeout: int | None = None,
        ) -> object:
            del timeout
            assert operation == "run.list"
            assert params == {"run_ids": ["r-1"]}
            return {
                "runs": [
                    {
                        "run_id": "r-1",
                        "location": "runs/r-1",
                        "kind": "collie",
                        "needs": "collie",
                        "tags": [],
                        "lifecycle": "running",
                        "started_at": "2026-12-01T09:00:00Z",
                        "presence": "present",
                        "replayed": False,
                        "run_instance": "00000000000000000000000000000009",
                    }
                ]
            }

        def open_run(self, run_id: str) -> _SyncFakeView:
            return _SyncFakeView(run_id)

    conn = _SyncFakeConn()
    inspected = inspect_runs(conn, ["r-1"])  # type: ignore[arg-type]
    assert len(inspected) == 1
    assert inspected[0].kind == "inspected"
    assert inspected[0].row is not None
    assert inspected[0].row.run_instance is not None
    assert inspected[0].row.run_instance.root == "00000000000000000000000000000009"

    stopped = stop_runs(
        conn,  # type: ignore[arg-type]
        [
            StopRunTarget(
                run_id="r-1", expected_instance="00000000000000000000000000000009"
            )
        ],
    )
    assert len(stopped) == 1
    assert stopped[0].kind == "stopped"
    # Verify unused imports kept clean by ruff
    assert RunView is not None and RunId is not None

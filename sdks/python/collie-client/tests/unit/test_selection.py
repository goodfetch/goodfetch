"""Multi-Run inspection, stopping, and Needs you ordering (#4833)."""

from __future__ import annotations

import contextlib
import gc
import json
import math
import queue
import re
import threading
import warnings
from datetime import timedelta
from typing import TYPE_CHECKING, cast

import anyio
import anyio.from_thread
import anyio.lowlevel
import pytest
from anyio.abc import ByteStream
from goodfetch_collie_client._lifecycle import open_sync
from goodfetch_collie_client._relink import ChannelRelinking
from goodfetch_collie_client._rpc import (
    Channel,
    ChannelBounds,
    ServedRequest,
    TransportEnd,
    error_of_reply,
)
from goodfetch_collie_client.connection import ClientConnection
from goodfetch_collie_client.connection_type import Connection
from goodfetch_collie_client.generated.errors import (
    ERROR_CLASSES,
    CallCancelledError,
    ClosedError,
    ConnectionLostError,
    ConnectionOverloadedError,
    ProgramError,
    SettingInvalidError,
    ValueInvalidError,
)
from goodfetch_collie_client.generated.models import NeedsYouItem, RunId
from goodfetch_collie_client.generated.operations import OPERATION_CLASSES
from goodfetch_collie_client.goodfetch_error import (
    __all__ as GOODFETCH_ERROR_EXPORTS,
)
from goodfetch_collie_client.goodfetch_error import (
    in_call,
    is_engine_reply_error,
    is_local_validation_error,
    mark_local_validation,
)
from goodfetch_collie_client.handle import not_given, timeout_of
from goodfetch_collie_client.handlerless import PlanReplayTarget
from goodfetch_collie_client.raw_call import raw_params
from goodfetch_collie_client.run import Run
from goodfetch_collie_client.run_view import AsyncRunView, RunView
from goodfetch_collie_client.selection import (
    AsyncRunSelection,
    DispatchDecision,
    RunSelection,
    SelectedRunSpec,
    SelectionCancel,
    StartSelectionOptions,
    StopRunTarget,
    UnsentReason,
    async_inspect_runs,
    async_stop_runs,
    classify_start_error,
    inspect_runs,
    invalid_selection_params,
    new_planned_run_id,
    sort_needs_you_items,
    stop_runs,
)

if TYPE_CHECKING:
    from collections.abc import Callable, Generator, Mapping

    from goodfetch_collie_client.goodfetch_error import GoodfetchError
    from goodfetch_collie_client.run import AsyncRun
    from goodfetch_collie_client.selection import (
        InspectRunOutcome,
        PlannedRun,
        StartRunOutcome,
        StopRunOutcome,
    )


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


class _SyncScriptedPeer(ByteStream):
    """Thread-safe in-memory peer driving a real sync `Connection` on `PrivateLoop`."""

    def __init__(
        self,
        *,
        max_calls_in_flight: int | None = None,
        auto_abort: bool = True,
    ) -> None:
        self._max_calls_in_flight = max_calls_in_flight
        self._auto_abort = auto_abort
        self._lock = threading.Lock()
        self.written: list[dict[str, object]] = []
        self._frames: queue.Queue[dict[str, object]] = queue.Queue()
        self._out_send, self._out_recv = anyio.create_memory_object_stream[bytes](
            math.inf
        )
        self._token: anyio.lowlevel.EventLoopToken | None = None
        self._closed = False

    def _enqueue_reply_on_loop(self, payload: Mapping[str, object]) -> None:
        if self._closed:
            return
        encoded = (json.dumps(payload) + "\n").encode()
        with contextlib.suppress(anyio.ClosedResourceError, anyio.BrokenResourceError):
            self._out_send.send_nowait(encoded)

    async def receive(self, max_bytes: int = 65536) -> bytes:
        del max_bytes
        if self._token is None:
            self._token = anyio.lowlevel.current_token()
        try:
            return await self._out_recv.receive()
        except anyio.ClosedResourceError:
            raise anyio.EndOfStream from None

    async def send(self, item: bytes) -> None:
        if self._token is None:
            self._token = anyio.lowlevel.current_token()
        await anyio.lowlevel.checkpoint()
        for line in item.decode().splitlines():
            frame = cast("dict[str, object]", json.loads(line))
            with self._lock:
                self.written.append(frame)
            method = frame.get("method")
            if method == "hello":
                result: dict[str, object] = {
                    "protocol_version": "0.1",
                    "product": "collie",
                    "product_version": "0.0.0",
                    "engine_instance": "0123456789abcdef",
                }
                if self._max_calls_in_flight is not None:
                    result["max_calls_in_flight"] = self._max_calls_in_flight
                self._enqueue_reply_on_loop(
                    {"jsonrpc": "2.0", "id": frame["id"], "result": result}
                )
            elif method == "bye":
                self._enqueue_reply_on_loop(
                    {"jsonrpc": "2.0", "id": frame["id"], "result": {}}
                )
                self._closed = True
                self._out_send.close()
            elif method == "run.abort" and self._auto_abort:
                params = cast("dict[str, object]", frame.get("params", {}))
                run_id = str(params.get("run_id", ""))
                self._enqueue_reply_on_loop(
                    {
                        "jsonrpc": "2.0",
                        "id": frame["id"],
                        "result": _wire_report(run_id, "stopped"),
                    }
                )
            else:
                self._frames.put(frame)

    def next_frame(self, *, timeout: float = 5.0) -> dict[str, object]:
        return self._frames.get(timeout=timeout)

    def reply(self, payload: Mapping[str, object]) -> None:
        assert self._token is not None
        anyio.from_thread.run_sync(
            self._enqueue_reply_on_loop, payload, token=self._token
        )

    def settle_loop(self, turns: int = 10) -> None:
        assert self._token is not None

        async def _spin() -> None:
            for _ in range(turns):
                await anyio.lowlevel.checkpoint()

        anyio.from_thread.run(_spin, token=self._token)

    def written_methods(self) -> list[object]:
        with self._lock:
            return [frame.get("method") for frame in self.written]

    def close_from_thread(self) -> None:
        if self._token is None:
            return
        with contextlib.suppress(RuntimeError, anyio.EndOfStream):
            anyio.from_thread.run_sync(self._close_on_loop, token=self._token)

    def _close_on_loop(self) -> None:
        self._closed = True
        self._out_send.close()

    async def send_eof(self) -> None:
        self._closed = True
        self._out_send.close()

    async def aclose(self) -> None:
        self._closed = True
        self._out_send.close()
        self._out_recv.close()


def _open_sync_connection(peer: _SyncScriptedPeer) -> Connection:
    async def opening() -> ClientConnection:
        return await ClientConnection.open(
            peer,
            needs="collie",
            error_classes=ERROR_CLASSES,
        )

    return open_sync(opening, Connection)


@contextlib.contextmanager
def _drive_in_thread(
    peer: _SyncScriptedPeer,
    target: Callable[[], None],
) -> Generator[None, None, None]:
    errors: list[BaseException] = []

    def _runner() -> None:
        try:
            target()
        except BaseException as err:
            errors.append(err)
            peer.close_from_thread()

    thread = threading.Thread(target=_runner, daemon=True)
    thread.start()
    try:
        yield
    finally:
        thread.join(timeout=5.0)
    assert not thread.is_alive()
    assert errors == []


class _FakeAsyncConnection:
    """Minimal AsyncConnection adapter over a scripted ClientConnection."""

    def __init__(self, conn: ClientConnection) -> None:
        self._conn = conn

    async def start(self, **kwargs: object) -> object:
        return await self._conn.start(**kwargs)  # type: ignore[arg-type]

    async def start_recipe(self, recipe: str, **kwargs: object) -> object:
        return await self._conn.start_recipe(recipe, **kwargs)  # type: ignore[arg-type]

    async def start_catalog_run(self, target: object, **kwargs: object) -> object:
        return await self._conn.start_catalog_run(target, **kwargs)  # type: ignore[arg-type]

    async def call(
        self,
        operation: str,
        params: Mapping[str, object] | None = None,
    ) -> object:
        return await self._conn.raw(operation, params or {})

    async def open_run(self, run_id: str) -> AsyncRunView:
        return await self._conn.open_run(run_id)


def _wire_row(
    run_id: str,
    *,
    lifecycle: str = "finished",
    presence: str = "present",
    run_instance: str | None = None,
) -> dict[str, object]:
    empty_tags: list[str] = []
    row: dict[str, object] = {
        "run_id": run_id,
        "location": f"runs/{run_id}",
        "kind": "collie",
        "needs": "collie",
        "tags": empty_tags,
        "lifecycle": lifecycle,
        "verdict": None if lifecycle == "running" else "verified",
        "completeness": None if lifecycle == "running" else "complete",
        "started_at": "2026-12-01T09:00:00Z",
        "ended_at": None if lifecycle == "running" else "2026-12-01T09:05:00Z",
        "presence": presence,
        "replayed": False,
    }
    if run_instance is not None:
        row["run_instance"] = run_instance
    return row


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


async def _open_client(
    peer: _ScriptedPeer,
    *,
    max_calls_in_flight: int | None = None,
    max_pending_calls: int | None = None,
    reopen: object | None = None,
) -> ClientConnection:
    async def greet() -> None:
        hello = await peer.next_frame()
        assert hello["method"] == "hello"
        result: dict[str, object] = {
            "protocol_version": "0.1",
            "product": "collie",
            "product_version": "0.0.0",
            "engine_instance": "0123456789abcdef",
        }
        if max_calls_in_flight is not None:
            result["max_calls_in_flight"] = max_calls_in_flight
        peer.reply({"jsonrpc": "2.0", "id": hello["id"], "result": result})

    conn: ClientConnection | None = None

    async def opening() -> None:
        nonlocal conn
        from goodfetch_collie_client._relink import Reconnect

        reconnect = (
            None
            if reopen is None
            else Reconnect(
                operation_classes=OPERATION_CLASSES,
                reopen=reopen,  # type: ignore[arg-type]
            )
        )
        bounds = (
            None
            if max_pending_calls is None
            else ChannelBounds(max_pending_calls=max_pending_calls)
        )
        conn = await ClientConnection.open(
            peer,
            needs="collie",
            error_classes=ERROR_CLASSES,
            bounds=bounds,
            reconnect=reconnect,
        )

    async with anyio.create_task_group() as group:
        group.start_soon(greet)
        group.start_soon(opening)
    assert conn is not None
    return conn


def _wire_run_started(run_id: str) -> dict[str, object]:
    return {
        "run_id": run_id,
        "lifecycle": "running",
        "started_at": "2026-12-01T09:00:00Z",
        "started_as": "new",
        "needs": "collie",
    }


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

    closing = False
    greeted = anyio.Event()
    invoke_done = anyio.Event()

    async def reopen() -> ByteStream:
        return second

    async def greet(ahead: object) -> None:
        del ahead
        greeted.set()

    channel.relink_with(
        ChannelRelinking(
            resends=lambda method: (
                OPERATION_CLASSES.get(method) in {"read", "idempotent_write"}
            ),
            within=5.0,
            closing=lambda: closing,
            reopen=reopen,
            greet=greet,
            gave_up=lambda _: CallCancelledError("gave up"),
        )
    )

    caught: list[BaseException] = []

    async def wait_relink() -> None:
        await channel.wait_ended()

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
        finally:
            invoke_done.set()

    async def drive() -> None:
        nonlocal closing
        frame = await first.next_frame()
        assert frame["method"] == "run.stop"
        # Drop the first link without replying; wait until relink greets `second`
        # and the in-flight call settles with ConnectionLostError before closing.
        await first.send_eof()
        with anyio.fail_after(5.0):
            await greeted.wait()
            await invoke_done.wait()
        await anyio.lowlevel.checkpoint()
        closing = True
        await channel.close()
        await second.send_eof()

    async with anyio.create_task_group() as group:
        group.start_soon(wait_relink)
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
        empty_tags: list[str] = []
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
                            "tags": empty_tags,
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
                            "tags": empty_tags,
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

    inspect_result: list[InspectRunOutcome] = []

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

    stop_result: list[StopRunOutcome] = []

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
    """Sync inspect_runs and stop_runs drive real `Connection` over `PrivateLoop`."""
    peer = _SyncScriptedPeer()
    with _open_sync_connection(peer) as conn:
        assert inspect_runs(conn, []) == []
        assert stop_runs(conn, []) == []
        assert peer.written_methods() == ["hello"]

        def drive_inspect() -> None:
            req = peer.next_frame()
            assert req["method"] == "run.list"
            params = cast("dict[str, object]", req["params"])
            assert params["run_ids"] == ["r-1"]
            assert params["include_report"] is True
            peer.reply(
                {
                    "jsonrpc": "2.0",
                    "id": req["id"],
                    "result": {
                        "runs": [
                            _wire_row(
                                "r-1",
                                run_instance="00000000000000000000000000000009",
                            )
                        ],
                        "reports": {
                            "r-1": {
                                "status": "available",
                                "report": _wire_report("r-1", "finished"),
                            }
                        },
                    },
                }
            )

        with _drive_in_thread(peer, drive_inspect):
            inspected = inspect_runs(conn, ["r-1"], include_report=True)

        assert len(inspected) == 1
        assert inspected[0].kind == "inspected"
        assert inspected[0].row is not None
        assert inspected[0].row.run_instance is not None
        assert inspected[0].row.run_instance.root == "00000000000000000000000000000009"
        assert inspected[0].report is not None
        assert inspected[0].report.lifecycle == "finished"
        assert "run.report" not in peer.written_methods()

        def drive_stop() -> None:
            req = peer.next_frame()
            assert req["method"] == "run.stop"
            assert req["params"] == {
                "run_id": "r-1",
                "expected_instance": "00000000000000000000000000000009",
            }
            peer.reply(
                {
                    "jsonrpc": "2.0",
                    "id": req["id"],
                    "result": _wire_report("r-1", "stopped"),
                }
            )

        with _drive_in_thread(peer, drive_stop):
            stopped = stop_runs(
                conn,
                [
                    StopRunTarget(
                        run_id="r-1",
                        expected_instance="00000000000000000000000000000009",
                    )
                ],
            )

        assert len(stopped) == 1
        assert stopped[0].kind == "stopped"
        assert stopped[0].report is not None
        assert stopped[0].report.lifecycle == "stopped"
    assert RunView is not None and RunId is not None


def test_planned_run_ids_are_distinct_26_char_crockford_ulids() -> None:
    """new_planned_run_id emits distinct 26-char lowercase Crockford ULIDs."""
    pattern = re.compile(r"^[0-9a-hjkmnp-tv-z]{26}$")
    seen: set[str] = set()
    for _ in range(128):
        run_id = new_planned_run_id()
        assert pattern.match(run_id)
        assert run_id not in seen
        seen.add(run_id)


@pytest.mark.anyio
async def test_async_run_selection_review_isolation_detached_and_auth() -> None:
    """Selection enforces revision freshness, isolation, detached, and authorize."""
    peer = _ScriptedPeer()
    conn = await _open_client(peer)
    adapter = _FakeAsyncConnection(conn)

    # Empty selection sends zero wire calls.
    empty = AsyncRunSelection()
    assert await empty.start(empty.review(), adapter) == []  # type: ignore[arg-type]
    assert len(peer.written) == 1  # Only hello

    shared_tags = ["shared"]
    shared_creds = {"account": "a"}
    shared_settings = {"timeout": {"navigation": 15_000}}

    selection = AsyncRunSelection()
    p0 = selection.add(
        SelectedRunSpec.recipe_run(
            "daily-sync",
            detached=True,
            label="acct-a",
            tags=shared_tags,
            settings=shared_settings,  # type: ignore[arg-type]
            session_name="sess-a",
            credentials=shared_creds,
            effect_approvals=["write-report"],
        )
    )
    p1 = selection.add(
        SelectedRunSpec.catalog_run(
            PlanReplayTarget(plan="checkout.plan.json"),
            detached=True,
            label="acct-b",
            session_name="sess-b",
            credentials={"account": "b"},
            effect_approvals=["submit-order"],
        )
    )
    p2 = selection.add(
        SelectedRunSpec.run(
            label="acct-c",
            effect_approvals=["submit-order"],
        )
    )
    p3 = selection.add(SelectedRunSpec.run(label="deselected"))
    selection.deselect(p3)

    # Mutating caller inputs must not leak into stored selection specs.
    shared_tags.append("leaked")
    shared_creds["account"] = "mutated"
    shared_settings["timeout"]["navigation"] = 99_999

    stale_review = selection.review()
    assert len(stale_review) == 3
    assert stale_review.planned[0].spec.tags == ("shared",)
    assert stale_review.planned[0].spec.credentials == {"account": "a"}
    assert stale_review.planned[0].spec.settings == {"timeout": {"navigation": 15_000}}

    # Any mutation bumps revision and rejects stale review unsent with 0 wire calls.
    selection.set_effect_approvals(p0, ["write-report", "audit"])
    with pytest.raises(ProgramError) as exc_info:
        await selection.start(stale_review, adapter)  # type: ignore[arg-type]
    assert exc_info.value.code == "invalid_params"
    assert len(peer.written) == 1

    review = selection.review()
    id0, id1, id2 = [entry.run_id for entry in review.planned]

    async def drive() -> None:
        req0 = await peer.next_frame()
        assert req0["method"] == "recipe.start"
        params0 = cast("dict[str, object]", req0["params"])
        assert params0["run_id"] == id0
        assert params0["detached"] is True
        peer.reply(
            {
                "jsonrpc": "2.0",
                "id": req0["id"],
                "result": _wire_run_started(id0),
            }
        )

        req1 = await peer.next_frame()
        assert req1["method"] == "catalog_run.start"
        params1 = cast("dict[str, object]", req1["params"])
        assert params1["run_id"] == id1
        assert params1["detached"] is True
        peer.reply(
            {
                "jsonrpc": "2.0",
                "id": req1["id"],
                "error": {
                    "code": -32000,
                    "message": "Detach unsupported on attached engine",
                    "data": {
                        "code": "detach_unsupported",
                        "group": "program",
                        "retryable": False,
                        "target": "catalog_run",
                    },
                },
            }
        )

    outcomes: list[StartRunOutcome[AsyncRun]] = []

    async def run_start() -> None:
        outcomes.extend(
            await selection.start(
                review,
                adapter,  # type: ignore[arg-type]
                StartSelectionOptions(
                    authorize=lambda planned: (
                        DispatchDecision.effect_approval_revoked(
                            "submit-order", "revoked before dispatch"
                        )
                        if planned.position == p2
                        else DispatchDecision.allow()
                    )
                ),
            )
        )

    async with anyio.create_task_group() as group:
        group.start_soon(drive)
        group.start_soon(run_start)

    assert [(o.position, o.run_id, o.kind) for o in outcomes] == [
        (p0, id0, "started"),
        (p1, id1, "refused"),
        (p2, id2, "unsent"),
    ]
    assert outcomes[2].reason == UnsentReason.effect_approval_revoked(
        "submit-order", "revoked before dispatch"
    )
    assert [f.get("method") for f in peer.written] == [
        "hello",
        "recipe.start",
        "catalog_run.start",
    ]
    await peer.aclose()
    await conn.close()


@pytest.mark.anyio
async def test_async_run_selection_no_resend_on_reconnect() -> None:
    """Selection starts fail uncertain with 0 replays; single start still replays."""
    first = _ScriptedPeer()
    second = _ScriptedPeer()
    reopened = False

    async def reopen() -> ByteStream:
        nonlocal reopened
        if reopened:
            msg = "no third transport"
            raise RuntimeError(msg)
        reopened = True
        return second

    conn = await _open_client(first, reopen=reopen)
    adapter = _FakeAsyncConnection(conn)

    selection = AsyncRunSelection()
    selection.add(SelectedRunSpec.run())
    review = selection.review()
    planned_id = review.planned[0].run_id
    direct_id = "01j00000000000000000000001"

    selection_outcomes: list[StartRunOutcome[AsyncRun]] = []
    direct_runs: list[AsyncRun] = []

    async def run_selection() -> None:
        selection_outcomes.extend(
            await selection.start(review, adapter)  # type: ignore[arg-type]
        )

    async def run_direct() -> None:
        direct_runs.append(await conn.start(run_id=direct_id))

    async def drive() -> None:
        req1 = await first.next_frame()
        req2 = await first.next_frame()
        assert {req1["method"], req2["method"]} == {"run.start"}
        await first.send_eof()

        hello2 = await second.next_frame()
        assert hello2["method"] == "hello"
        second.reply(
            {
                "jsonrpc": "2.0",
                "id": hello2["id"],
                "result": {
                    "protocol_version": "0.1",
                    "product": "collie",
                    "product_version": "0.0.0",
                    "engine_instance": "0123456789abcdef",
                },
            }
        )

        # Only direct single start replays on `second`!
        replayed = await second.next_frame()
        assert replayed["method"] == "run.start"
        assert cast("dict[str, object]", replayed["params"])["run_id"] == direct_id
        second.reply(
            {
                "jsonrpc": "2.0",
                "id": replayed["id"],
                "result": _wire_run_started(direct_id),
            }
        )

    async with anyio.create_task_group() as group:
        group.start_soon(run_selection)
        group.start_soon(run_direct)
        group.start_soon(drive)

    assert len(selection_outcomes) == 1
    assert selection_outcomes[0].kind == "uncertain"
    assert selection_outcomes[0].run_id == planned_id
    assert len(direct_runs) == 1
    assert direct_runs[0].id == direct_id
    second_starts = [f for f in second.written if f.get("method") == "run.start"]
    assert len(second_starts) == 1
    assert cast("dict[str, object]", second_starts[0]["params"])["run_id"] == direct_id

    async def drive_close() -> None:
        req = await second.next_frame()
        if req.get("method") == "run.abort":
            second.reply(
                {
                    "jsonrpc": "2.0",
                    "id": req["id"],
                    "result": _wire_report(direct_id, "stopped"),
                }
            )
        await second.aclose()

    async with anyio.create_task_group() as group:
        group.start_soon(drive_close)
        group.start_soon(conn.close)


@pytest.mark.anyio
async def test_async_run_selection_4870_queue_expiry_and_overload() -> None:
    """#4870: queued expiry (calls_in_flight) & overload classify unsent, 0 sends."""
    # 1. max_calls_in_flight=1 + dispatch_timeout -> queued entry expires unsent.
    peer = _ScriptedPeer()
    conn = await _open_client(peer, max_calls_in_flight=1)
    adapter = _FakeAsyncConnection(conn)

    sel = AsyncRunSelection()
    sel.add(SelectedRunSpec.run())
    sel.add(SelectedRunSpec.run())
    review = sel.review()

    outcomes: list[StartRunOutcome[AsyncRun]] = []
    expiry_done = anyio.Event()

    async def run_expiry() -> None:
        try:
            outcomes.extend(
                await sel.start(
                    review,
                    adapter,  # type: ignore[arg-type]
                    StartSelectionOptions(
                        max_concurrency=2,
                        dispatch_timeout=timedelta(milliseconds=250),
                    ),
                )
            )
        finally:
            expiry_done.set()

    async def drive_expiry() -> None:
        first_req = await peer.next_frame()
        assert first_req["method"] == "run.start"
        # Hold the single slot until dispatch_timeout expires both the queued
        # entry (unsent) and the unanswered in-flight call (uncertain).
        with anyio.fail_after(5.0):
            cancel_frame = await peer.next_frame()
            assert cancel_frame["method"] == "$/cancel"
            await expiry_done.wait()

    async with anyio.create_task_group() as group:
        group.start_soon(run_expiry)
        group.start_soon(drive_expiry)

    assert {o.kind for o in outcomes} == {"uncertain", "unsent"}
    unsent = [o for o in outcomes if o.kind == "unsent"]
    assert len(unsent) == 1
    assert unsent[0].reason == UnsentReason.queue_expired("calls_in_flight")
    assert [f.get("method") for f in peer.written].count("run.start") == 1
    await peer.aclose()
    with contextlib.suppress(Exception):
        await conn.close()

    # 2. max_pending_calls=1 -> second concurrent start rejected locally as overloaded.
    peer2 = _ScriptedPeer()
    conn2 = await _open_client(peer2, max_pending_calls=1)
    overloaded_seen = anyio.Event()

    class _LatchingConnection(_FakeAsyncConnection):
        async def start(self, **kwargs: object) -> object:
            try:
                return await super().start(**kwargs)
            except ConnectionOverloadedError:
                overloaded_seen.set()
                raise

    adapter2 = _LatchingConnection(conn2)

    sel2 = AsyncRunSelection()
    sel2.add(SelectedRunSpec.run())
    sel2.add(SelectedRunSpec.run())
    review2 = sel2.review()
    outcomes2: list[StartRunOutcome[AsyncRun]] = []

    async def run_overload() -> None:
        outcomes2.extend(
            await sel2.start(
                review2,
                adapter2,  # type: ignore[arg-type]
                StartSelectionOptions(max_concurrency=2),
            )
        )

    async def drive_overload() -> None:
        req = await peer2.next_frame()
        assert req["method"] == "run.start"
        started_id = str(cast("dict[str, object]", req["params"])["run_id"])
        # Wait deterministically for the concurrent start to hit local overload
        # before replying and freeing the single pending slot.
        with anyio.fail_after(5.0):
            await overloaded_seen.wait()
        peer2.reply(
            {
                "jsonrpc": "2.0",
                "id": req["id"],
                "result": _wire_run_started(started_id),
            }
        )

    async with anyio.create_task_group() as group:
        group.start_soon(run_overload)
        group.start_soon(drive_overload)

    assert {o.kind for o in outcomes2} == {"started", "unsent"}
    unsent2 = [o for o in outcomes2 if o.kind == "unsent"]
    assert len(unsent2) == 1
    assert unsent2[0].reason == UnsentReason.overloaded()
    assert [f.get("method") for f in peer2.written].count("run.start") == 1
    await peer2.aclose()
    with contextlib.suppress(Exception):
        await conn2.close()


def test_sync_run_selection_parity() -> None:
    """Sync RunSelection drives real `Connection`, returns `Run`, checks review."""
    peer = _SyncScriptedPeer()
    with _open_sync_connection(peer) as conn:
        selection = RunSelection()
        p0 = selection.add(SelectedRunSpec.run(label="a"))
        p1 = selection.add(SelectedRunSpec.recipe_run("sync-rec", detached=True))
        stale = selection.review()
        selection.set_session_name(p0, "sess-sync")

        with pytest.raises(ProgramError) as exc_info:
            selection.start(stale, conn)
        assert exc_info.value.code == "invalid_params"
        assert peer.written_methods() == ["hello"]

        review = selection.review()
        expected_ids = {entry.run_id for entry in review.planned}
        seen_ops: dict[str, dict[str, object]] = {}

        def drive_starts() -> None:
            for _ in range(2):
                req = peer.next_frame()
                method = str(req["method"])
                params = cast("dict[str, object]", req["params"])
                seen_ops[method] = params
                run_id = str(params["run_id"])
                assert run_id in expected_ids
                peer.reply(
                    {
                        "jsonrpc": "2.0",
                        "id": req["id"],
                        "result": _wire_run_started(run_id),
                    }
                )

        with _drive_in_thread(peer, drive_starts):
            outcomes = selection.start(
                review,
                conn,
                StartSelectionOptions(max_concurrency=2),
            )

        assert [(o.position, o.kind) for o in outcomes] == [
            (p0, "started"),
            (p1, "started"),
        ]
        assert isinstance(outcomes[0].run, Run)
        assert isinstance(outcomes[1].run, Run)
        assert outcomes[0].run.id == review.planned[0].run_id
        assert outcomes[1].run.id == review.planned[1].run_id
        assert seen_ops["recipe.start"]["detached"] is True
        outcomes[0].run.close()
        outcomes[1].run.close()


@pytest.mark.anyio
async def test_async_run_selection_4870_queued_cancel_preserves_started() -> None:
    """#4870: SelectionCancel unqueues queued starts (0 wire sends) & keeps started."""
    peer = _ScriptedPeer()
    conn = await _open_client(peer, max_calls_in_flight=1)
    adapter = _FakeAsyncConnection(conn)

    sel = AsyncRunSelection()
    sel.add(SelectedRunSpec.run(label="already-started"))
    sel.add(SelectedRunSpec.run(label="in-flight"))
    sel.add(SelectedRunSpec.run(label="queued-behind-cap"))
    review = sel.review()
    cancel = SelectionCancel()
    outcomes: list[StartRunOutcome[AsyncRun]] = []

    async def run_start() -> None:
        outcomes.extend(
            await sel.start(
                review,
                adapter,  # type: ignore[arg-type]
                StartSelectionOptions(max_concurrency=2, cancel=cancel),
            )
        )

    async def drive() -> None:
        # First start completes so we prove its outcome is preserved.
        first = await peer.next_frame()
        assert first["method"] == "run.start"
        first_id = str(cast("dict[str, object]", first["params"])["run_id"])
        peer.reply(
            {
                "jsonrpc": "2.0",
                "id": first["id"],
                "result": _wire_run_started(first_id),
            }
        )
        # Second start takes the single in-flight slot; third is queued in #4870.
        second = await peer.next_frame()
        assert second["method"] == "run.start"
        # Yield a few turns so the third entry enters Channel._wait_queued().
        for _ in range(10):
            await anyio.lowlevel.checkpoint()
        cancel.cancel()

    async with anyio.create_task_group() as group:
        group.start_soon(run_start)
        group.start_soon(drive)

    assert len(outcomes) == 3
    by_kind = {o.kind: [x for x in outcomes if x.kind == o.kind] for o in outcomes}
    assert len(by_kind.get("started", [])) == 1
    assert len(by_kind.get("uncertain", [])) == 1
    assert len(by_kind.get("unsent", [])) == 1
    assert by_kind["unsent"][0].reason == UnsentReason.cancelled()
    assert isinstance(by_kind["uncertain"][0].error, CallCancelledError)
    # Only 2 run.start frames were ever written to the wire; queued 3rd was unqueued.
    assert [f.get("method") for f in peer.written].count("run.start") == 2

    await peer.aclose()
    with contextlib.suppress(Exception):
        await conn.close()


@pytest.mark.anyio
async def test_async_stop_runs_mid_flight_cancel_aborts_and_leaves_rest_unsent() -> (
    None
):
    """SelectionCancel aborts in-flight run.stop (uncertain) & leaves rest unsent."""
    peer = _ScriptedPeer()
    conn = await _open_client(peer)
    adapter = _FakeAsyncConnection(conn)
    cancel = SelectionCancel()
    outcomes: list[StopRunOutcome] = []

    async def run_stop() -> None:
        outcomes.extend(
            await async_stop_runs(
                adapter,  # type: ignore[arg-type]
                [
                    StopRunTarget(run_id="r-done"),
                    StopRunTarget(run_id="r-inflight"),
                    StopRunTarget(run_id="r-remaining"),
                ],
                cancel=cancel,
            )
        )

    async def drive() -> None:
        stop1 = await peer.next_frame()
        assert stop1["method"] == "run.stop"
        peer.reply(
            {
                "jsonrpc": "2.0",
                "id": stop1["id"],
                "result": _wire_report("r-done", "stopped"),
            }
        )
        stop2 = await peer.next_frame()
        assert stop2["method"] == "run.stop"
        # Cancel while stop2 is in flight with no reply from engine.
        cancel.cancel()

    async with anyio.create_task_group() as group:
        group.start_soon(run_stop)
        group.start_soon(drive)

    assert [(o.run_id, o.kind) for o in outcomes] == [
        ("r-done", "stopped"),
        ("r-inflight", "uncertain"),
        ("r-remaining", "unsent"),
    ]
    assert isinstance(outcomes[1].error, CallCancelledError)
    assert [f.get("method") for f in peer.written].count("run.stop") == 2

    await peer.aclose()
    with contextlib.suppress(Exception):
        await conn.close()


def test_sync_inspect_runs_cross_thread_cancel_aborts_list_and_report() -> None:
    """Cross-thread SelectionCancel aborts in-flight run.list and run.report."""
    # 1. Cancel while `run.list` is in flight.
    peer1 = _SyncScriptedPeer()
    with _open_sync_connection(peer1) as conn1:
        cancel1 = SelectionCancel()

        def drive_list_cancel() -> None:
            req = peer1.next_frame()
            assert req["method"] == "run.list"
            cancel1.cancel()
            cancel_frame = peer1.next_frame()
            assert cancel_frame["method"] == "$/cancel"

        with _drive_in_thread(peer1, drive_list_cancel):
            outcomes1 = inspect_runs(conn1, ["r-1", "r-2"], cancel=cancel1)

        assert [(o.run_id, o.kind) for o in outcomes1] == [
            ("r-1", "cancelled"),
            ("r-2", "cancelled"),
        ]
        assert isinstance(outcomes1[0].error, CallCancelledError)
        assert isinstance(outcomes1[1].error, CallCancelledError)

    # 2. Cancel while batch 2 of `run.list` is in flight; batch 1 outcomes stay intact.
    peer2 = _SyncScriptedPeer()
    with _open_sync_connection(peer2) as conn2:
        cancel2 = SelectionCancel()
        ids = [f"r-{index:03d}" for index in range(260)]

        def drive_report_cancel() -> None:
            req1 = peer2.next_frame()
            assert req1["method"] == "run.list"
            params1 = cast("dict[str, object]", req1["params"])
            assert params1["include_report"] is True
            batch1 = cast("list[str]", params1["run_ids"])
            assert len(batch1) == 256
            peer2.reply(
                {
                    "jsonrpc": "2.0",
                    "id": req1["id"],
                    "result": {
                        "runs": [_wire_row(rid) for rid in batch1],
                        "reports": {
                            rid: {
                                "status": "available",
                                "report": _wire_report(rid, "finished"),
                            }
                            for rid in batch1
                        },
                    },
                }
            )
            req2 = peer2.next_frame()
            assert req2["method"] == "run.list"
            params2 = cast("dict[str, object]", req2["params"])
            assert params2["include_report"] is True
            assert len(cast("list[str]", params2["run_ids"])) == 4
            cancel2.cancel()
            cancel_frame = peer2.next_frame()
            assert cancel_frame["method"] == "$/cancel"

        with _drive_in_thread(peer2, drive_report_cancel):
            outcomes2 = inspect_runs(conn2, ids, include_report=True, cancel=cancel2)

        assert len(outcomes2) == 260
        assert outcomes2[0].kind == "inspected"
        assert outcomes2[0].report is not None
        assert outcomes2[255].kind == "inspected"
        assert outcomes2[255].report is not None
        assert [(o.run_id, o.kind) for o in outcomes2[256:]] == [
            (f"r-{index:03d}", "cancelled") for index in range(256, 260)
        ]
        assert all(isinstance(o.error, CallCancelledError) for o in outcomes2[256:])
        assert peer2.written_methods().count("run.list") == 2
        assert peer2.written_methods().count("run.report") == 0


def test_sync_stop_runs_cross_thread_cancel_aborts_in_flight() -> None:
    """Cross-thread SelectionCancel aborts in-flight run.stop & leaves rest unsent."""
    peer = _SyncScriptedPeer()
    with _open_sync_connection(peer) as conn:
        cancel = SelectionCancel()

        def drive_stop() -> None:
            stop1 = peer.next_frame()
            assert stop1["method"] == "run.stop"
            peer.reply(
                {
                    "jsonrpc": "2.0",
                    "id": stop1["id"],
                    "result": _wire_report("r-done", "stopped"),
                }
            )
            stop2 = peer.next_frame()
            assert stop2["method"] == "run.stop"
            cancel.cancel()
            cancel_frame = peer.next_frame()
            assert cancel_frame["method"] == "$/cancel"

        with _drive_in_thread(peer, drive_stop):
            outcomes = stop_runs(
                conn,
                [
                    StopRunTarget(run_id="r-done"),
                    StopRunTarget(run_id="r-inflight"),
                    StopRunTarget(run_id="r-remaining"),
                ],
                cancel=cancel,
            )

        assert [(o.run_id, o.kind) for o in outcomes] == [
            ("r-done", "stopped"),
            ("r-inflight", "uncertain"),
            ("r-remaining", "unsent"),
        ]
        assert isinstance(outcomes[1].error, CallCancelledError)
        assert peer.written_methods().count("run.stop") == 2


def test_sync_run_selection_cross_thread_cancel_queued_and_in_flight() -> None:
    """Sync RunSelection cancels queued and in-flight starts via SelectionCancel."""
    # 1. Queued behind `max_calls_in_flight=1` with `max_concurrency=2`.
    peer1 = _SyncScriptedPeer(max_calls_in_flight=1)
    with _open_sync_connection(peer1) as conn1:
        sel1 = RunSelection()
        sel1.add(SelectedRunSpec.run(label="already-started"))
        sel1.add(SelectedRunSpec.run(label="in-flight"))
        sel1.add(SelectedRunSpec.run(label="queued-behind-cap"))
        review1 = sel1.review()
        cancel1 = SelectionCancel()

        def drive_cap_cancel() -> None:
            first = peer1.next_frame()
            assert first["method"] == "run.start"
            first_id = str(cast("dict[str, object]", first["params"])["run_id"])
            peer1.reply(
                {
                    "jsonrpc": "2.0",
                    "id": first["id"],
                    "result": _wire_run_started(first_id),
                }
            )
            second = peer1.next_frame()
            assert second["method"] == "run.start"
            peer1.settle_loop(10)
            cancel1.cancel()
            cancel_frame = peer1.next_frame()
            assert cancel_frame["method"] == "$/cancel"
            peer1.reply(
                {
                    "jsonrpc": "2.0",
                    "id": second["id"],
                    "error": {
                        "code": -32000,
                        "message": "cancelled",
                        "data": {
                            "code": "call_cancelled",
                            "group": "cancelled",
                            "retryable": False,
                            "by": "client",
                        },
                    },
                }
            )

        with _drive_in_thread(peer1, drive_cap_cancel):
            outcomes1 = sel1.start(
                review1,
                conn1,
                StartSelectionOptions(max_concurrency=2, cancel=cancel1),
            )

        assert len(outcomes1) == 3
        started1 = [o for o in outcomes1 if o.kind == "started"]
        uncertain1 = [o for o in outcomes1 if o.kind == "uncertain"]
        unsent1 = [o for o in outcomes1 if o.kind == "unsent"]
        assert len(started1) == 1
        assert isinstance(started1[0].run, Run)
        assert len(uncertain1) == 1
        assert isinstance(uncertain1[0].error, CallCancelledError)
        assert len(unsent1) == 1
        assert unsent1[0].reason == UnsentReason.cancelled()
        assert peer1.written_methods().count("run.start") == 2

    # 2. Queued behind `max_concurrency=2` with 3 entries.
    peer2 = _SyncScriptedPeer()
    with _open_sync_connection(peer2) as conn2:
        sel2 = RunSelection()
        sel2.add(SelectedRunSpec.run(label="slot-1"))
        sel2.add(SelectedRunSpec.run(label="slot-2"))
        sel2.add(SelectedRunSpec.run(label="waiting-slot"))
        review2 = sel2.review()
        cancel2 = SelectionCancel()

        def drive_concurrency_cancel() -> None:
            req1 = peer2.next_frame()
            req2 = peer2.next_frame()
            assert req1["method"] == "run.start"
            assert req2["method"] == "run.start"
            peer2.settle_loop(10)
            cancel2.cancel()

        with _drive_in_thread(peer2, drive_concurrency_cancel):
            outcomes2 = sel2.start(
                review2,
                conn2,
                StartSelectionOptions(max_concurrency=2, cancel=cancel2),
            )

        assert [o.kind for o in outcomes2] == ["uncertain", "uncertain", "unsent"]
        assert isinstance(outcomes2[0].error, CallCancelledError)
        assert isinstance(outcomes2[1].error, CallCancelledError)
        assert outcomes2[2].reason == UnsentReason.cancelled()
        assert peer2.written_methods().count("run.start") == 2


def test_sync_run_selection_authorize_calls_connection_and_cancels_cleanly() -> None:
    """Sync authorize runs off PrivateLoop so sync Connection calls never deadlock."""
    peer = _SyncScriptedPeer()
    with _open_sync_connection(peer) as conn:
        sel = RunSelection()
        p0 = sel.add(SelectedRunSpec.run(label="allowed"))
        p1 = sel.add(SelectedRunSpec.run(label="denied"))
        review = sel.review()

        def drive_auth_roundtrip() -> None:
            explain1 = peer.next_frame()
            assert explain1["method"] == "config.explain"
            peer.reply(
                {"jsonrpc": "2.0", "id": explain1["id"], "result": {"allow": True}}
            )
            start0 = peer.next_frame()
            assert start0["method"] == "run.start"
            id0 = str(cast("dict[str, object]", start0["params"])["run_id"])
            peer.reply(
                {
                    "jsonrpc": "2.0",
                    "id": start0["id"],
                    "result": _wire_run_started(id0),
                }
            )
            explain2 = peer.next_frame()
            assert explain2["method"] == "config.explain"
            peer.reply(
                {"jsonrpc": "2.0", "id": explain2["id"], "result": {"allow": False}}
            )

        def authorize_with_connection(entry: PlannedRun) -> DispatchDecision:
            raw = cast(
                "dict[str, object]",
                conn.call("config.explain", {"run_id": entry.run_id}),
            )
            if raw.get("allow") is True:
                return DispatchDecision.allow()
            return DispatchDecision.permission_revoked("denied by engine check")

        with _drive_in_thread(peer, drive_auth_roundtrip):
            outcomes = sel.start(
                review,
                conn,
                StartSelectionOptions(
                    max_concurrency=1,
                    authorize=authorize_with_connection,
                ),
            )

        assert [(o.position, o.kind) for o in outcomes] == [
            (p0, "started"),
            (p1, "unsent"),
        ]
        assert outcomes[1].reason == UnsentReason.permission_revoked(
            "denied by engine check"
        )
        assert peer.written_methods().count("run.start") == 1

        # Blocked sync `authorize` aborts promptly when `SelectionCancel` fires.
        entered_auth = threading.Event()
        release_auth = threading.Event()
        cancel = SelectionCancel()

        def blocking_authorize(entry: PlannedRun) -> DispatchDecision:
            del entry
            entered_auth.set()
            release_auth.wait(timeout=5.0)
            return DispatchDecision.allow()

        def drive_cancel_during_auth() -> None:
            assert entered_auth.wait(timeout=5.0)
            cancel.cancel()

        sel_block = RunSelection()
        sel_block.add(SelectedRunSpec.run(label="blocked-auth"))
        review_block = sel_block.review()
        try:
            with _drive_in_thread(peer, drive_cancel_during_auth):
                blocked_outcomes = sel_block.start(
                    review_block,
                    conn,
                    StartSelectionOptions(
                        max_concurrency=1,
                        cancel=cancel,
                        authorize=blocking_authorize,
                    ),
                )
        finally:
            release_auth.set()

        assert [o.kind for o in blocked_outcomes] == ["unsent"]
        assert blocked_outcomes[0].reason == UnsentReason.cancelled()


@pytest.mark.parametrize("max_concurrency", [1, 2], ids=["sequential", "concurrent"])
def test_sync_run_selection_rejects_async_and_awaitable_authorize_cleanly(
    max_concurrency: int,
) -> None:
    """Async or awaitable authorize raises invalid_params with zero leaked warnings."""
    peer = _SyncScriptedPeer()
    with _open_sync_connection(peer) as conn:
        sel = RunSelection()
        sel.add(SelectedRunSpec.run(label="a"))
        sel.add(SelectedRunSpec.run(label="b"))
        review = sel.review()

        async def async_auth(entry: PlannedRun) -> DispatchDecision:
            del entry
            return DispatchDecision.allow()

        with warnings.catch_warnings(record=True) as caught:
            warnings.simplefilter("always")
            with pytest.raises(ProgramError) as exc1:
                sel.start(
                    review,
                    conn,
                    StartSelectionOptions(
                        max_concurrency=max_concurrency,
                        authorize=async_auth,
                    ),
                )
            with pytest.raises(ProgramError) as exc2:
                sel.start(
                    review,
                    conn,
                    StartSelectionOptions(
                        max_concurrency=max_concurrency,
                        authorize=lambda entry: async_auth(entry),
                    ),
                )
            gc.collect()

        assert exc1.value.code == "invalid_params"
        assert exc2.value.code == "invalid_params"
        runtime_warnings = [
            w
            for w in caught
            if issubclass(w.category, RuntimeWarning)
            and "was never awaited" in str(w.message)
        ]
        assert runtime_warnings == []
        assert peer.written_methods() == ["hello"]


def test_sync_selection_closed_connection_and_stateful_cancelled_parity() -> None:
    """Closed sync Connection translates LoopStopped; stateful cancelled runs once."""
    peer = _SyncScriptedPeer()
    conn = _open_sync_connection(peer)

    # Stateful `cancelled` callable must not be double-invoked before entering loop.
    calls = 0

    def cancel_on_second_call() -> bool:
        nonlocal calls
        calls += 1
        return calls >= 2

    two_batch_ids = [f"r-{index:03d}" for index in range(257)]

    def drive_single_list() -> None:
        req = peer.next_frame()
        assert req["method"] == "run.list"
        assert (
            len(cast("list[str]", cast("dict[str, object]", req["params"])["run_ids"]))
            == 256
        )
        peer.reply({"jsonrpc": "2.0", "id": req["id"], "result": {"runs": []}})

    with _drive_in_thread(peer, drive_single_list):
        listed = inspect_runs(conn, two_batch_ids, cancelled=cancel_on_second_call)
    assert len(listed) == 257
    assert all(o.kind == "not_found" for o in listed[:256])
    assert listed[256].kind == "cancelled"
    assert listed[256].error is None
    assert calls == 2  # Once before batch 1, once before batch 2.
    assert peer.written_methods().count("run.list") == 1

    conn.close()

    # Empty input stays silent even on closed Connection.
    assert inspect_runs(conn, []) == []
    assert stop_runs(conn, []) == []
    empty = RunSelection()
    assert empty.start(empty.review(), conn) == []

    # Pre-cancelled `SelectionCancel` short-circuits without ClosedError.
    pre_cancel = SelectionCancel()
    pre_cancel.cancel()
    cancelled_inspect = inspect_runs(conn, ["r-1"], cancel=pre_cancel)
    assert [(o.run_id, o.kind, o.error) for o in cancelled_inspect] == [
        ("r-1", "cancelled", None)
    ]
    cancelled_stop = stop_runs(conn, ["r-1"], cancel=pre_cancel)
    assert [(o.run_id, o.kind) for o in cancelled_stop] == [("r-1", "unsent")]

    sel = RunSelection()
    sel.add(SelectedRunSpec.run(label="closed"))
    review = sel.review()
    cancelled_start = sel.start(review, conn, StartSelectionOptions(cancel=pre_cancel))
    assert [o.kind for o in cancelled_start] == ["unsent"]
    assert cancelled_start[0].reason == UnsentReason.cancelled()
    assert cancelled_start[0].error is None

    # Plain-callable `cancelled` honors cancellation on LoopStopped with error=None.
    callable_inspect = inspect_runs(conn, ["r-1"], cancelled=lambda: True)
    assert [(o.run_id, o.kind, o.error) for o in callable_inspect] == [
        ("r-1", "cancelled", None)
    ]
    callable_stop = stop_runs(conn, ["r-1"], cancelled=lambda: True)
    assert [(o.run_id, o.kind, o.error) for o in callable_stop] == [
        ("r-1", "unsent", None)
    ]
    callable_start = sel.start(
        review, conn, StartSelectionOptions(cancelled=lambda: True)
    )
    assert [o.kind for o in callable_start] == ["unsent"]
    assert callable_start[0].reason == UnsentReason.cancelled()
    assert callable_start[0].error is None

    # Uncancelled calls on closed Connection translate LoopStopped consistently.
    closed_inspect = inspect_runs(conn, ["r-1", "r-2"])
    assert [o.kind for o in closed_inspect] == ["failed", "failed"]
    assert isinstance(closed_inspect[0].error, ClosedError)
    assert closed_inspect[0].error.operation == "run.list"

    with pytest.raises(ClosedError) as stop_exc:
        stop_runs(conn, ["r-1"])
    assert stop_exc.value.operation == "open_run"

    closed_starts = sel.start(review, conn)
    assert [o.kind for o in closed_starts] == ["unsent"]
    assert closed_starts[0].reason is None
    assert isinstance(closed_starts[0].error, ClosedError)
    assert closed_starts[0].error.operation == "run.start"
    assert "run.start" not in peer.written_methods()


def _build_batched_inspect_fixture() -> list[str]:
    ids = ["r-corrupt", "r-denied-report", "r-running", "r-missing", "r-absent"]
    ids.extend(f"r-{index:03d}" for index in range(255))
    # 260 unique IDs -> 2 batches (256 + 4), plus 3 tail duplicates -> 263 entries.
    ids.extend(["r-000", "r-corrupt", "r-254"])
    return ids


def _build_batch1_reply(batch_ids: list[str]) -> dict[str, object]:
    reports: dict[str, object] = {}
    runs: list[dict[str, object]] = []
    for run_id in batch_ids:
        if run_id == "r-absent":
            continue
        if run_id == "r-corrupt":
            reports[run_id] = {
                "status": "unavailable",
                "error": {
                    "code": -32007,
                    "message": "corrupt run report",
                    "data": {"code": "run_state_corrupt", "retryable": False},
                },
            }
            runs.append(_wire_row(run_id))
        elif run_id == "r-denied-report":
            reports[run_id] = {
                "status": "unavailable",
                "error": {
                    "code": -32002,
                    "message": "report denied",
                    "data": {"code": "token_not_authorized", "retryable": False},
                },
            }
            runs.append(_wire_row(run_id))
        elif run_id == "r-running":
            runs.append(_wire_row(run_id, lifecycle="running"))
        elif run_id == "r-missing":
            runs.append(_wire_row(run_id, presence="missing"))
        else:
            reports[run_id] = {
                "status": "available",
                "report": _wire_report(run_id, "finished"),
            }
            runs.append(_wire_row(run_id))
    return {"runs": runs, "reports": reports}


@pytest.mark.anyio
async def test_async_inspect_runs_batches_256_dedup_reports_and_cancel() -> None:
    """Batches >256 deduplicated IDs inline with zero run.report (asyncio + Trio)."""
    peer = _ScriptedPeer()
    conn = await _open_client(peer)
    adapter = _FakeAsyncConnection(conn)

    input_ids = _build_batched_inspect_fixture()
    assert len(input_ids) == 263

    outcomes: list[InspectRunOutcome] = []

    async def drive_full() -> None:
        req1 = await peer.next_frame()
        assert req1["method"] == "run.list"
        params1 = cast("dict[str, object]", req1["params"])
        assert params1["include_report"] is True
        batch1 = cast("list[str]", params1["run_ids"])
        assert len(batch1) == 256
        peer.reply(
            {
                "jsonrpc": "2.0",
                "id": req1["id"],
                "result": _build_batch1_reply(batch1),
            }
        )

        req2 = await peer.next_frame()
        assert req2["method"] == "run.list"
        params2 = cast("dict[str, object]", req2["params"])
        assert params2["include_report"] is True
        batch2 = cast("list[str]", params2["run_ids"])
        assert len(batch2) == 4
        peer.reply(
            {
                "jsonrpc": "2.0",
                "id": req2["id"],
                "result": {
                    "runs": [_wire_row(rid) for rid in batch2],
                    "reports": {
                        rid: {
                            "status": "available",
                            "report": _wire_report(rid, "finished"),
                        }
                        for rid in batch2
                    },
                },
            }
        )

    async def run_full() -> None:
        outcomes.extend(
            await async_inspect_runs(
                adapter,  # type: ignore[arg-type]
                input_ids,
                include_report=True,
            )
        )

    async with anyio.create_task_group() as group:
        group.start_soon(drive_full)
        group.start_soon(run_full)

    assert len(outcomes) == 263
    assert outcomes[0].kind == "inspected"
    assert outcomes[0].run_id == "r-corrupt"
    assert outcomes[0].report is None
    assert outcomes[0].error is not None
    assert getattr(outcomes[0].error, "code", None) == "run_state_corrupt"
    assert is_engine_reply_error(outcomes[0].error)

    assert outcomes[1].kind == "denied"
    assert outcomes[1].run_id == "r-denied-report"
    assert outcomes[1].error is not None
    assert getattr(outcomes[1].error, "code", None) == "token_not_authorized"

    assert outcomes[2].kind == "inspected"
    assert outcomes[2].run_id == "r-running"
    assert outcomes[2].row is not None
    assert outcomes[2].row.lifecycle == "running"
    assert outcomes[2].report is None
    assert outcomes[2].error is None

    assert outcomes[3].kind == "inspected"
    assert outcomes[3].run_id == "r-missing"
    assert outcomes[3].row is not None
    assert outcomes[3].row.presence == "missing"
    assert outcomes[3].report is None

    assert outcomes[4].kind == "not_found"
    assert outcomes[4].run_id == "r-absent"

    assert outcomes[5].kind == "inspected"
    assert outcomes[5].run_id == "r-000"
    assert outcomes[5].report is not None
    assert outcomes[5].report.run_id.root == "r-000"

    # Tail duplicates preserve caller order and resolved outcomes across batches.
    assert outcomes[260].kind == "inspected"
    assert outcomes[260].run_id == "r-000"
    assert outcomes[260].report is not None
    assert outcomes[261].kind == "inspected"
    assert outcomes[261].run_id == "r-corrupt"
    assert getattr(outcomes[261].error, "code", None) == "run_state_corrupt"
    assert outcomes[262].kind == "inspected"
    assert outcomes[262].run_id == "r-254"
    assert outcomes[262].report is not None
    assert outcomes[262].report.run_id.root == "r-254"

    assert [f.get("method") for f in peer.written].count("run.report") == 0
    assert [f.get("method") for f in peer.written].count("run.list") == 2

    # Between-batch cancellation: batch 1 outcomes survive, batch 2 is never sent.
    cancel_between = SelectionCancel()

    class _CancelAfterFirstBatch(_FakeAsyncConnection):
        async def call(
            self,
            operation: str,
            params: Mapping[str, object] | None = None,
        ) -> object:
            result = await super().call(operation, params)
            cancel_between.cancel()
            return result

    between_outcomes: list[InspectRunOutcome] = []

    async def drive_between() -> None:
        req = await peer.next_frame()
        assert req["method"] == "run.list"
        batch1 = cast("list[str]", cast("dict[str, object]", req["params"])["run_ids"])
        peer.reply(
            {
                "jsonrpc": "2.0",
                "id": req["id"],
                "result": _build_batch1_reply(batch1),
            }
        )

    async def run_between() -> None:
        between_outcomes.extend(
            await async_inspect_runs(
                _CancelAfterFirstBatch(conn),  # type: ignore[arg-type]
                input_ids,
                include_report=True,
                cancel=cancel_between,
            )
        )

    async with anyio.create_task_group() as group:
        group.start_soon(drive_between)
        group.start_soon(run_between)

    assert len(between_outcomes) == 263
    assert between_outcomes[5].kind == "inspected"
    assert between_outcomes[260].kind == "inspected"
    assert between_outcomes[261].kind == "inspected"
    assert all(
        o.kind == "cancelled" and o.error is None for o in between_outcomes[256:260]
    )
    assert between_outcomes[262].kind == "cancelled"
    assert between_outcomes[262].error is None
    assert [f.get("method") for f in peer.written].count("run.list") == 3
    assert [f.get("method") for f in peer.written].count("run.report") == 0

    await peer.aclose()
    await conn.close()


def test_sync_inspect_runs_batches_256_dedup_reports_and_cancel() -> None:
    """Sync inspect_runs batches >256 deduplicated IDs inline with zero run.report."""
    peer = _SyncScriptedPeer()
    input_ids = _build_batched_inspect_fixture()

    with _open_sync_connection(peer) as conn:

        def drive_full() -> None:
            req1 = peer.next_frame()
            assert req1["method"] == "run.list"
            params1 = cast("dict[str, object]", req1["params"])
            assert params1["include_report"] is True
            batch1 = cast("list[str]", params1["run_ids"])
            assert len(batch1) == 256
            peer.reply(
                {
                    "jsonrpc": "2.0",
                    "id": req1["id"],
                    "result": _build_batch1_reply(batch1),
                }
            )
            req2 = peer.next_frame()
            assert req2["method"] == "run.list"
            params2 = cast("dict[str, object]", req2["params"])
            assert params2["include_report"] is True
            batch2 = cast("list[str]", params2["run_ids"])
            assert len(batch2) == 4
            peer.reply(
                {
                    "jsonrpc": "2.0",
                    "id": req2["id"],
                    "result": {
                        "runs": [_wire_row(rid) for rid in batch2],
                        "reports": {
                            rid: {
                                "status": "available",
                                "report": _wire_report(rid, "finished"),
                            }
                            for rid in batch2
                        },
                    },
                }
            )

        with _drive_in_thread(peer, drive_full):
            outcomes = inspect_runs(conn, input_ids, include_report=True)

        assert len(outcomes) == 263
        assert outcomes[0].kind == "inspected"
        assert getattr(outcomes[0].error, "code", None) == "run_state_corrupt"
        assert outcomes[1].kind == "denied"
        assert outcomes[4].kind == "not_found"
        assert outcomes[260].kind == "inspected"
        assert outcomes[260].report is not None
        assert outcomes[262].kind == "inspected"
        assert outcomes[262].report is not None
        assert peer.written_methods().count("run.list") == 2
        assert peer.written_methods().count("run.report") == 0


def test_classify_start_error_uses_local_validation_origin_marker() -> None:
    """Origin marker classifies local validation cleanly with zero public surface."""
    # Zero public ADR 0079 surface additions on goodfetch_error.__all__.
    assert "mark_local_validation" not in GOODFETCH_ERROR_EXPORTS
    assert "is_local_validation_error" not in GOODFETCH_ERROR_EXPORTS

    local_marked = mark_local_validation(
        SettingInvalidError("bad timeout", details={"key": "timeout"})
    )
    assert "local_validation" not in local_marked.__dict__
    assert is_local_validation_error(local_marked) is True

    # Preserved across `in_call` copies.
    copied = in_call(local_marked, "run.start")
    assert copied is not local_marked
    assert is_local_validation_error(copied) is True
    assert classify_start_error(copied, dispatched=False, cancelled=False) == (
        "unsent",
        UnsentReason.invalid_input(),
    )

    # Real Collie pre-send validation sites carry the marker.
    with pytest.raises(SettingInvalidError) as timeout_exc:
        timeout_of(timedelta(0), "timeout.navigation")
    assert is_local_validation_error(timeout_exc.value) is True
    assert classify_start_error(
        timeout_exc.value, dispatched=False, cancelled=False
    ) == ("unsent", UnsentReason.invalid_input())

    sel_err = invalid_selection_params("selection.start", "bad", "fix")
    assert is_local_validation_error(sel_err) is True
    assert classify_start_error(sel_err, dispatched=False, cancelled=False) == (
        "unsent",
        UnsentReason.invalid_input(),
    )

    with pytest.raises(ProgramError) as raw_exc:
        raw_params("run.list", {"_meta": {}}, not_given)
    assert is_local_validation_error(raw_exc.value) is True

    # Unmarked local error (even with validation-like code) is NOT invalid_input.
    unmarked = ValueInvalidError("runtime stored value mismatch", details={"key": "k"})
    assert is_local_validation_error(unmarked) is False
    assert classify_start_error(unmarked, dispatched=False, cancelled=False) == (
        "uncertain",
        None,
    )

    # Engine reply error preserves engine-reply marker across `in_call` -> refused.
    from_engine = error_of_reply(
        {
            "code": -32001,
            "message": "engine refused setting",
            "data": {"code": "setting_invalid", "retryable": False},
        },
        ERROR_CLASSES,
    )
    assert is_local_validation_error(from_engine) is False
    assert is_engine_reply_error(from_engine) is True
    engine_copied = in_call(from_engine, "run.start")
    assert is_engine_reply_error(engine_copied) is True
    assert is_local_validation_error(engine_copied) is False
    assert classify_start_error(engine_copied, dispatched=True, cancelled=False) == (
        "refused",
        None,
    )

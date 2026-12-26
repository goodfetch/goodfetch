"""Multi-Run inspection, stopping, and Needs you ordering (#4833)."""

from __future__ import annotations

import contextlib
import json
import math
import re
from datetime import timedelta
from typing import TYPE_CHECKING, cast

import anyio
import anyio.lowlevel
import pytest
from anyio.abc import ByteStream
from goodfetch_collie_client._relink import ChannelRelinking
from goodfetch_collie_client._rpc import (
    Channel,
    ChannelBounds,
    ServedRequest,
    TransportEnd,
    reply_of_error,
)
from goodfetch_collie_client.connection import ClientConnection
from goodfetch_collie_client.generated.errors import (
    ERROR_CLASSES,
    CallCancelledError,
    ConnectionLostError,
    ConnectionOverloadedError,
    ProgramError,
    RunStateUnavailableError,
    TokenNotAuthorizedError,
)
from goodfetch_collie_client.generated.models import NeedsYouItem, RunId, RunReport
from goodfetch_collie_client.generated.operations import OPERATION_CLASSES
from goodfetch_collie_client.handlerless import PlanReplayTarget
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
    inspect_runs,
    new_planned_run_id,
    sort_needs_you_items,
    stop_runs,
)

if TYPE_CHECKING:
    from collections.abc import Mapping

    from goodfetch_collie_client.goodfetch_error import GoodfetchError
    from goodfetch_collie_client.run import AsyncRun
    from goodfetch_collie_client.selection import (
        InspectRunOutcome,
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


@pytest.mark.anyio
async def test_report_denial_after_listing() -> None:
    """Only lost authorization hides a listed row when its report fails."""
    peer = _ScriptedPeer()
    conn = await _open_client(peer)
    failures = {
        "revoked": TokenNotAuthorizedError("permission lost after listing"),
        "offline": RunStateUnavailableError("report unavailable"),
    }

    async def drive() -> None:
        request = await peer.next_frame()
        assert request["method"] == "run.list"
        rows: list[dict[str, object]] = [
            {
                "run_id": run_id,
                "location": f"runs/{run_id}",
                "kind": "collie",
                "needs": "collie",
                "tags": [],
                "lifecycle": "finished",
                "started_at": "2026-12-01T09:00:00Z",
                "presence": "present",
                "replayed": False,
            }
            for run_id in failures
        ]
        peer.reply({"jsonrpc": "2.0", "id": request["id"], "result": {"runs": rows}})
        for run_id, failure in failures.items():
            request = await peer.next_frame()
            assert request["method"] == "run.report"
            assert request["params"] == {"run_id": run_id}
            peer.reply(
                {
                    "jsonrpc": "2.0",
                    "id": request["id"],
                    "error": reply_of_error(failure),
                }
            )

    try:
        async with anyio.create_task_group() as group:
            group.start_soon(drive)
            denied, unavailable = await async_inspect_runs(
                _FakeAsyncConnection(conn),  # type: ignore[arg-type]
                list(failures),
                include_report=True,
            )
            assert denied.kind == "denied"
            assert denied.row is None and denied.report is None
            assert isinstance(denied.error, TokenNotAuthorizedError)
            assert unavailable.kind == "inspected"
            assert unavailable.row is not None
            assert unavailable.row.run_id.root == "offline"
            assert isinstance(unavailable.error, RunStateUnavailableError)
    finally:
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
            empty_tags: list[str] = []
            return {
                "runs": [
                    {
                        "run_id": "r-1",
                        "location": "runs/r-1",
                        "kind": "collie",
                        "needs": "collie",
                        "tags": empty_tags,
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
    """Sync RunSelection reviews, checks revision freshness, and sets resend=False."""
    started_calls: list[dict[str, object]] = []

    class _SyncStartConn:
        def start(self, **kwargs: object) -> str:
            on_dispatch = kwargs.get("on_dispatch")
            assert kwargs.get("resend") is False
            if callable(on_dispatch):
                on_dispatch()
            started_calls.append({"op": "run.start", **kwargs})
            return f"run:{kwargs['run_id']}"

        def start_recipe(self, recipe: str, **kwargs: object) -> str:
            on_dispatch = kwargs.get("on_dispatch")
            assert kwargs.get("resend") is False
            assert kwargs.get("detached") is True
            if callable(on_dispatch):
                on_dispatch()
            started_calls.append({"op": "recipe.start", "recipe": recipe, **kwargs})
            return f"recipe:{kwargs['run_id']}"

    selection = RunSelection()
    p0 = selection.add(SelectedRunSpec.run(label="a"))
    p1 = selection.add(SelectedRunSpec.recipe_run("sync-rec", detached=True))
    stale = selection.review()
    selection.set_session_name(p0, "sess-sync")

    with pytest.raises(ProgramError) as exc_info:
        selection.start(stale, _SyncStartConn())  # type: ignore[arg-type]
    assert exc_info.value.code == "invalid_params"
    assert started_calls == []

    review = selection.review()
    outcomes = selection.start(
        review,
        _SyncStartConn(),  # type: ignore[arg-type]
        StartSelectionOptions(max_concurrency=2),
    )
    assert [(o.position, o.kind) for o in outcomes] == [
        (p0, "started"),
        (p1, "started"),
    ]
    assert len(started_calls) == 2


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

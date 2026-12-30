"""The Channel's queue of calls held back for a place (issue 3188).

The Collie tests play the queue through a Connection; this pins what no
Connection reaches while a call waits in the queue: the Connection's close
first sends `run.abort`, which waits behind it. A stream's `sent` is told
only of a call written, since a caller grants its credits on it.
"""

from __future__ import annotations

import json
import math
from typing import TYPE_CHECKING, cast

import anyio
import anyio.lowlevel
import pytest
from anyio.abc import ByteStream
from goodfetch_collie_client._interruption import Interruption
from goodfetch_collie_client._rpc import (
    CallDeadline,
    CallOutcome,
    Channel,
    ChannelBounds,
    ServedRequest,
    TransportEnd,
)
from goodfetch_collie_client.generated.errors import (
    CallCancelledError,
    ConnectionOverloadedError,
)
from goodfetch_collie_client.generated.models import SettingLimit, SettingsLayer

if TYPE_CHECKING:
    from collections.abc import Mapping

    from goodfetch_collie_client.goodfetch_error import GoodfetchError


class _SilentEngine(ByteStream):
    """An engine that reads every request and answers none."""

    def __init__(self) -> None:
        self.methods: list[object] = []
        """The method of each message read, in order."""
        self._replies, self._to_client = anyio.create_memory_object_stream[bytes](
            math.inf
        )

    async def receive(self, max_bytes: int = 65536) -> bytes:
        del max_bytes
        try:
            return await self._to_client.receive()
        except anyio.ClosedResourceError:
            raise anyio.EndOfStream from None

    async def send(self, item: bytes) -> None:
        await anyio.lowlevel.checkpoint()
        for line in item.decode().splitlines():
            message = cast("Mapping[str, object]", json.loads(line))
            self.methods.append(message.get("method"))

    async def send_eof(self) -> None:
        self._replies.close()

    async def aclose(self) -> None:
        self._replies.close()
        self._to_client.close()


class _Owner:
    async def ended(self, end: TransportEnd) -> GoodfetchError:
        del end
        return CallCancelledError("the engine's side ended")

    def notified(self, method: str, params: object) -> None:
        del method, params

    def serves(self, request: ServedRequest) -> bool:
        del request
        return False


@pytest.mark.anyio
async def test_tells_sent_nothing_of_a_queued_call_failed_before_its_turn() -> None:
    """Cancelled with every call while queued, it is never sent, nor `sent` told."""
    engine = _SilentEngine()
    channel = Channel(engine, _Owner(), {})
    channel.cap_calls_in_flight(1)
    told: list[int] = []
    failed: list[str] = []
    cancelled: list[int] = []

    async def making(method: str) -> None:
        try:
            await channel.stream(method, {}, lambda _m, _p: None, sent=told.append)
        except CallCancelledError:
            failed.append(method)

    async with anyio.create_task_group() as calls:
        calls.start_soon(making, "run.list")
        await anyio.wait_all_tasks_blocked()
        calls.start_soon(making, "config.explain")
        await anyio.wait_all_tasks_blocked()
        cancelled = channel.cancel_all(CallCancelledError("the Connection closed"))

    assert cancelled == [0]
    assert told == [0]
    assert engine.methods == ["run.list"]
    assert sorted(failed) == ["config.explain", "run.list"]


class _CancelEngine(ByteStream):
    """An engine that records `$/cancel` ids, can hold specific ones, and can reply."""

    def __init__(self, *, hold_cancels: set[int] | None = None) -> None:
        self.cancels: list[int] = []
        """Each `$/cancel` id read, in order."""
        self._held: dict[int, anyio.Event] = {
            call_id: anyio.Event() for call_id in (hold_cancels or set())
        }
        self._releases: dict[int, anyio.Event] = {
            call_id: anyio.Event() for call_id in (hold_cancels or set())
        }
        self._replies, self._to_client = anyio.create_memory_object_stream[bytes](
            math.inf
        )

    async def wait_cancel_held(self, call_id: int) -> None:
        await self._held[call_id].wait()

    def release_cancel(self, call_id: int) -> None:
        self._releases[call_id].set()

    async def reply(self, call_id: int, result: object) -> None:
        answer = {"jsonrpc": "2.0", "id": call_id, "result": result}
        await self._replies.send(json.dumps(answer).encode() + b"\n")

    async def receive(self, max_bytes: int = 65536) -> bytes:
        del max_bytes
        try:
            return await self._to_client.receive()
        except anyio.ClosedResourceError:
            raise anyio.EndOfStream from None

    async def send(self, item: bytes) -> None:
        await anyio.lowlevel.checkpoint()
        for line in item.decode().splitlines():
            message = cast("Mapping[str, object]", json.loads(line))
            if message.get("method") == "$/cancel":
                params = cast("Mapping[str, object]", message["params"])
                call_id = cast("int", params["id"])
                if call_id in self._held and not self._held[call_id].is_set():
                    self._held[call_id].set()
                    await self._releases[call_id].wait()
                self.cancels.append(call_id)

    async def send_eof(self) -> None:
        self._replies.close()

    async def aclose(self) -> None:
        self._replies.close()
        self._to_client.close()


async def _call_under(
    channel: Channel,
    method: str,
    interruption: Interruption,
    scope: anyio.CancelScope,
) -> None:
    interruption.govern()
    with scope:
        await channel.call(method, {})


@pytest.mark.anyio
async def test_concurrently_interrupted_and_cancelled_calls_send_each_cancel_once() -> (
    None
):
    """A peer re-queuing while a `$/cancel` write is held sends no duplicate."""
    engine = _CancelEngine(hold_cancels={0})
    channel = Channel(engine, _Owner(), {})
    first_interruption, second_interruption = Interruption(), Interruption()
    first_scope, second_scope = anyio.CancelScope(), anyio.CancelScope()

    try:
        async with anyio.create_task_group() as calls:
            calls.start_soon(
                _call_under, channel, "first.call", first_interruption, first_scope
            )
            await anyio.wait_all_tasks_blocked()
            calls.start_soon(
                _call_under, channel, "second.call", second_interruption, second_scope
            )
            await anyio.wait_all_tasks_blocked()

            first_interruption.interrupt()
            second_interruption.interrupt()

            first_scope.cancel()
            await engine.wait_cancel_held(0)
            second_scope.cancel()
            await anyio.wait_all_tasks_blocked()

            engine.release_cancel(0)

        assert engine.cancels == [0, 1]
    finally:
        await engine.aclose()


@pytest.mark.anyio
async def test_cancel_all_omits_already_sent_requeued_owed_cancel() -> None:
    """`cancel_all` does not re-emit a `$/cancel` whose write already started."""
    engine = _CancelEngine(hold_cancels={0, 1})
    channel = Channel(engine, _Owner(), {})
    first_interruption, second_interruption = Interruption(), Interruption()
    first_scope, second_scope = anyio.CancelScope(), anyio.CancelScope()
    cancelled: list[int] = []

    try:
        async with anyio.create_task_group() as calls:
            calls.start_soon(
                _call_under, channel, "first.call", first_interruption, first_scope
            )
            await anyio.wait_all_tasks_blocked()
            calls.start_soon(
                _call_under, channel, "second.call", second_interruption, second_scope
            )
            await anyio.wait_all_tasks_blocked()

            first_interruption.interrupt()
            second_interruption.interrupt()

            first_scope.cancel()
            await engine.wait_cancel_held(0)
            second_scope.cancel()
            await anyio.wait_all_tasks_blocked()

            engine.release_cancel(0)
            await engine.wait_cancel_held(1)

            cancelled = channel.cancel_all(CallCancelledError("the Connection closed"))
            engine.release_cancel(1)

        await channel.notify_cancelled(cancelled)
        assert cancelled == []
        assert engine.cancels == [0, 1]
    finally:
        await engine.aclose()


@pytest.mark.anyio
async def test_cancel_all_omits_already_answered_owed_cancel() -> None:
    """`cancel_all` omits an owed cancel already answered before a write drained it."""
    engine = _CancelEngine()
    channel = Channel(engine, _Owner(), {})
    interruption = Interruption()
    answers: list[object] = []

    async def answered_call() -> None:
        interruption.govern()
        answers.append(await channel.call("answered.call", {}))

    try:
        async with anyio.create_task_group() as calls:
            calls.start_soon(answered_call)
            await anyio.wait_all_tasks_blocked()
            interruption.interrupt()
            await engine.reply(0, "done")

        cancelled = channel.cancel_all(CallCancelledError("the Connection closed"))
        await channel.notify_cancelled(cancelled)
        assert answers == ["done"]
        assert cancelled == []
        assert engine.cancels == []
    finally:
        await engine.aclose()


@pytest.mark.anyio
async def test_cancel_all_marks_claimed_owed_cancel_sent_against_concurrent_drain() -> (
    None
):
    """A `$/cancel` claimed by `cancel_all` is not sent again by a draining peer."""
    engine = _CancelEngine(hold_cancels={0})
    channel = Channel(engine, _Owner(), {})
    first_interruption, second_interruption = Interruption(), Interruption()
    first_scope, second_scope = anyio.CancelScope(), anyio.CancelScope()
    cancelled: list[int] = []

    try:
        async with anyio.create_task_group() as calls:
            calls.start_soon(
                _call_under, channel, "first.call", first_interruption, first_scope
            )
            await anyio.wait_all_tasks_blocked()
            calls.start_soon(
                _call_under, channel, "second.call", second_interruption, second_scope
            )
            await anyio.wait_all_tasks_blocked()

            first_interruption.interrupt()
            second_interruption.interrupt()

            first_scope.cancel()
            await engine.wait_cancel_held(0)
            second_scope.cancel()
            await anyio.wait_all_tasks_blocked()

            cancelled = channel.cancel_all(CallCancelledError("the Connection closed"))
            engine.release_cancel(0)

        await channel.notify_cancelled(cancelled)
        assert cancelled == [1]
        assert engine.cancels == [0, 1]
    finally:
        await engine.aclose()


class _BlockingWriteEngine(ByteStream):
    """An engine whose `send` pauses on each write until released by the test."""

    def __init__(self) -> None:
        self.writes_started: list[bytes] = []
        self._entered = anyio.Event()
        self._release = anyio.Event()
        self._replies, self._to_client = anyio.create_memory_object_stream[bytes](
            math.inf
        )

    async def wait_write_started(self) -> None:
        await self._entered.wait()

    def release_write(self) -> None:
        self._release.set()

    def reset_gate(self) -> None:
        self._entered = anyio.Event()
        self._release = anyio.Event()

    async def reply(self, call_id: object, result: object) -> None:
        answer = {"jsonrpc": "2.0", "id": call_id, "result": result}
        await self._replies.send((json.dumps(answer) + "\n").encode())

    async def receive(self, max_bytes: int = 65536) -> bytes:
        del max_bytes
        try:
            return await self._to_client.receive()
        except anyio.ClosedResourceError:
            raise anyio.EndOfStream from None

    async def send(self, item: bytes) -> None:
        self.writes_started.append(item)
        self._entered.set()
        await self._release.wait()

    async def send_eof(self) -> None:
        self._replies.close()

    async def aclose(self) -> None:
        self._release.set()
        self._replies.close()
        self._to_client.close()


@pytest.mark.anyio
async def test_single_message_larger_than_bound_allowed_when_write_queue_empty() -> (
    None
):
    """Single-message-when-queue-empty contract prevents deadlock on a small bound."""
    engine = _BlockingWriteEngine()
    channel = Channel(
        engine,
        _Owner(),
        {},
        bounds=ChannelBounds(max_queued_write_bytes=10),
    )

    async def first_call() -> None:
        try:
            await channel.call("sample.echo", {"text": "x" * 64})
        except CallCancelledError:
            return

    async def third_call() -> None:
        try:
            await channel.call("sample.echo", {"text": "y" * 64})
        except CallCancelledError:
            return

    try:
        async with anyio.create_task_group() as calls:
            # First oversized message is accepted while unwritten_bytes == 0.
            calls.start_soon(first_call)
            await engine.wait_write_started()
            assert len(engine.writes_started) == 1

            # A second call while the first is still unwritten is refused.
            with pytest.raises(ConnectionOverloadedError) as overloaded:
                await channel.call("sample.echo", {})
            assert overloaded.value.code == "connection_overloaded"
            assert overloaded.value.details == {
                "bound": "queued_write_bytes",
                "value": 10,
            }
            assert len(engine.writes_started) == 1

            # Once the first write completes and the queue is empty again, another
            # oversized single message is accepted.
            engine.release_write()
            await anyio.wait_all_tasks_blocked()
            engine.reset_gate()
            calls.start_soon(third_call)
            await engine.wait_write_started()
            assert len(engine.writes_started) == 2

            engine.release_write()
            channel.cancel_all(CallCancelledError("done"))
    finally:
        await engine.aclose()


@pytest.mark.anyio
async def test_cancel_while_waiting_on_notify_write_lock_wakes_queued_follower() -> (
    None
):
    """Cancelling B waiting on `notify()`'s `_write_lock` must wake queued C."""
    engine = _BlockingWriteEngine()
    channel = Channel(engine, _Owner(), {})
    channel.cap_calls_in_flight(1)
    b_scope = anyio.CancelScope()
    c_answers: list[object] = []

    async def holding_notify() -> None:
        await channel.notify("$/credit", {"id": 99, "credits": 1})

    async def call_b() -> None:
        with b_scope:
            await channel.call("call.b", {})

    async def call_c() -> None:
        c_answers.append(await channel.call("call.c", {}))

    try:
        async with anyio.create_task_group() as calls:
            # 1. `notify()` acquires `_write_lock` and pauses in `transport.send`.
            calls.start_soon(holding_notify)
            await engine.wait_write_started()
            assert len(engine.writes_started) == 1

            # 2. Call B takes the lone in-flight slot and waits on `_write_lock`.
            calls.start_soon(call_b)
            await anyio.wait_all_tasks_blocked()

            # 3. Call C sees cap full and enters `_queued`.
            calls.start_soon(call_c)
            await anyio.wait_all_tasks_blocked()

            # 4. Cancel B BEFORE `notify()` releases `_write_lock` (must not block!).
            b_scope.cancel()
            await anyio.wait_all_tasks_blocked()

            # 5. Release `notify()`: B is never written, and C dispatches at once.
            engine.release_write()
            with anyio.fail_after(2.0):
                while len(engine.writes_started) < 2:
                    await anyio.lowlevel.checkpoint()

            written = [
                cast("Mapping[str, object]", json.loads(raw.decode()))
                for raw in engine.writes_started
            ]
            assert [msg.get("method") for msg in written] == ["$/credit", "call.c"]
            c_id = written[1]["id"]
            await engine.reply(c_id, "ok")

        assert c_answers == ["ok"]
        assert channel._unwritten_bytes == 0  # pyright: ignore[reportPrivateUsage]
    finally:
        await engine.aclose()


@pytest.mark.anyio
async def test_cancel_while_waiting_on_stream_write_lock_wakes_queued_follower() -> (
    None
):
    """Cancelling B waiting on `stream()`'s `_write_lock` wakes queued C."""
    engine = _BlockingWriteEngine()
    channel = Channel(engine, _Owner(), {})
    channel.cap_calls_in_flight(2)
    b_scope = anyio.CancelScope()
    answers: dict[str, object] = {}

    async def call_a() -> None:
        answers["a"] = await channel.call("call.a", {})

    async def call_b() -> None:
        with b_scope:
            await channel.call("call.b", {})

    async def call_c() -> None:
        answers["c"] = await channel.call("call.c", {})

    try:
        async with anyio.create_task_group() as calls:
            calls.start_soon(call_a)
            await engine.wait_write_started()

            calls.start_soon(call_b)
            await anyio.wait_all_tasks_blocked()

            calls.start_soon(call_c)
            await anyio.wait_all_tasks_blocked()

            b_scope.cancel()
            await anyio.wait_all_tasks_blocked()

            engine.release_write()
            with anyio.fail_after(2.0):
                while len(engine.writes_started) < 2:
                    await anyio.lowlevel.checkpoint()

            written = [
                cast("Mapping[str, object]", json.loads(raw.decode()))
                for raw in engine.writes_started
            ]
            assert [msg.get("method") for msg in written] == ["call.a", "call.c"]
            for msg in written:
                await engine.reply(msg["id"], msg["method"])

        assert answers == {"a": "call.a", "c": "call.c"}
        assert channel._unwritten_bytes == 0  # pyright: ignore[reportPrivateUsage]
    finally:
        await engine.aclose()


@pytest.mark.anyio
async def test_interrupted_while_waiting_on_write_lock_never_calls_sent() -> None:
    """Interrupted while waiting on `_write_lock`, it never writes or tells `sent`."""
    engine = _BlockingWriteEngine()
    channel = Channel(engine, _Owner(), {})
    channel.cap_calls_in_flight(2)
    interruption = Interruption()
    told: list[int] = []
    errors: list[CallCancelledError] = []
    answers: dict[str, object] = {}

    async def call_a() -> None:
        answers["a"] = await channel.call("call.a", {})

    async def stream_b() -> None:
        interruption.govern()
        try:
            await channel.stream("stream.b", {}, lambda _m, _p: None, sent=told.append)
        except CallCancelledError as err:
            errors.append(err)

    async def call_c() -> None:
        answers["c"] = await channel.call("call.c", {})

    try:
        with anyio.fail_after(2.0):
            async with anyio.create_task_group() as calls:
                calls.start_soon(call_a)
                await engine.wait_write_started()

                calls.start_soon(stream_b)
                await anyio.wait_all_tasks_blocked()

                calls.start_soon(call_c)
                await anyio.wait_all_tasks_blocked()

                interruption.interrupt()
                engine.release_write()
                while len(engine.writes_started) < 2:
                    await anyio.lowlevel.checkpoint()

                written = [
                    cast("Mapping[str, object]", json.loads(raw.decode()))
                    for raw in engine.writes_started
                ]
                assert [msg.get("method") for msg in written] == ["call.a", "call.c"]
                for msg in written:
                    await engine.reply(msg["id"], msg["method"])

        assert told == []
        assert len(errors) == 1
        assert errors[0].code == "call_cancelled"
        assert errors[0].operation == "stream.b"
        assert errors[0].details == {"by": "client"}
        assert answers == {"a": "call.a", "c": "call.c"}
        assert channel._unwritten_bytes == 0  # pyright: ignore[reportPrivateUsage]
    finally:
        await engine.aclose()


class _RecordingEngine(ByteStream):
    """An engine that records decoded messages and lets the test reply to each."""

    def __init__(self) -> None:
        self.messages: list[Mapping[str, object]] = []
        self._message_added = anyio.Event()
        self._replies, self._to_client = anyio.create_memory_object_stream[bytes](
            math.inf
        )

    async def next_message(self, index: int) -> Mapping[str, object]:
        while len(self.messages) <= index:
            self._message_added = anyio.Event()
            if len(self.messages) > index:
                break
            await self._message_added.wait()
        return self.messages[index]

    async def reply(self, call_id: object, result: object) -> None:
        answer = {"jsonrpc": "2.0", "id": call_id, "result": result}
        await self._replies.send((json.dumps(answer) + "\n").encode())

    async def fail(self, call_id: object, message: str = "moved") -> None:
        answer = {
            "jsonrpc": "2.0",
            "id": call_id,
            "error": {"code": -32000, "message": message},
        }
        await self._replies.send((json.dumps(answer) + "\n").encode())

    async def receive(self, max_bytes: int = 65536) -> bytes:
        del max_bytes
        try:
            return await self._to_client.receive()
        except anyio.ClosedResourceError:
            raise anyio.EndOfStream from None

    async def send(self, item: bytes) -> None:
        await anyio.lowlevel.checkpoint()
        for line in item.decode().splitlines():
            self.messages.append(cast("Mapping[str, object]", json.loads(line)))
        self._message_added.set()

    async def send_eof(self) -> None:
        self._replies.close()

    async def aclose(self) -> None:
        self._replies.close()
        self._to_client.close()


@pytest.mark.anyio
async def test_call_outcome_reports_reduced_timeout_only_when_queued() -> None:
    """`call_outcome` captures reduced wire timeout only when queue wait lowered it."""
    engine = _RecordingEngine()
    channel = Channel(engine, _Owner(), {})
    channel.cap_calls_in_flight(1)
    channel.bound_by_timeout_settings(
        [
            SettingLimit(
                key="timeout.navigation",
                value=5_000,
                layer=SettingsLayer.default,
            )
        ]
    )

    try:
        # 1) Unqueued explicit timeout failing -> first_dispatched_timeout_ms is None.
        unqueued_outcome: list[CallOutcome] = []

        async def run_unqueued() -> None:
            unqueued_outcome.append(
                await channel.call_outcome(
                    "page.goto",
                    {"url": "https://example.test", "timeout": 1_000},
                    deadline=CallDeadline("timeout.navigation", 1_000),
                )
            )

        async with anyio.create_task_group() as tg:
            tg.start_soon(run_unqueued)
            req0 = await engine.next_message(0)
            await engine.fail(req0["id"])

        assert len(unqueued_outcome) == 1
        assert unqueued_outcome[0].ok is False
        assert unqueued_outcome[0].first_dispatched_timeout_ms is None

        # 2) Queued explicit timeout reduced before dispatch + queued default timeout.
        explicit_outcome: list[CallOutcome] = []
        default_outcome: list[CallOutcome] = []
        reduced: int | None = None

        async def run_blocker() -> None:
            await channel.call("sample.echo", {})

        async def run_queued_explicit() -> None:
            explicit_outcome.append(
                await channel.call_outcome(
                    "page.goto",
                    {"url": "https://example.test", "timeout": 1_000},
                    deadline=CallDeadline("timeout.navigation", 1_000),
                )
            )

        async def run_queued_default() -> None:
            default_outcome.append(
                await channel.call_outcome(
                    "page.goto",
                    {"url": "https://example.test"},
                    deadline=CallDeadline("timeout.navigation", None),
                )
            )

        async with anyio.create_task_group() as tg:
            tg.start_soon(run_blocker)
            req1 = await engine.next_message(1)
            tg.start_soon(run_queued_explicit)
            await anyio.wait_all_tasks_blocked()
            tg.start_soon(run_queued_default)
            await anyio.wait_all_tasks_blocked()

            await anyio.sleep(0.15)
            await engine.reply(req1["id"], "done")

            req2 = await engine.next_message(2)
            req2_params = cast("Mapping[str, object]", req2["params"])
            raw_reduced = req2_params.get("timeout")
            assert isinstance(raw_reduced, int)
            reduced = raw_reduced
            assert 500 <= reduced < 950
            await engine.fail(req2["id"])

            req3 = await engine.next_message(3)
            req3_params = cast("Mapping[str, object]", req3["params"])
            assert "timeout" not in req3_params
            await engine.fail(req3["id"])

        assert len(explicit_outcome) == 1
        assert explicit_outcome[0].ok is False
        assert explicit_outcome[0].first_dispatched_timeout_ms == reduced
        assert len(default_outcome) == 1
        assert default_outcome[0].ok is False
        assert default_outcome[0].first_dispatched_timeout_ms is None
    finally:
        await engine.aclose()

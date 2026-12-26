"""Collie's calls under the engine's cap of calls in flight, and its own bounds.

`hello`'s result caps the calls in flight (ADR 0038): the Connection sends
at most that many at once and queues the rest, in the order they were
made. Each test plays the engine by hand, since a script cannot hold a
call's answer back while later calls arrive. TypeScript's `collie.test.ts`
is its twin.
"""

import asyncio
import json
import logging
import threading
from collections import deque
from collections.abc import Awaitable, Callable, Mapping, Sequence
from datetime import timedelta
from typing import TypeVar, cast

import anyio
import anyio.lowlevel
import pytest
import trio.lowlevel
import trio.testing
from anyio.abc import ByteStream
from goodfetch_collie import (
    AsyncCollie,
    Collie,
    ConnectionLostError,
    EnginePanickedError,
    GoodfetchError,
    JSONValue,
    ListenerEventsLostError,
    TooManyCallsError,
)
from goodfetch_collie.testing import async_connect_over, connect_over
from goodfetch_collie_client._relink import Reconnect
from goodfetch_collie_client._rpc import Channel
from goodfetch_collie_client.connection import ClientConnection
from goodfetch_collie_client.generated.connection import (
    DEFAULT_MAX_LISTENER_QUEUE,
    DEFAULT_MAX_PENDING_CALLS,
    DEFAULT_MAX_QUEUED_WRITE_BYTES,
)
from goodfetch_collie_client.generated.errors import ERROR_CLASSES
from goodfetch_collie_client.generated.operations import OPERATION_CLASSES
from goodfetch_collie_client.host_logging import CLIENT_LOGGER
from goodfetch_collie_client.listeners import MAX_LISTENER_QUEUE
from goodfetch_test_support import Way, three_ways, until

_ANSWERED_IN_TIME = 5.0
"""How long, in seconds, a test waits for the Client to send what it awaits."""

_NO_PARAMS: Mapping[str, JSONValue] = {}

_Opened = TypeVar("_Opened")


def _wakeup_for_current_loop(event: anyio.Event) -> Callable[[], None]:
    """Thread-safe callback that sets `event` on the caller's event loop."""
    try:
        loop = asyncio.get_running_loop()
    except RuntimeError:
        import trio

        token = trio.lowlevel.current_trio_token()

        def wake_trio() -> None:
            try:
                token.run_sync_soon(event.set)
            except trio.RunFinishedError:
                return

        return wake_trio

    def wake_asyncio() -> None:
        if not loop.is_closed():
            loop.call_soon_threadsafe(event.set)

    return wake_asyncio


class HandPlayedEngine(ByteStream):
    """An engine played by hand: its `hello` result caps the calls in flight at `cap`.

    Each later request it reads waits in `calls` until `answer` answers it,
    a cancelled one too; one read while `cap` calls wait is refused at once
    with `too_many_calls`, as the engine refuses it. With `hold_writes`,
    each write after `hello` waits until `release`, as on a transport the
    engine has stopped reading. Safe to drive across threads (`three_ways`).
    """

    def __init__(
        self,
        cap: int | None,
        *,
        hold_writes: bool = False,
        timeouts: Sequence[Mapping[str, object]] | None = None,
        refuse_every: bool = False,
    ) -> None:
        """Takes the cap `hello` answers, left out of it when `None`."""
        self.calls: list[Mapping[str, object]] = []
        self.notified: list[object] = []
        """The method of each notification read, in order."""
        self.refused: list[object] = []
        """The method of each request refused with `too_many_calls`, in order."""
        self.held = 0
        """How many writes wait for `release`."""
        self._answered: set[int] = set()
        self._cap = cap
        self._hold_writes = hold_writes
        self._timeouts = list(timeouts) if timeouts is not None else None
        self._refuse_every = refuse_every
        self._greeted = False
        self._lock = threading.Lock()
        self._released_flag = False
        self._release_wakers: list[Callable[[], None]] = []
        self._read_wakers: list[Callable[[], None]] = []
        self._incoming: deque[bytes | None] = deque()
        self._closed_replies = False
        self._recv_wakers: list[Callable[[], None]] = []

    def methods(self) -> list[object]:
        """The method of each request read after `hello`, in order."""
        return [call.get("method") for call in self.calls]

    def answer(self, index: int, result: object) -> None:
        """Answers with `result` the request read in place `index`."""
        self._answered.add(index)
        self._reply({"id": self.calls[index]["id"], "result": result})

    def answer_error(
        self,
        index: int,
        *,
        code: int,
        message: str,
        data: Mapping[str, object],
    ) -> None:
        """Answers the request in place `index` with a JSON-RPC error."""
        self._answered.add(index)
        self._reply(
            {
                "id": self.calls[index]["id"],
                "error": {"code": code, "message": message, "data": dict(data)},
            }
        )

    def emit_notification(self, method: str, params: Mapping[str, object]) -> None:
        """Sends an unsolicited notification such as `$/events` to the Client."""
        self._reply({"method": method, "params": dict(params)})

    def drop(self) -> None:
        """Drops the engine's side of the transport, simulating link loss."""
        self._close_replies()

    def reply_to(self, call_id: int, result: object) -> None:
        """Answers with `result` the id `call_id`, whether or not it was sent."""
        self._reply({"id": call_id, "result": result})

    async def answer_once_sent(self, index: int, result: object) -> None:
        """Answers the request in place `index` once the Client has sent it."""
        await self.until(lambda: len(self.calls) > index)
        self.answer(index, result)

    async def until(self, done: Callable[[], bool]) -> None:
        """Waits until `done`, checked each time the engine reads or holds a write."""
        with anyio.fail_after(_ANSWERED_IN_TIME):
            while True:
                event = anyio.Event()
                wake = _wakeup_for_current_loop(event)
                with self._lock:
                    if done():
                        return
                    self._read_wakers.append(wake)
                await event.wait()

    def _moved(self) -> None:
        with self._lock:
            wakers = list(self._read_wakers)
            self._read_wakers.clear()
        for wake in wakers:
            wake()

    def release(self) -> None:
        """Lets every write held, and every later one, through."""
        with self._lock:
            self._released_flag = True
            wakers = list(self._release_wakers)
            self._release_wakers.clear()
        for wake in wakers:
            wake()

    def _close_replies(self) -> None:
        with self._lock:
            if self._closed_replies:
                return
            self._closed_replies = True
            self._incoming.append(None)
            wakers = list(self._recv_wakers)
            self._recv_wakers.clear()
        for wake in wakers:
            wake()

    async def receive(self, max_bytes: int = 65536) -> bytes:
        """The engine's next reply."""
        del max_bytes
        while True:
            event = anyio.Event()
            wake = _wakeup_for_current_loop(event)
            with self._lock:
                if self._incoming:
                    item = self._incoming.popleft()
                    if item is None:
                        raise anyio.EndOfStream
                    return item
                if self._closed_replies:
                    raise anyio.EndOfStream
                self._recv_wakers.append(wake)
            await event.wait()

    async def send(self, item: bytes) -> None:
        """Reads the Client's bytes, answering `hello` at once."""
        await anyio.lowlevel.checkpoint()
        if self._greeted and self._hold_writes:
            event: anyio.Event | None = None
            with self._lock:
                if not self._released_flag:
                    self.held += 1
                    event = anyio.Event()
                    self._release_wakers.append(_wakeup_for_current_loop(event))
            if event is not None:
                self._moved()
                await event.wait()
        for line in item.decode().splitlines():
            message = cast("Mapping[str, object]", json.loads(line))
            if "method" not in message:
                continue
            if "id" not in message:
                self.notified.append(message["method"])
            elif message["method"] == "hello":
                self._greet(message["id"])
            elif self._refuse_every or (
                self._cap is not None and self._in_flight() >= self._cap
            ):
                self.refused.append(message["method"])
                self._refuse(message["id"])
            else:
                self.calls.append(message)
        self._moved()

    async def send_eof(self) -> None:
        """Ends the engine's side, as an Attached engine does at its input's end."""
        self._close_replies()

    async def aclose(self) -> None:
        """Ends both sides."""
        self._close_replies()

    def _greet(self, hello_id: object) -> None:
        result: dict[str, object] = {
            "protocol_version": "0.1",
            "product": "collie",
            "product_version": "0.0.0",
            "engine_instance": "0123456789abcdef",
        }
        if self._cap is not None:
            result["max_calls_in_flight"] = self._cap
        if self._timeouts is not None:
            result["timeouts"] = self._timeouts
        self._greeted = True
        self._reply({"id": hello_id, "result": result})

    def _in_flight(self) -> int:
        return len(self.calls) - len(self._answered)

    def _refuse(self, call_id: object) -> None:
        self._reply(
            {
                "id": call_id,
                "error": {
                    "code": -32000,
                    "message": "the engine already serves its most calls in flight",
                    "data": {
                        "code": "too_many_calls",
                        "retryable": True,
                        "max": self._cap or 1,
                    },
                },
            }
        )

    def _reply(self, reply: Mapping[str, object]) -> None:
        line = json.dumps({"jsonrpc": "2.0", **reply}) + "\n"
        with self._lock:
            if self._closed_replies:
                return
            self._incoming.append(line.encode())
            wakers = list(self._recv_wakers)
            self._recv_wakers.clear()
        for wake in wakers:
            wake()


async def failure(call: Awaitable[object]) -> GoodfetchError:
    """The Goodfetch error `call` raises."""
    with pytest.raises(GoodfetchError) as raised:
        await call
    return raised.value


async def answering(
    engine: HandPlayedEngine,
    index: int,
    result: object,
    opening: Callable[[], Awaitable[_Opened]],
) -> _Opened:
    """What `opening` returns, its request in place `index` answered with `result`."""
    opened: list[_Opened] = []
    async with anyio.create_task_group() as answers:
        answers.start_soon(engine.answer_once_sent, index, result)
        opened.append(await opening())
    [value] = opened
    return value


@pytest.mark.anyio
async def test_starts_300_calls_at_once_and_gets_every_answer_sent_in_order() -> None:
    """At most the cap is in flight; the rest are sent in order as places free.

    None fails with `too_many_calls`, which the engine answers a call past
    its cap with.
    """
    engine = HandPlayedEngine(256)
    collie = await async_connect_over(engine)
    answers: dict[int, JSONValue] = {}
    sent_at_once = 0

    async def call(index: int) -> None:
        answers[index] = await collie.call("run.list", {})

    async with anyio.create_task_group() as calls:
        for index in range(300):
            calls.start_soon(call, index)
        await engine.until(lambda: len(engine.calls) == 256)
        # Every call made has been sent or queued before an answer frees a place.
        await anyio.wait_all_tasks_blocked()
        sent_at_once = len(engine.calls)
        for index in range(256):
            engine.answer(index, {"runs": []})
        for index in range(256, 300):
            await engine.answer_once_sent(index, {"runs": []})
    await collie.close()

    assert sent_at_once == 256
    assert engine.refused == []
    assert [call["id"] for call in engine.calls] == list(range(1, 301))
    assert answers == {index: {"runs": []} for index in range(300)}


@pytest.mark.covers("error:deadline_exceeded")
@three_ways
async def test_fails_a_raw_call_that_waits_past_its_timeout_for_a_place(
    way: Way,
) -> None:
    """`deadline_exceeded`, waited for `calls_in_flight`; the call is never sent."""
    engine = HandPlayedEngine(1)
    collie = await _open_way(way, engine)
    errors: list[GoodfetchError] = []

    async with anyio.create_task_group() as calls:
        calls.start_soon(collie.call, "run.list", _NO_PARAMS)
        await engine.until(lambda: len(engine.calls) == 1)
        errors.append(
            await failure(
                collie.call("run.list", {}, timeout=timedelta(milliseconds=5))
            )
        )
        await engine.answer_once_sent(0, {"runs": []})
    await collie.close()

    [error] = errors
    assert error.code == "deadline_exceeded"
    assert error.operation == "run.list"
    assert error.limit is not None
    assert error.limit.key == "timeout"
    assert error.limit.value == 5
    assert error.limit.layer == "run"
    assert error.limit.origin == "argument"
    assert error.details is not None
    assert error.details["waited_for"] == "calls_in_flight"
    assert engine.methods() == ["run.list"]


@pytest.mark.covers("error:deadline_exceeded", "setting:timeout.navigation")
@three_ways
async def test_fails_a_page_call_that_waits_past_its_timeout_naming_its_setting(
    way: Way,
) -> None:
    """A page's `goto` names `timeout.navigation`, the setting its `timeout` sets."""
    engine = HandPlayedEngine(1)
    collie = await _open_way(way, engine)
    started = {
        "run_id": "01ke6p4ym0j8x3v5wq2rtbn7hc",
        "lifecycle": "running",
        "needs": "collie",
        "started_as": "new",
    }
    run = await answering(engine, 0, started, collie.start)
    opened = {"page_id": "page-1", "session_id": "session-1"}
    page = await answering(engine, 1, opened, run.new_page)
    errors: list[GoodfetchError] = []

    async with anyio.create_task_group() as calls:
        calls.start_soon(collie.call, "run.list", _NO_PARAMS)
        await engine.until(lambda: len(engine.calls) == 3)
        errors.append(
            await failure(
                page.goto("https://example.com/", timeout=timedelta(milliseconds=5))
            )
        )
        await engine.answer_once_sent(2, {"runs": []})

    [error] = errors
    assert error.code == "deadline_exceeded"
    assert error.limit is not None
    assert (error.limit.key, error.limit.value) == ("timeout.navigation", 5)
    assert error.details is not None
    assert error.details["waited_for"] == "calls_in_flight"
    assert engine.methods() == ["run.start", "run.new_page", "run.list"]
    await answering(engine, 3, {}, collie.close)


@pytest.mark.anyio
async def test_drops_a_queued_call_cancelled_with_its_task_never_sending_it() -> None:
    """The queued call leaves the queue: no request and no `$/cancel` reach it."""
    engine = HandPlayedEngine(1)
    collie = await async_connect_over(engine)

    async with anyio.create_task_group() as calls:
        calls.start_soon(collie.call, "run.list", _NO_PARAMS)
        await engine.until(lambda: len(engine.calls) == 1)
        with anyio.move_on_after(0.01):
            await collie.call("config.explain", {})
        await engine.answer_once_sent(0, {"runs": []})
    await collie.close()

    assert engine.methods() == ["run.list"]
    assert engine.notified == []


@three_ways
async def test_sends_a_queued_raw_call_whose_timeout_the_engine_refuses(
    way: Way,
) -> None:
    """A `timeout` of 0 bounds no wait: the call is sent in its turn, as given."""
    engine = HandPlayedEngine(1)
    collie = await _open_way(way, engine)
    channel = _channel_of(collie)
    answers: list[JSONValue] = []

    async def refused_timedelta() -> None:
        answers.append(await collie.call("run.list", {}, timeout=timedelta(0)))

    async def refused_raw_int() -> None:
        answers.append(await collie.call("run.list", {"timeout": 0}))

    async with anyio.create_task_group() as calls:
        calls.start_soon(collie.call, "run.list", _NO_PARAMS)
        await engine.until(lambda: len(engine.calls) == 1)
        calls.start_soon(refused_timedelta)
        await until(
            lambda: len(channel._queued) == 1,  # pyright: ignore[reportPrivateUsage]
            "timedelta(0) queued",
            within=_ANSWERED_IN_TIME,
            every=0.001,
        )
        engine.answer(0, {"runs": []})
        await engine.answer_once_sent(1, {"runs": []})

    async with anyio.create_task_group() as calls:
        calls.start_soon(collie.call, "run.list", _NO_PARAMS)
        await engine.until(lambda: len(engine.calls) == 3)
        calls.start_soon(refused_raw_int)
        await until(
            lambda: len(channel._queued) == 1,  # pyright: ignore[reportPrivateUsage]
            "raw timeout=0 queued",
            within=_ANSWERED_IN_TIME,
            every=0.001,
        )
        engine.answer(2, {"runs": []})
        await engine.answer_once_sent(3, {"runs": []})
    await collie.close()

    sent_td = cast("Mapping[str, object]", engine.calls[1]["params"])
    sent_int = cast("Mapping[str, object]", engine.calls[3]["params"])
    assert sent_td["timeout"] == 0
    assert sent_int["timeout"] == 0
    assert answers == [{"runs": []}, {"runs": []}]


@pytest.mark.anyio
async def test_ignores_a_reply_to_a_queued_call_and_sends_it_in_its_turn() -> None:
    """A reply naming a call not yet sent answers nothing; the call waits on."""
    engine = HandPlayedEngine(1)
    collie = await async_connect_over(engine)
    answers: list[JSONValue] = []

    async def queued() -> None:
        answers.append(await collie.call("config.explain", {}))

    async with anyio.create_task_group() as calls:
        calls.start_soon(collie.call, "run.list", _NO_PARAMS)
        await engine.until(lambda: len(engine.calls) == 1)
        calls.start_soon(queued)
        await anyio.wait_all_tasks_blocked()
        engine.reply_to(2, {"settings": ["too early"]})
        await anyio.wait_all_tasks_blocked()
        engine.answer(0, {"runs": []})
        await engine.answer_once_sent(1, {"settings": []})
    await collie.close()

    assert engine.methods() == ["run.list", "config.explain"]
    assert answers == [{"settings": []}]


@pytest.mark.anyio
async def test_keeps_a_sent_calls_place_until_the_engine_answers_its_cancel() -> None:
    """A call cancelled once sent holds its place until its answer frees it."""
    engine = HandPlayedEngine(1)
    collie = await async_connect_over(engine)
    first = anyio.CancelScope()
    answers: list[JSONValue] = []
    sent_before_the_answer: list[object] = []

    async def cancelled() -> None:
        with first:
            await collie.call("run.list", {})

    async def later() -> None:
        answers.append(await collie.call("config.explain", {}))

    async with anyio.create_task_group() as calls:
        calls.start_soon(cancelled)
        await engine.until(lambda: len(engine.calls) == 1)
        first.cancel()
        calls.start_soon(later)
        await engine.until(lambda: "$/cancel" in engine.notified)
        # Every task blocked: a wrongly freed place would have sent it.
        await anyio.wait_all_tasks_blocked()
        sent_before_the_answer = engine.methods()
        engine.answer(0, {"runs": []})
        await engine.answer_once_sent(1, {"settings": []})
    await collie.close()

    assert sent_before_the_answer == ["run.list"]
    assert engine.refused == []
    assert engine.methods() == ["run.list", "config.explain"]
    assert answers == [{"settings": []}]


@pytest.mark.covers(
    "error:connection_overloaded", "setting:connection.max_pending_calls"
)
@pytest.mark.anyio
async def test_refuses_the_call_past_its_bound_on_calls_waiting() -> None:
    """`connection_overloaded` at once, unsent, while the earlier call goes on."""
    engine = HandPlayedEngine(None)
    collie = await async_connect_over(
        engine, settings={"connection": {"max_pending_calls": 1}}
    )
    answers: list[JSONValue] = []
    errors: list[GoodfetchError] = []

    async def earlier() -> None:
        answers.append(await collie.call("run.list", {}))

    async with anyio.create_task_group() as calls:
        calls.start_soon(earlier)
        await engine.until(lambda: len(engine.calls) == 1)
        errors.append(await failure(collie.call("config.explain", {})))
        engine.answer(0, {"runs": []})
    await collie.close()

    [error] = errors
    assert (error.code, error.details) == (
        "connection_overloaded",
        {"bound": "pending_calls", "value": 1},
    )
    assert answers == [{"runs": []}]
    assert engine.methods() == ["run.list"]


@pytest.mark.covers(
    "error:connection_overloaded", "setting:connection.max_queued_write_bytes"
)
@pytest.mark.anyio
async def test_refuses_the_call_past_its_bound_on_bytes_waiting_to_be_written() -> None:
    """While a write waits, a call that would pass the bound fails at once."""
    engine = HandPlayedEngine(None, hold_writes=True)
    collie = await async_connect_over(
        engine, settings={"connection": {"max_queued_write_bytes": 1}}
    )
    errors: list[GoodfetchError] = []

    async with anyio.create_task_group() as calls:
        calls.start_soon(collie.call, "run.list", _NO_PARAMS)
        await engine.until(lambda: engine.held == 1)
        errors.append(await failure(collie.call("config.explain", {})))
        engine.release()
        await engine.answer_once_sent(0, {"runs": []})
    await collie.close()

    [error] = errors
    assert (error.code, error.details) == (
        "connection_overloaded",
        {"bound": "queued_write_bytes", "value": 1},
    )
    assert engine.methods() == ["run.list"]


@pytest.mark.covers("error:setting_invalid")
@pytest.mark.parametrize(
    ("bound", "value", "shown"),
    [
        ("max_pending_calls", 0, "0"),
        ("max_queued_write_bytes", -1, "-1"),
        ("max_pending_calls", 1.5, "1.5"),
        ("max_queued_write_bytes", True, "True"),
    ],
)
@three_ways
async def test_fails_connect_on_a_bound_that_is_no_whole_number_of_1_or_more(
    way: Way, bound: str, value: object, shown: str
) -> None:
    """It fails before any engine starts, naming the setting."""
    settings = cast("Mapping[str, object]", {"connection": {bound: value}})
    error = await failure(
        way.open(
            lambda: AsyncCollie.connect(env={}, settings=settings),  # type: ignore[arg-type]
            lambda: Collie.connect(env={}, settings=settings),  # type: ignore[arg-type]
        )
    )

    key = f"connection.{bound}"
    assert (error.code, error.group, error.details) == (
        "setting_invalid",
        "program",
        {
            "key": key,
            "layer": "run",
            "reason": f"{shown} is no whole number of 1 or more",
        },
    )
    assert error.fix is not None
    assert f"`{key}`" in error.fix


def _trio_mock_clock(*, autojump: bool = False) -> pytest.MarkDecorator:
    """Runs an async test on Trio with a deterministic `MockClock` (ADR 0062)."""
    clock_kwargs = {"autojump_threshold": 0} if autojump else {}
    return pytest.mark.parametrize(
        "anyio_backend",
        [
            pytest.param(
                ("trio", {"clock": trio.testing.MockClock(**clock_kwargs)}),
                id="trio",
            )
        ],
    )


def _jump_ms(ms: float) -> None:
    """Advances the active Trio `MockClock` by `ms` milliseconds."""
    clock = cast("trio.testing.MockClock", trio.lowlevel.current_clock())
    clock.jump(ms / 1000)


def _channel_of(collie: AsyncCollie) -> Channel:
    """The underlying RPC channel, on both async `AsyncCollie` and sync proxy."""
    return collie._connection._channel  # pyright: ignore[reportPrivateUsage]


async def _open_way(
    way: Way,
    engine: HandPlayedEngine,
    *,
    max_listener_queue: int = MAX_LISTENER_QUEUE,
) -> AsyncCollie:
    return await way.open(
        lambda: async_connect_over(engine, max_listener_queue=max_listener_queue),
        lambda: connect_over(engine, max_listener_queue=max_listener_queue),
    )


async def _open_reconnecting(
    first: HandPlayedEngine,
    reopen: Callable[[], Awaitable[ByteStream]],
) -> AsyncCollie:
    connection = await ClientConnection.open(
        first,
        needs="collie",
        error_classes=ERROR_CLASSES,
        reconnect=Reconnect(OPERATION_CLASSES, reopen),
    )
    return AsyncCollie(connection)


@three_ways
async def test_out_of_order_replies_and_uncapped_greeting_with_control_traffic(
    way: Way,
) -> None:
    """Out-of-order replies free FIFO queued calls; uncapped peer queues none."""
    capped = HandPlayedEngine(2)
    collie = await _open_way(way, capped)
    channel = _channel_of(collie)
    answers: dict[str, JSONValue] = {}

    async def send(label: str, method: str) -> None:
        answers[label] = await collie.call(method, {})

    async with anyio.create_task_group() as calls:
        calls.start_soon(send, "a", "run.list")
        await capped.until(lambda: len(capped.calls) == 1)
        calls.start_soon(send, "b", "config.explain")
        await capped.until(lambda: len(capped.calls) == 2)
        calls.start_soon(send, "c", "run.list")
        await until(
            lambda: len(channel._queued) == 1,  # pyright: ignore[reportPrivateUsage]
            "c queued",
            within=_ANSWERED_IN_TIME,
            every=0.001,
        )
        calls.start_soon(send, "d", "config.explain")
        await until(
            lambda: len(channel._queued) == 2,  # pyright: ignore[reportPrivateUsage]
            "d queued",
            within=_ANSWERED_IN_TIME,
            every=0.001,
        )
        assert len(capped.calls) == 2
        # Answer out of order (second call before first); queued calls still drain FIFO.
        capped.answer(1, {"second": True})
        await capped.until(lambda: len(capped.calls) == 3)
        assert capped.calls[2]["method"] == "run.list"
        capped.answer(0, {"first": True})
        await capped.until(lambda: len(capped.calls) == 4)
        assert capped.calls[3]["method"] == "config.explain"
        capped.answer(3, {"fourth": True})
        capped.answer(2, {"third": True})
    await collie.close()

    assert capped.refused == []
    assert answers == {
        "a": {"first": True},
        "b": {"second": True},
        "c": {"third": True},
        "d": {"fourth": True},
    }

    # Uncapped greeting (`cap=None`) lets multiple calls run concurrently.
    uncapped = HandPlayedEngine(None)
    collie_uncapped = await _open_way(way, uncapped)
    async with anyio.create_task_group() as calls:
        for _ in range(4):
            calls.start_soon(collie_uncapped.call, "run.list", _NO_PARAMS)
        await uncapped.until(lambda: len(uncapped.calls) == 4)
        for idx in range(4):
            uncapped.answer(idx, {"runs": []})
    await collie_uncapped.close()


@pytest.mark.covers("error:deadline_exceeded", "setting:timeout.navigation")
@three_ways
async def test_fails_queued_typed_call_at_hello_timeout_preserving_layer_and_origin(
    way: Way,
) -> None:
    """Resolved `hello.timeouts` bounds queued wait only; `None` stays unbounded."""
    engine = HandPlayedEngine(
        1,
        timeouts=[
            {
                "key": "timeout.navigation",
                "value": 60,
                "layer": "run",
                "origin": "environment",
            }
        ],
    )
    collie = await _open_way(way, engine)
    channel = _channel_of(collie)
    started = {
        "run_id": "01ke6p4ym0j8x3v5wq2rtbn7hc",
        "lifecycle": "running",
        "needs": "collie",
        "started_as": "new",
    }
    run = await answering(engine, 0, started, collie.start)
    opened = {"page_id": "page-1", "session_id": "session-1"}
    page = await answering(engine, 1, opened, run.new_page)
    errors: list[GoodfetchError] = []

    async with anyio.create_task_group() as calls:
        calls.start_soon(collie.call, "run.list", _NO_PARAMS)
        await engine.until(lambda: len(engine.calls) == 3)
        errors.append(await failure(page.goto("https://example.com/expired")))
        engine.answer(2, {"runs": []})

    [expired] = errors
    assert expired.code == "deadline_exceeded"
    assert expired.operation == "page.goto"
    assert expired.limit is not None
    assert expired.limit.key == "timeout.navigation"
    assert expired.limit.value == 60
    assert expired.limit.layer == "run"
    assert expired.limit.origin == "environment"
    assert expired.details is not None
    assert expired.details["waited_for"] == "calls_in_flight"
    assert engine.methods() == ["run.start", "run.new_page", "run.list"]

    # Explicit `timeout=None` is never bounded by `hello.timeouts`.
    async with anyio.create_task_group() as calls:
        calls.start_soon(collie.call, "run.list", _NO_PARAMS)
        await engine.until(lambda: len(engine.calls) == 4)

        async def unbounded_goto() -> None:
            await page.goto("https://example.com/unbounded", timeout=None)

        calls.start_soon(unbounded_goto)
        await until(
            lambda: len(channel._queued) == 1,  # pyright: ignore[reportPrivateUsage]
            "unbounded page.goto queued",
            within=_ANSWERED_IN_TIME,
            every=0.001,
        )
        [queued_unbounded] = channel._queued.values()  # pyright: ignore[reportPrivateUsage]
        assert queued_unbounded.deadline is None
        # Prove deterministically without sleep that `timeout=None` outlives
        # `hello.timeouts`: a sibling bounded `page.goto` queued behind it
        # expires at `timeout.navigation` while `unbounded_goto` stays queued.
        sentinel = await failure(page.goto("https://example.com/sentinel"))
        assert sentinel.code == "deadline_exceeded"
        assert len(channel._queued) == 1  # pyright: ignore[reportPrivateUsage]
        engine.answer(3, {"runs": []})
        await engine.answer_once_sent(4, {"response": None})
    await answering(engine, 5, {}, collie.close)

    unbounded_params = cast("Mapping[str, object]", engine.calls[4]["params"])
    assert unbounded_params["timeout"] is None

    # When dispatched before `hello.timeouts` passes, engine receives omitted `timeout`.
    # Uses generous headroom (5000 ms) and waits deterministically for queue entry so
    # scheduling jitter under load cannot spuriously expire the queued call.
    dispatched_engine = HandPlayedEngine(
        1,
        timeouts=[
            {
                "key": "timeout.navigation",
                "value": 5000,
                "layer": "run",
                "origin": "environment",
            }
        ],
    )
    dispatched_collie = await _open_way(way, dispatched_engine)
    dispatched_channel = _channel_of(dispatched_collie)
    dispatched_run = await answering(
        dispatched_engine, 0, started, dispatched_collie.start
    )
    dispatched_page = await answering(
        dispatched_engine, 1, opened, dispatched_run.new_page
    )

    async with anyio.create_task_group() as calls:
        calls.start_soon(dispatched_collie.call, "run.list", _NO_PARAMS)
        await dispatched_engine.until(lambda: len(dispatched_engine.calls) == 3)
        calls.start_soon(dispatched_page.goto, "https://example.com/dispatched")
        await until(
            lambda: len(dispatched_channel._queued) == 1,  # pyright: ignore[reportPrivateUsage]
            "dispatched page.goto queued",
            within=_ANSWERED_IN_TIME,
            every=0.001,
        )
        dispatched_engine.answer(2, {"runs": []})
        await dispatched_engine.answer_once_sent(3, {"response": None})
    await answering(dispatched_engine, 4, {}, dispatched_collie.close)

    dispatched_params = cast(
        "Mapping[str, object]", dispatched_engine.calls[3]["params"]
    )
    assert "timeout" not in dispatched_params


@pytest.mark.anyio
@_trio_mock_clock()
async def test_subtracts_queued_wait_from_explicit_timeout_with_1_ms_floor() -> None:
    """Explicit 1000 ms queued 400 ms sends 600 ms; tiny remainder floors to 1 ms."""
    engine = HandPlayedEngine(1)
    collie = await async_connect_over(engine)

    async with anyio.create_task_group() as calls:
        calls.start_soon(collie.call, "run.list", _NO_PARAMS)
        await engine.until(lambda: len(engine.calls) == 1)

        async def timed_600() -> None:
            await collie.call(
                "config.explain", {}, timeout=timedelta(milliseconds=1000)
            )

        calls.start_soon(timed_600)
        await anyio.wait_all_tasks_blocked()
        _jump_ms(400)
        engine.answer(0, {"runs": []})
        await engine.answer_once_sent(1, {"settings": []})

    params_600 = cast("Mapping[str, object]", engine.calls[1]["params"])
    assert params_600["timeout"] == 600
    assert _channel_of(collie)._unwritten_bytes == 0  # pyright: ignore[reportPrivateUsage]

    async with anyio.create_task_group() as calls:
        calls.start_soon(collie.call, "run.list", _NO_PARAMS)
        await engine.until(lambda: len(engine.calls) == 3)

        async def timed_floor() -> None:
            await collie.call(
                "config.explain", {}, timeout=timedelta(milliseconds=1000)
            )

        calls.start_soon(timed_floor)
        await anyio.wait_all_tasks_blocked()
        _jump_ms(999.4)
        engine.answer(2, {"runs": []})
        await engine.answer_once_sent(3, {"settings": []})
    await collie.close()

    params_floor = cast("Mapping[str, object]", engine.calls[3]["params"])
    assert params_floor["timeout"] == 1
    assert _channel_of(collie)._unwritten_bytes == 0  # pyright: ignore[reportPrivateUsage]


@pytest.mark.covers("error:deadline_exceeded")
@pytest.mark.anyio
@_trio_mock_clock()
async def test_dispatch_time_expiry_prevents_stale_send_on_late_timer() -> None:
    """At exact 0 ms and past deadline before timer fires, drain expires unsent."""
    engine = HandPlayedEngine(1)
    collie = await async_connect_over(engine)
    errors: list[GoodfetchError] = []
    survivor_answers: list[JSONValue] = []

    async def expired_call() -> None:
        errors.append(
            await failure(
                collie.call("config.explain", {}, timeout=timedelta(milliseconds=500))
            )
        )

    async def survivor_call() -> None:
        survivor_answers.append(await collie.call("run.list", {}))

    # 1. Exact 0 ms boundary (`_jump_ms(500)`): expires unsent, survivor dispatches.
    async with anyio.create_task_group() as calls:
        calls.start_soon(collie.call, "run.list", _NO_PARAMS)
        await engine.until(lambda: len(engine.calls) == 1)
        calls.start_soon(expired_call)
        await anyio.wait_all_tasks_blocked()
        calls.start_soon(survivor_call)
        await anyio.wait_all_tasks_blocked()
        _jump_ms(500)
        engine.answer(0, {"runs": []})
        await engine.answer_once_sent(1, {"runs": []})

    # 2. Past boundary (`_jump_ms(550)`): drain runs before timer callback cancels it.
    async with anyio.create_task_group() as calls:
        calls.start_soon(collie.call, "run.list", _NO_PARAMS)
        await engine.until(lambda: len(engine.calls) == 3)
        calls.start_soon(expired_call)
        await anyio.wait_all_tasks_blocked()
        calls.start_soon(survivor_call)
        await anyio.wait_all_tasks_blocked()
        _jump_ms(550)
        engine.answer(2, {"runs": []})
        await engine.answer_once_sent(3, {"runs": []})
    await collie.close()

    assert len(errors) == 2
    for error in errors:
        assert error.code == "deadline_exceeded"
        assert error.operation == "config.explain"
        assert error.details is not None
        assert error.details["waited_for"] == "calls_in_flight"
    assert engine.methods() == ["run.list", "run.list", "run.list", "run.list"]
    assert survivor_answers == [{"runs": []}, {"runs": []}]
    assert _channel_of(collie)._unwritten_bytes == 0  # pyright: ignore[reportPrivateUsage]


@pytest.mark.anyio
@_trio_mock_clock(autojump=True)
async def test_reconnect_resend_keeps_reduced_timeout_and_cap_changes() -> None:
    """Resend keeps 600 ms (not 1000 ms); cap changes apply; effect not resent."""
    first = HandPlayedEngine(1)
    second = HandPlayedEngine(None)
    third = HandPlayedEngine(1)
    reopened = iter([second, third])

    async def reopen() -> ByteStream:
        return next(reopened)

    collie = await _open_reconnecting(first, reopen)
    resent_answers: list[JSONValue] = []
    effect_errors: list[GoodfetchError] = []

    async def replayable_call() -> None:
        resent_answers.append(
            await collie.call(
                "config.explain", {}, timeout=timedelta(milliseconds=1000)
            )
        )

    async with anyio.create_task_group() as calls:
        calls.start_soon(collie.call, "run.list", _NO_PARAMS)
        await first.until(lambda: len(first.calls) == 1)
        calls.start_soon(replayable_call)
        await anyio.wait_all_tasks_blocked()
        _jump_ms(400)
        first.answer(0, {"runs": []})
        await first.until(lambda: len(first.calls) == 2)
        first_sent = cast("Mapping[str, object]", first.calls[1]["params"])
        assert first_sent["timeout"] == 600
        # Drop the link while the replayable call is in flight; second peer omits cap.
        first.drop()
        await second.until(lambda: len(second.calls) == 1)
        resent_params = cast("Mapping[str, object]", second.calls[0]["params"])
        assert resent_params["timeout"] == 600
        # Omitted cap on reconnect resets cap to unbounded: calls dispatch at once.
        calls.start_soon(collie.call, "run.list", _NO_PARAMS)
        calls.start_soon(collie.call, "run.list", _NO_PARAMS)
        await second.until(lambda: len(second.calls) == 3)
        second.answer(0, {"settings": ["ok"]})
        second.answer(1, {"runs": []})
        second.answer(2, {"runs": []})

    assert resent_answers == [{"settings": ["ok"]}]

    # Non-replayable effect call fails with connection_lost without resubmission,
    # and lowered cap (None -> 1) on third peer is honored.
    async def effect_call() -> None:
        effect_errors.append(
            await failure(collie.call("page.click", {"page_id": "p1", "locator": {}}))
        )

    async with anyio.create_task_group() as calls:
        calls.start_soon(effect_call)
        await second.until(lambda: len(second.calls) == 4)
        second.drop()
        await anyio.wait_all_tasks_blocked()
        calls.start_soon(collie.call, "run.list", _NO_PARAMS)
        await third.until(lambda: len(third.calls) == 1)
        calls.start_soon(collie.call, "config.explain", _NO_PARAMS)
        await anyio.wait_all_tasks_blocked()
        assert len(third.calls) == 1
        third.answer(0, {"runs": []})
        await third.answer_once_sent(1, {"settings": []})
    await collie.close()

    [lost] = effect_errors
    assert isinstance(lost, ConnectionLostError)
    assert third.methods() == ["run.list", "config.explain"]


@pytest.mark.covers("error:deadline_exceeded")
@pytest.mark.anyio
@_trio_mock_clock()
async def test_reconnect_late_held_expiry_and_fresh_default_hold_timer() -> None:
    """Late held expiry uses `waited_for: hello`; resolved default gets fresh hold."""
    timeouts = [
        {"key": "timeout.wait", "value": 500, "layer": "default"},
    ]
    first = HandPlayedEngine(2, timeouts=timeouts)
    second = HandPlayedEngine(2, timeouts=timeouts)
    reopen_gate = anyio.Event()

    async def reopen() -> ByteStream:
        await reopen_gate.wait()
        return second

    collie = await _open_reconnecting(first, reopen)
    started = {
        "run_id": "01ke6p4ym0j8x3v5wq2rtbn7hc",
        "lifecycle": "running",
        "needs": "collie",
        "started_as": "new",
    }
    run = await answering(first, 0, started, collie.start)
    opened = {"page_id": "page-1", "session_id": "session-1"}
    page = await answering(first, 1, opened, run.new_page)

    own_errors: list[GoodfetchError] = []
    default_answers: list[object] = []

    async def explicit_call() -> None:
        own_errors.append(
            await failure(
                collie.call("config.explain", {}, timeout=timedelta(milliseconds=400))
            )
        )

    async def resolved_default_call() -> None:
        default_answers.append(await page.wait_for_load_state())

    async with anyio.create_task_group() as calls:
        # Start resolved default read (`own=False`, 500 ms) and let it run 600 ms.
        calls.start_soon(resolved_default_call)
        await first.until(lambda: len(first.calls) == 3)
        _jump_ms(600)
        # Start explicit call (`own=True`, 400 ms) right before link drop.
        calls.start_soon(explicit_call)
        await first.until(lambda: len(first.calls) == 4)
        first.drop()
        await anyio.wait_all_tasks_blocked()
        # Jump 250 ms for reconnect backoff + 200 ms hold = 450 ms:
        # explicit call (400 ms) expires with waited_for="hello",
        # while resolved default got a fresh 500 ms hold timer at drop.
        _jump_ms(450)
        reopen_gate.set()
        await second.until(lambda: len(second.calls) == 1)
        second.answer(0, {})
    await answering(second, 1, {}, collie.close)

    [own_error] = own_errors
    assert own_error.code == "deadline_exceeded"
    assert own_error.operation == "config.explain"
    assert own_error.details is not None
    assert own_error.details["waited_for"] == "hello"
    # Only the resolved-default read was resent; expired explicit call was not.
    assert second.methods() == ["page.wait_for_load_state", "run.abort"]
    assert len(default_answers) == 1


@pytest.mark.anyio
@_trio_mock_clock()
async def test_raw_call_preserves_run_openers_and_bounds_positive_ints() -> None:
    """Run-lifetime openers ignore `timeout.run` queue bounds; others subtract int."""
    engine = HandPlayedEngine(
        1,
        timeouts=[{"key": "timeout.run", "value": 500, "layer": "default"}],
    )
    collie = await async_connect_over(engine)
    started = {
        "run_id": "01ke6p4ym0j8x3v5wq2rtbn7hc",
        "lifecycle": "running",
        "needs": "collie",
        "started_as": "new",
    }
    run = await answering(engine, 0, started, collie.start)

    # All 4 Run-lifetime openers keep their exact `timeout` even past 500 ms.
    for opener in ("run.start", "recipe.start", "catalog_run.start", "crawl.start"):
        base_idx = len(engine.calls)
        expected_count = base_idx + 1
        async with anyio.create_task_group() as calls:
            calls.start_soon(collie.call, "run.list", _NO_PARAMS)
            await engine.until(lambda n=expected_count: len(engine.calls) == n)
            calls.start_soon(collie.call, opener, {"timeout": 5000})
            await anyio.wait_all_tasks_blocked()
            _jump_ms(600)
            engine.answer(base_idx, {"runs": []})
            await engine.answer_once_sent(base_idx + 1, started)
        sent_params = cast("Mapping[str, object]", engine.calls[base_idx + 1]["params"])
        assert sent_params["timeout"] == 5000

    # Contrast: `run.finish` (omitted timeout) DOES expire at `timeout.run` (500 ms).
    finish_errors: list[GoodfetchError] = []
    base_idx = len(engine.calls)
    async with anyio.create_task_group() as calls:
        calls.start_soon(collie.call, "run.list", _NO_PARAMS)
        await engine.until(lambda: len(engine.calls) == base_idx + 1)

        async def finish_run() -> None:
            finish_errors.append(await failure(run.finish()))

        calls.start_soon(finish_run)
        await anyio.wait_all_tasks_blocked()
        _jump_ms(550)
        engine.answer(base_idx, {"runs": []})
    [finish_error] = finish_errors
    assert finish_error.code == "deadline_exceeded"
    assert finish_error.operation == "run.finish"
    assert finish_error.details is not None
    assert finish_error.details["waited_for"] == "calls_in_flight"

    # Non-opener raw call with positive int subtracts wait; invalid passes untouched.
    base_idx = len(engine.calls)
    async with anyio.create_task_group() as calls:
        calls.start_soon(collie.call, "run.list", _NO_PARAMS)
        await engine.until(lambda: len(engine.calls) == base_idx + 1)
        calls.start_soon(collie.call, "config.explain", {"timeout": 1000})
        await anyio.wait_all_tasks_blocked()
        _jump_ms(400)
        engine.answer(base_idx, {"runs": []})
        await engine.answer_once_sent(base_idx + 1, {"settings": []})
    assert (
        cast("Mapping[str, object]", engine.calls[base_idx + 1]["params"])["timeout"]
        == 600
    )

    for raw_timeout in (True, 0, None, "bad"):
        base_idx = len(engine.calls)
        expected_count = base_idx + 1
        async with anyio.create_task_group() as calls:
            calls.start_soon(collie.call, "run.list", _NO_PARAMS)
            await engine.until(lambda n=expected_count: len(engine.calls) == n)
            calls.start_soon(
                collie.call,
                "config.explain",
                cast("Mapping[str, JSONValue]", {"timeout": raw_timeout}),
            )
            await anyio.wait_all_tasks_blocked()
            _jump_ms(600)
            engine.answer(base_idx, {"runs": []})
            await engine.answer_once_sent(base_idx + 1, {"settings": []})
        sent_params = cast("Mapping[str, object]", engine.calls[base_idx + 1]["params"])
        assert (
            sent_params["timeout"] is raw_timeout
            or sent_params["timeout"] == raw_timeout
        )
    await answering(engine, len(engine.calls), {}, collie.close)


@pytest.mark.anyio
async def test_races_answer_and_panic_with_cancel_and_never_retries_too_many() -> None:
    """Answer / `engine_panicked` racing cancel drains next; `too_many_calls` kept."""
    engine = HandPlayedEngine(1)
    collie = await async_connect_over(engine)
    next_answers: list[JSONValue] = []

    # 1. Race normal answer with cancellation.
    scope_a = anyio.CancelScope()

    async def call_a() -> None:
        with scope_a:
            await collie.call("run.list", {})

    async def call_next_a() -> None:
        next_answers.append(await collie.call("config.explain", {}))

    async with anyio.create_task_group() as calls:
        calls.start_soon(call_a)
        await engine.until(lambda: len(engine.calls) == 1)
        calls.start_soon(call_next_a)
        await anyio.wait_all_tasks_blocked()
        scope_a.cancel()
        engine.answer(0, {"runs": []})
        await engine.answer_once_sent(1, {"settings": ["a"]})

    assert engine.methods() == ["run.list", "config.explain"]
    assert next_answers == [{"settings": ["a"]}]

    # 2. Race `engine_panicked` with cancellation.
    scope_b = anyio.CancelScope()
    panic_errors: list[GoodfetchError] = []

    async def call_b() -> None:
        with scope_b:
            try:
                await collie.call("run.list", {})
            except EnginePanickedError as err:
                panic_errors.append(err)

    async def call_next_b() -> None:
        next_answers.append(await collie.call("config.explain", {}))

    async with anyio.create_task_group() as calls:
        calls.start_soon(call_b)
        await engine.until(lambda: len(engine.calls) == 3)
        calls.start_soon(call_next_b)
        await anyio.wait_all_tasks_blocked()
        scope_b.cancel()
        engine.answer_error(
            2,
            code=-32603,
            message="engine task panicked",
            data={"code": "engine_panicked", "retryable": False},
        )
        await engine.answer_once_sent(3, {"settings": ["b"]})
    await collie.close()

    assert engine.methods() == [
        "run.list",
        "config.explain",
        "run.list",
        "config.explain",
    ]
    assert next_answers == [{"settings": ["a"]}, {"settings": ["b"]}]

    # 3. `too_many_calls` is distinct from `connection_overloaded` and never retried.
    refusing = HandPlayedEngine(None, refuse_every=True)
    collie_refusing = await async_connect_over(refusing)
    refused = await failure(collie_refusing.call("run.list", {}))
    await collie_refusing.close()

    assert isinstance(refused, TooManyCallsError)
    assert refused.code == "too_many_calls"
    assert refusing.refused == ["run.list"]


@pytest.mark.covers("error:listener_events_lost")
@three_ways
async def test_default_admission_bounds_and_slow_listener_isolation(
    way: Way, caplog: pytest.LogCaptureFixture
) -> None:
    """Default bounds match spec; slow listener logs loss while calls progress."""
    assert DEFAULT_MAX_PENDING_CALLS == 10_000
    assert DEFAULT_MAX_QUEUED_WRITE_BYTES == 64 * 1024 * 1024
    assert DEFAULT_MAX_LISTENER_QUEUE == 1_024
    assert MAX_LISTENER_QUEUE == 1_024

    engine = HandPlayedEngine(None)
    collie = await _open_way(way, engine, max_listener_queue=2)
    started = {
        "run_id": "01ke6p4ym0j8x3v5wq2rtbn7hc",
        "lifecycle": "running",
        "needs": "collie",
        "started_as": "new",
    }
    run = await answering(engine, 0, started, collie.start)
    session = await answering(engine, 1, {"session_id": "session-1"}, run.new_session)

    seen: list[object] = []
    if way is Way.SYNC:
        sync_stalled = threading.Event()

        def slow_sync_listener(page: object) -> None:
            seen.append(page)
            sync_stalled.wait(_ANSWERED_IN_TIME)

        listener: Callable[[object], object] = slow_sync_listener
        release_listener = sync_stalled.set
    else:
        async_stalled = anyio.Event()

        async def slow_async_listener(page: object) -> None:
            seen.append(page)
            await async_stalled.wait()

        listener = slow_async_listener
        release_listener = async_stalled.set

    def logged_lost() -> list[logging.LogRecord]:
        return [
            record
            for record in caplog.records
            if record.name == CLIENT_LOGGER
            and record.exc_info is not None
            and isinstance(record.exc_info[1], ListenerEventsLostError)
        ]

    with caplog.at_level(logging.ERROR, CLIENT_LOGGER):
        session.on("page", listener)
        await engine.until(lambda: "session.on" in engine.methods())
        sub_call = next(c for c in engine.calls if c["method"] == "events.subscribe")
        # Emit 5 pages: bound is 2, so 3 are lost while listener holds event 1.
        engine.emit_notification(
            "$/events",
            {
                "id": sub_call["id"],
                "events": [
                    {
                        "event": "session.page",
                        "position": idx,
                        "data": {"page_id": f"p-{idx}", "session_id": "session-1"},
                    }
                    for idx in range(1, 6)
                ],
            },
        )
        # While the listener is stalled, other calls on the Connection progress.
        list_index = len(engine.calls)
        result = await answering(
            engine, list_index, {"runs": []}, lambda: collie.call("run.list", {})
        )
        assert result == {"runs": []}
        release_listener()
        await until(
            lambda: len(logged_lost()) == 1,
            "listener_events_lost log",
            within=_ANSWERED_IN_TIME,
        )
        await answering(engine, len(engine.calls), {}, collie.close)

    [record] = logged_lost()
    assert len(seen) == 2
    assert record.exc_info is not None
    lost = cast("ListenerEventsLostError", record.exc_info[1])
    assert (lost.code, lost.details) == (
        "listener_events_lost",
        {"event": "session.page", "lost": 3},
    )

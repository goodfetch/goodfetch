"""Collie's calls under the engine's cap of calls in flight, and its own bounds.

`hello`'s result caps the calls in flight (ADR 0038): the Connection sends
at most that many at once and queues the rest, in the order they were
made. Each test plays the engine by hand, since a script cannot hold a
call's answer back while later calls arrive. TypeScript's `collie.test.ts`
is its twin.
"""

import json
import math
from collections.abc import Awaitable, Callable, Mapping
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
    GoodfetchError,
    JSONValue,
)
from goodfetch_collie.testing import async_connect_over, connect_over
from goodfetch_collie_client._relink import ChannelRelinking
from goodfetch_collie_client._rpc import (
    CallDeadline,
    Channel,
    ServedRequest,
    TransportEnd,
)
from goodfetch_collie_client.generated.errors import (
    CallCancelledError,
    ConnectionLostError,
    EnginePanickedError,
    SettingInvalidError,
    TooManyCallsError,
)
from goodfetch_test_support import Way, three_ways

_ANSWERED_IN_TIME = 5.0
"""How long, in seconds, a test waits for the Client to send what it awaits."""

_NO_PARAMS: Mapping[str, JSONValue] = {}

_Opened = TypeVar("_Opened")


class HandPlayedEngine(ByteStream):
    """An engine played by hand: its `hello` result caps the calls in flight at `cap`.

    Each later request it reads waits in `calls` until `answer` answers it,
    a cancelled one too; one read while `cap` calls wait is refused at once
    with `too_many_calls`, as the engine refuses it. With `hold_writes`,
    each write after `hello` waits until `release`, as on a transport the
    engine has stopped reading.
    """

    def __init__(
        self,
        cap: int | None,
        *,
        hold_writes: bool = False,
        timeouts: list[Mapping[str, object]] | None = None,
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
        self._timeouts = timeouts
        self._hold_writes = hold_writes
        self._greeted = False
        self._released = anyio.Event()
        self._read = anyio.Event()
        """Set, then replaced, each time the engine reads or holds a write."""
        self._replies, self._to_client = anyio.create_memory_object_stream[bytes](
            math.inf
        )

    def methods(self) -> list[object]:
        """The method of each request read after `hello`, in order."""
        return [call.get("method") for call in self.calls]

    def answer(self, index: int, result: object) -> None:
        """Answers with `result` the request read in place `index`."""
        self._answered.add(index)
        self._reply({"id": self.calls[index]["id"], "result": result})

    def fail_call(self, index: int, error: Mapping[str, object]) -> None:
        """Answers with `error` the request read in place `index`."""
        self._answered.add(index)
        self._reply({"id": self.calls[index]["id"], "error": error})

    def set_cap(self, cap: int | None) -> None:
        """Changes the peer's refusal cap after greeting."""
        self._cap = cap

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
            while not done():
                await self._read.wait()

    def _moved(self) -> None:
        self._read.set()
        self._read = anyio.Event()

    def release(self) -> None:
        """Lets every write held, and every later one, through."""
        self._released.set()

    async def receive(self, max_bytes: int = 65536) -> bytes:
        """The engine's next reply."""
        del max_bytes
        try:
            return await self._to_client.receive()
        except anyio.ClosedResourceError:
            raise anyio.EndOfStream from None

    async def send(self, item: bytes) -> None:
        """Reads the Client's bytes, answering `hello` at once."""
        await anyio.lowlevel.checkpoint()
        if self._greeted and self._hold_writes and not self._released.is_set():
            self.held += 1
            self._moved()
            await self._released.wait()
        for line in item.decode().splitlines():
            message = cast("Mapping[str, object]", json.loads(line))
            if "method" not in message:
                continue
            if "id" not in message:
                self.notified.append(message["method"])
            elif message["method"] == "hello":
                self._greet(message["id"])
            elif self._cap is not None and self._in_flight() >= self._cap:
                self.refused.append(message["method"])
                self._refuse(message["id"])
            else:
                self.calls.append(message)
        self._moved()

    async def send_eof(self) -> None:
        """Ends the engine's side, as an Attached engine does at its input's end."""
        self._replies.close()

    async def aclose(self) -> None:
        """Ends both sides."""
        self._replies.close()
        self._to_client.close()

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
                    "data": {"code": "too_many_calls", "retryable": True},
                },
            }
        )

    def _reply(self, reply: Mapping[str, object]) -> None:
        line = json.dumps({"jsonrpc": "2.0", **reply}) + "\n"
        self._replies.send_nowait(line.encode())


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
@pytest.mark.anyio
async def test_fails_a_raw_call_that_waits_past_its_timeout_for_a_place() -> None:
    """`deadline_exceeded`, waited for `calls_in_flight`; the call is never sent."""
    engine = HandPlayedEngine(1)
    collie = await async_connect_over(engine)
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
    assert error.limit.model_dump(mode="json", exclude_none=True) == {
        "key": "timeout",
        "value": 5,
        "layer": "run",
        "origin": "argument",
    }
    assert error.details is not None
    assert error.details["waited_for"] == "calls_in_flight"
    assert engine.methods() == ["run.list"]


@pytest.mark.covers("error:deadline_exceeded", "setting:timeout.navigation")
@pytest.mark.anyio
async def test_fails_a_page_call_that_waits_past_its_timeout_naming_its_setting() -> (
    None
):
    """A page's `goto` names `timeout.navigation`, the setting its `timeout` sets."""
    engine = HandPlayedEngine(1)
    collie = await async_connect_over(engine)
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


@pytest.mark.anyio
async def test_sends_a_queued_raw_call_whose_timeout_the_engine_refuses() -> None:
    """A `timeout` of 0 bounds no wait: the call is sent in its turn, as given."""
    engine = HandPlayedEngine(1)
    collie = await async_connect_over(engine)
    answers: list[JSONValue] = []

    async def refused_by_the_engine() -> None:
        answers.append(await collie.call("run.list", {}, timeout=timedelta(0)))

    async with anyio.create_task_group() as calls:
        calls.start_soon(collie.call, "run.list", _NO_PARAMS)
        await engine.until(lambda: len(engine.calls) == 1)
        calls.start_soon(refused_by_the_engine)
        await anyio.wait_all_tasks_blocked()
        engine.answer(0, {"runs": []})
        await engine.answer_once_sent(1, {"runs": []})
    await collie.close()

    sent = cast("Mapping[str, object]", engine.calls[1]["params"])
    assert sent["timeout"] == 0
    assert answers == [{"runs": []}]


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


@pytest.mark.anyio
@pytest.mark.parametrize(
    "anyio_backend",
    [pytest.param(("trio", {"clock": trio.testing.MockClock()}), id="trio")],
)
async def test_sends_remaining_timeout_after_queue_wait_and_rounds_sub_ms_up() -> None:
    """Waiting 400 ms of 1,000 ms sends 600 ms; positive sub-ms remainder sends 1 ms."""
    clock = cast("trio.testing.MockClock", trio.lowlevel.current_clock())
    engine = HandPlayedEngine(1)
    collie = await async_connect_over(engine)
    started = {
        "run_id": "01ke6p4ym0j8x3v5wq2rtbn7hc",
        "lifecycle": "running",
        "needs": "collie",
        "started_as": "new",
    }
    run = await answering(engine, 0, started, collie.start)
    page = await answering(
        engine, 1, {"page_id": "page-1", "session_id": "session-1"}, run.new_page
    )

    async with anyio.create_task_group() as calls:
        calls.start_soon(collie.call, "run.list", _NO_PARAMS)
        await engine.until(lambda: len(engine.calls) == 3)
        calls.start_soon(
            lambda: page.goto("https://a.test/", timeout=timedelta(milliseconds=1000))
        )
        await anyio.wait_all_tasks_blocked()
        clock.jump(0.400)
        engine.answer(2, {"runs": []})
        await engine.answer_once_sent(3, {})

        # Second check: positive sub-ms remainder (0.4 ms left) rounds up to 1 ms.
        calls.start_soon(collie.call, "run.list", _NO_PARAMS)
        await engine.until(lambda: len(engine.calls) == 5)
        calls.start_soon(
            lambda: page.goto("https://b.test/", timeout=timedelta(milliseconds=1000))
        )
        await anyio.wait_all_tasks_blocked()
        clock.jump(0.9996)
        engine.answer(4, {"runs": []})
        await engine.answer_once_sent(5, {})

    first_params = cast("Mapping[str, object]", engine.calls[3]["params"])
    second_params = cast("Mapping[str, object]", engine.calls[5]["params"])
    assert first_params["timeout"] == 600
    assert second_params["timeout"] == 1


@pytest.mark.covers("error:deadline_exceeded")
@pytest.mark.anyio
@pytest.mark.parametrize(
    "anyio_backend",
    [pytest.param(("trio", {"clock": trio.testing.MockClock()}), id="trio")],
)
async def test_checks_elapsed_at_dispatch_and_bounds_default_waiting() -> None:
    """Late callbacks expire unsent; defaults bound waiting without wire timeout."""
    clock = cast("trio.testing.MockClock", trio.lowlevel.current_clock())
    navigation = {
        "key": "timeout.navigation",
        "value": 1000,
        "layer": "user_configuration",
    }
    engine = HandPlayedEngine(1, timeouts=[navigation])
    collie = await async_connect_over(engine)
    started = {
        "run_id": "01ke6p4ym0j8x3v5wq2rtbn7hc",
        "lifecycle": "running",
        "needs": "collie",
        "started_as": "new",
    }
    run = await answering(engine, 0, started, collie.start)
    page = await answering(
        engine, 1, {"page_id": "page-1", "session_id": "session-1"}, run.new_page
    )
    expired_explicit: list[GoodfetchError] = []
    expired_default: list[GoodfetchError] = []

    async def run_explicit() -> None:
        expired_explicit.append(
            await failure(
                page.goto(
                    "https://expired-a.test/", timeout=timedelta(milliseconds=500)
                )
            )
        )

    async def run_default() -> None:
        expired_default.append(await failure(page.goto("https://expired-b.test/")))

    async with anyio.create_task_group() as calls:
        calls.start_soon(collie.call, "run.list", _NO_PARAMS)
        await engine.until(lambda: len(engine.calls) == 3)
        calls.start_soon(run_explicit)
        calls.start_soon(run_default)
        await anyio.wait_all_tasks_blocked()
        # Jump clock past both deadlines before waking timers (late timer callbacks).
        clock.jump(1.200)
        engine.answer(2, {"runs": []})
        await anyio.wait_all_tasks_blocked()

    # Queue a default-bounded call for 400 ms (< 1000 ms): leaves full setting on wire.
    async with anyio.create_task_group() as calls:
        calls.start_soon(collie.call, "run.list", _NO_PARAMS)
        await engine.until(lambda: len(engine.calls) == 4)
        calls.start_soon(lambda: page.goto("https://default-ok.test/"))
        await anyio.wait_all_tasks_blocked()
        clock.jump(0.400)
        engine.answer(3, {"runs": []})
        await engine.answer_once_sent(4, {})

    assert len(expired_explicit) == 1
    assert expired_explicit[0].code == "deadline_exceeded"
    assert expired_explicit[0].details is not None
    assert expired_explicit[0].details["waited_for"] == "calls_in_flight"
    assert len(expired_default) == 1
    assert expired_default[0].code == "deadline_exceeded"
    assert expired_default[0].limit is not None
    assert (expired_default[0].limit.key, expired_default[0].limit.value) == (
        "timeout.navigation",
        1000,
    )
    assert expired_default[0].details is not None
    assert expired_default[0].details["waited_for"] == "calls_in_flight"
    default_params = cast("Mapping[str, object]", engine.calls[4]["params"])
    assert "timeout" not in default_params


@pytest.mark.anyio
async def test_cancel_while_waiting_for_writer_sends_nothing_and_frees_place() -> None:
    """Cancelling while awaiting the writer sends nothing and frees its slot."""
    engine = HandPlayedEngine(2, hold_writes=True)
    collie = await async_connect_over(engine)
    cancel_second = anyio.CancelScope()
    third_result: list[JSONValue] = []

    async def second_call() -> None:
        with cancel_second:
            await collie.call("config.explain", {})

    async def third_call() -> None:
        third_result.append(await collie.call("run.list", {"third": True}))

    async with anyio.create_task_group() as calls:
        calls.start_soon(collie.call, "run.list", _NO_PARAMS)
        await engine.until(lambda: engine.held == 1)
        calls.start_soon(second_call)
        await anyio.wait_all_tasks_blocked()
        calls.start_soon(third_call)
        await anyio.wait_all_tasks_blocked()
        cancel_second.cancel()
        await anyio.wait_all_tasks_blocked()
        engine.release()
        await engine.answer_once_sent(0, {"runs": []})
        await engine.answer_once_sent(1, {"runs": ["third"]})
    await collie.close()

    assert engine.methods() == ["run.list", "run.list"]
    assert third_result == [{"runs": ["third"]}]


@pytest.mark.anyio
async def test_races_normal_answer_and_engine_panicked_with_cancel() -> None:
    """Cancelled in-flight place frees once on normal answer or engine_panicked."""
    engine = HandPlayedEngine(1)
    collie = await async_connect_over(engine)
    cancel_first = anyio.CancelScope()
    cancel_second = anyio.CancelScope()
    answers: list[JSONValue] = []

    async def first() -> None:
        with cancel_first:
            await collie.call("run.list", {"n": 1})

    async def second() -> None:
        with cancel_second:
            await collie.call("run.list", {"n": 2})

    async def third() -> None:
        answers.append(await collie.call("config.explain", {}))

    async with anyio.create_task_group() as calls:
        calls.start_soon(first)
        await engine.until(lambda: len(engine.calls) == 1)
        calls.start_soon(second)
        await anyio.wait_all_tasks_blocked()
        cancel_first.cancel()
        await engine.until(lambda: "$/cancel" in engine.notified)
        await anyio.wait_all_tasks_blocked()
        assert len(engine.calls) == 1
        # Normal answer frees place once and sends second call.
        engine.answer(0, {"runs": []})
        await engine.until(lambda: len(engine.calls) == 2)
        calls.start_soon(third)
        await anyio.wait_all_tasks_blocked()
        cancel_second.cancel()
        await engine.until(lambda: engine.notified.count("$/cancel") == 2)
        await anyio.wait_all_tasks_blocked()
        assert len(engine.calls) == 2
        # engine_panicked frees place once and sends third call exactly once.
        engine.fail_call(
            1,
            {
                "code": -32000,
                "message": "engine panicked",
                "data": {
                    "code": "engine_panicked",
                    "group": "internal",
                    "retryable": False,
                },
            },
        )
        await engine.answer_once_sent(2, {"settings": []})
    await collie.close()

    assert engine.methods() == ["run.list", "run.list", "config.explain"]
    assert answers == [{"settings": []}]


@pytest.mark.anyio
@pytest.mark.parametrize(
    "anyio_backend",
    [pytest.param(("trio", {"clock": trio.testing.MockClock()}), id="trio")],
)
async def test_resend_keeps_wire_timeout_respects_new_cap_and_skips_effects() -> None:
    """Permitted resend keeps 600 ms under new cap; effect fails unsent."""
    clock = cast("trio.testing.MockClock", trio.lowlevel.current_clock())
    first = HandPlayedEngine(1)
    second = HandPlayedEngine(1)

    class _Owner:
        async def ended(self, end: TransportEnd) -> GoodfetchError:
            del end
            return CallCancelledError("ended")

        def notified(self, method: str, params: object) -> None:
            del method, params

        def serves(self, request: ServedRequest) -> bool:
            del request
            return False

    channel = Channel(
        first,
        _Owner(),
        {
            "too_many_calls": TooManyCallsError,
            "engine_panicked": EnginePanickedError,
        },
    )
    channel.cap_calls_in_flight(1)

    async def reopen() -> ByteStream:
        return second

    async def greet(call: Callable[[str, object], Awaitable[object]]) -> None:
        await call("hello", {"protocol_version": "0.1"})
        channel.cap_calls_in_flight(1)

    channel.relink_with(
        ChannelRelinking(
            resends=lambda method: method in {"page.goto", "run.list"},
            within=30.0,
            closing=lambda: False,
            reopen=reopen,
            greet=greet,
            gave_up=lambda cause: ConnectionLostError(f"gave up: {cause}"),
        )
    )

    results: list[object] = []
    effect_errors: list[GoodfetchError] = []

    async def call_goto() -> None:
        results.append(
            await channel.call(
                "page.goto",
                {"url": "https://example.test", "timeout": 1000},
                deadline=CallDeadline("timeout.navigation", 1000),
            )
        )

    async def call_second() -> None:
        results.append(await channel.call("run.list", {"after": True}))

    async with anyio.create_task_group() as calls:
        # Hold slot 1 with run.list; queue page.goto (1000 ms) + another run.list.
        calls.start_soon(channel.call, "run.list", _NO_PARAMS)
        await first.until(lambda: len(first.calls) == 1)
        calls.start_soon(call_goto)
        await anyio.wait_all_tasks_blocked()
        calls.start_soon(call_second)
        await anyio.wait_all_tasks_blocked()
        clock.jump(0.400)
        first.answer(0, {"runs": []})
        await first.until(lambda: len(first.calls) == 2)
        first_goto = cast("Mapping[str, object]", first.calls[1]["params"])
        assert first_goto["timeout"] == 600

        # Step 2: drop link after page.goto was dispatched; reconnect 250 ms later.
        await first.send_eof()
        await anyio.wait_all_tasks_blocked()
        clock.jump(0.250)
        await second.until(lambda: len(second.calls) == 1)
        # New cap of 1: only resent page.goto went out, still with timeout 600 ms.
        resent_goto = cast("Mapping[str, object]", second.calls[0]["params"])
        assert second.calls[0]["method"] == "page.goto"
        assert resent_goto["timeout"] == 600
        second.answer(0, {"ok": "goto"})
        await second.answer_once_sent(1, {"ok": "list"})

    # Verify a non-replayable effect fails with connection_lost and is not resent,
    # and too_many_calls is returned directly without retry.
    third = HandPlayedEngine(1)
    fourth = HandPlayedEngine(None)
    ch2 = Channel(third, _Owner(), {"too_many_calls": TooManyCallsError})
    ch2.cap_calls_in_flight(1)

    async def reopen2() -> ByteStream:
        return fourth

    async def greet2(call: Callable[[str, object], Awaitable[object]]) -> None:
        await call("hello", {"protocol_version": "0.1"})
        ch2.cap_calls_in_flight(None)

    ch2.relink_with(
        ChannelRelinking(
            resends=lambda method: method == "run.list",
            within=30.0,
            closing=lambda: False,
            reopen=reopen2,
            greet=greet2,
            gave_up=lambda cause: ConnectionLostError(f"gave up: {cause}"),
        )
    )
    async with anyio.create_task_group() as calls:
        calls.start_soon(_collect_effect, ch2, effect_errors)
        await third.until(lambda: len(third.calls) == 1)
        await third.send_eof()
        await anyio.wait_all_tasks_blocked()
        clock.jump(0.250)
        await anyio.wait_all_tasks_blocked()

    assert len(effect_errors) == 1
    assert effect_errors[0].code == "connection_lost"
    assert fourth.calls == []
    assert {"ok": "goto"} in results
    assert {"ok": "list"} in results


async def _collect_effect(channel: Channel, out: list[GoodfetchError]) -> None:
    out.append(await failure(channel.call("run.start", {})))


def test_sync_and_async_paths_handle_omitted_invalid_and_positive_timeouts() -> None:
    """Public sync/async paths validate invalid timeouts and accept valid ones."""
    engine = HandPlayedEngine(2)

    async def check_async() -> None:
        collie = await async_connect_over(engine)
        started = {
            "run_id": "01ke6p4ym0j8x3v5wq2rtbn7hc",
            "lifecycle": "running",
            "needs": "collie",
            "started_as": "new",
        }
        run = await answering(engine, 0, started, collie.start)
        page = await answering(
            engine, 1, {"page_id": "page-1", "session_id": "session-1"}, run.new_page
        )
        with pytest.raises(SettingInvalidError):
            await page.goto("https://bad.test/", timeout=timedelta(0))
        await answering(engine, 2, {}, lambda: page.goto("https://omitted.test/"))
        await answering(
            engine,
            3,
            {},
            lambda: page.goto(
                "https://positive.test/", timeout=timedelta(milliseconds=250)
            ),
        )
        assert "timeout" not in cast("Mapping[str, object]", engine.calls[2]["params"])
        assert cast("Mapping[str, object]", engine.calls[3]["params"])["timeout"] == 250

    anyio.run(check_async)

    sync_engine = HandPlayedEngine(2)
    with connect_over(sync_engine) as sync_collie:
        with pytest.raises(SettingInvalidError):
            sync_collie.start(timeout=timedelta(0))
        # Ensure too_many_calls is surfaced directly without retry on sync path too.
        with pytest.raises(TooManyCallsError):
            # Trigger too_many_calls by letting peer answer with it on call 0.
            sync_engine.set_cap(0)
            sync_collie.call("run.list", {})
        assert len(sync_engine.refused) == 1

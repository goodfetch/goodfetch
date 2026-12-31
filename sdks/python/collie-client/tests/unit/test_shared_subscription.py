"""The Connection's own Subscription, shared by a Session's listeners (ADR 0081).

The Collie tests play one shared Subscription on the Scripted engine, a
stalled listener losing its own events among them; these pin each
listener's own queue at the client's interface, which gives an event's
credit back as it takes it and past its bound ends its listener with
`listener_events_lost`, and cover what a script cannot show: a listener
leaving while others stay, the Subscription ending unasked, and the
warning the engine's falling behind logs. TypeScript's
`shared-subscription.test.ts` is its twin.
"""

from __future__ import annotations

import logging
from typing import TYPE_CHECKING

import anyio
import anyio.lowlevel
import pytest
from goodfetch_collie_client._framing import object_members
from goodfetch_collie_client._shared_subscription import SharedSubscription
from goodfetch_collie_client.generated.errors import (
    EnginePanickedError,
    ListenerEventsLostError,
)
from goodfetch_collie_client.host_logging import CLIENT_LOGGER
from goodfetch_collie_client.listeners import (
    EVENTS,
    MAX_LISTENER_QUEUE,
    Listening,
    Order,
    subscribe_published,
)
from pydantic import BaseModel

if TYPE_CHECKING:
    from collections.abc import Awaitable, Callable, Mapping

    from goodfetch_collie_client._relink import ResumableStream
    from goodfetch_collie_client.goodfetch_error import (
        BaseGoodfetchError,
        GoodfetchError,
    )
    from goodfetch_collie_client.handle import Subscription


class _Opened(BaseModel):
    page_id: str
    session_id: str


class _Engine:
    """A Connection whose calls stay in flight until answered or cancelled."""

    def __init__(self) -> None:
        self.sent: list[tuple[str, object]] = []
        self.subscribe_params: list[tuple[int, dict[str, object]]] = []
        self._next_id = 1
        self._subscription = 0
        self._pages = 0
        self._notified: dict[int, Callable[[str, object], None]] = {}
        self._answered: dict[int, anyio.Event] = {}
        self._errors: dict[int, GoodfetchError] = {}

    async def stream(
        self,
        method: str,
        params: Mapping[str, object],
        notified: Callable[[str, object], None] | None,
        *,
        sent: Callable[[int], None] | None = None,
        resume: ResumableStream | None = None,
    ) -> object:
        del resume
        call_id = self._next_id
        self._next_id += 1
        if method == "events.subscribe":
            self._subscription = call_id
            self.subscribe_params.append((call_id, dict(params)))
        self.sent.append((method, call_id))
        if notified is not None:
            self._notified[call_id] = notified
        answered = self._answered[call_id] = anyio.Event()
        if sent is not None:
            sent(call_id)
        try:
            await answered.wait()
        except anyio.get_cancelled_exc_class():
            self.sent.append(("$/cancel", call_id))
            raise
        error = self._errors.get(call_id)
        if error is not None:
            raise error
        return None

    async def stream_events(
        self,
        params: Mapping[str, object],
        notified: Callable[[str, object], None] | None,
        *,
        sent: Callable[[int], None] | None = None,
    ) -> object:
        return await self.stream("events.subscribe", params, notified, sent=sent)

    async def notify(self, method: str, params: Mapping[str, object]) -> None:
        self.sent.append((method, params.get("credits")))

    def answer(self, call_id: int, error: GoodfetchError | None = None) -> None:
        """Ends a call: it returns, or raises `error`."""
        if error is not None:
            self._errors[call_id] = error
        self._answered[call_id].set()

    def publish(self, *sessions: str) -> None:
        """Sends one page per Session named, `page-1` onwards, in one batch."""
        events: list[tuple[str, object]] = []
        for session in sessions:
            self._pages += 1
            page = {"page_id": f"page-{self._pages}", "session_id": session}
            events.append(("session.page", page))
        self.publish_events(*events)

    def publish_events(
        self, *events: tuple[str, object], call_id: int | None = None
    ) -> None:
        """Sends a batch on the latest (or named) `events.subscribe`."""
        batch = [{"event": name, "data": data} for name, data in events]
        target_id = self._subscription if call_id is None else call_id
        self._notified[target_id](EVENTS, {"events": batch})

    def credits(self) -> list[object]:
        """The credits granted so far, in order."""
        return [credits for method, credits in self.sent if method == "$/credit"]


class _Listeners:
    """Session listeners on one Connection's Subscription, and what they heard."""

    def __init__(
        self, engine: _Engine, listener_queue: int = MAX_LISTENER_QUEUE
    ) -> None:
        self._engine = engine
        self._shared = SharedSubscription(engine, listener_queue)
        self._order = Order()
        self.failures: list[Exception | BaseGoodfetchError] = []
        self.endings: list[BaseGoodfetchError] = []

    def listen(
        self,
        session: str,
        listener: Callable[[_Opened], Awaitable[None] | None],
        *,
        run_id: str | None = None,
    ) -> Subscription:
        def mine(data: object) -> bool:
            members = object_members(data)
            return members is not None and members.get("session_id") == session

        return subscribe_published(
            self._engine,
            self._shared,
            "session.on",
            {"session_id": session, "event": "page"},
            mine,
            Listening(
                "session.page",
                _Opened,
                listener,
                self.failures.append,
                self.endings.append,
            ),
            self._order,
            run_id=run_id,
        ).subscription()


async def _settled() -> None:
    for _ in range(20):
        await anyio.lowlevel.checkpoint()


@pytest.mark.covers("story:11-61", "story:11-62")
@pytest.mark.anyio
async def test_a_removed_listener_leaves_while_the_others_keep_the_subscription() -> (
    None
):
    """Its `on` alone is cancelled; the last to leave cancels the Subscription."""
    engine = _Engine()
    listeners = _Listeners(engine)
    stuck = anyio.Event()
    heard: list[str] = []

    blocked = listeners.listen("session-1", lambda _: stuck.wait())
    kept = listeners.listen("session-2", lambda opened: heard.append(opened.page_id))
    await _settled()
    engine.publish(*["session-1"] * 7, "session-2")
    await _settled()
    blocked.close()
    await _settled()
    kept.close()
    await _settled()
    stuck.set()

    assert heard == ["page-8"]
    assert engine.sent == [
        ("events.subscribe", 1),
        ("$/credit", 16),
        ("session.on", 2),
        ("session.on", 3),
        ("$/credit", 8),
        ("$/cancel", 2),
        ("$/cancel", 3),
        ("$/cancel", 1),
    ]
    assert listeners.failures == []
    assert listeners.endings == []


@pytest.mark.covers("story:11-63")
@pytest.mark.anyio
async def test_gives_a_stalled_listeners_events_back_as_its_own_queue_takes_them() -> (
    None
):
    """A stalled listener delays neither the stream's credits nor another's pages."""
    engine = _Engine()
    listeners = _Listeners(engine)
    stuck = anyio.Event()
    heard: list[str] = []

    listeners.listen("session-1", lambda _: stuck.wait())
    listeners.listen("session-2", lambda opened: heard.append(opened.page_id))
    await _settled()
    engine.publish(*["session-1"] * 16, "session-2")
    await _settled()

    assert engine.credits() == [16, 8, 8]
    assert heard == ["page-17"]
    assert listeners.endings == []


@pytest.mark.covers("story:11-63", "error:listener_events_lost")
@pytest.mark.anyio
async def test_removes_a_listener_whose_queue_is_full_once_it_got_what_it_held() -> (
    None
):
    """It ends with `listener_events_lost` naming how many it lost; the rest go on."""
    engine = _Engine()
    listeners = _Listeners(engine, listener_queue=3)
    stuck = anyio.Event()
    seen: list[str] = []
    heard: list[str] = []

    async def stalls(opened: _Opened) -> None:
        seen.append(opened.page_id)
        await stuck.wait()

    listeners.listen("session-1", stalls)
    listeners.listen("session-2", lambda opened: heard.append(opened.page_id))
    await _settled()
    engine.publish(*["session-1"] * 5)
    await _settled()
    engine.publish("session-1", "session-2")
    await _settled()
    sent_while_stalled = list(engine.sent)
    stuck.set()
    await _settled()

    assert heard == ["page-7"]
    assert ("$/cancel", 2) not in sent_while_stalled
    assert seen == ["page-1", "page-2", "page-3"]
    [ending] = listeners.endings
    assert isinstance(ending, ListenerEventsLostError)
    assert (ending.code, ending.details) == (
        "listener_events_lost",
        {"event": "session.page", "lost": 3},
    )
    assert ("$/cancel", 2) in engine.sent
    assert ("$/cancel", 1) not in engine.sent


@pytest.mark.covers("story:11-63")
@pytest.mark.anyio
async def test_a_listener_that_throws_leaves_while_the_others_keep_listening() -> None:
    """It is removed and its value hears why; the Subscription stays for the rest."""
    engine = _Engine()
    listeners = _Listeners(engine)
    bug = ValueError("the program's bug")
    heard: list[str] = []

    def throws(_: _Opened) -> None:
        raise bug

    listeners.listen("session-1", throws)
    kept = listeners.listen("session-1", lambda opened: heard.append(opened.page_id))
    await _settled()
    engine.publish("session-1")
    await _settled()
    engine.publish("session-1")
    await _settled()
    sent_while_kept = list(engine.sent)
    kept.close()
    await _settled()

    assert listeners.failures == [bug]
    assert heard == ["page-1", "page-2"]
    assert ("$/cancel", 2) in sent_while_kept
    assert ("$/cancel", 1) not in sent_while_kept


@pytest.mark.covers("story:11-62")
@pytest.mark.anyio
async def test_leaves_once_its_call_is_answered_and_still_delivers_what_it_took() -> (
    None
):
    """The engine ended `on`: the last listener cancels the Subscription."""
    engine = _Engine()
    listeners = _Listeners(engine)
    stuck = anyio.Event()
    heard: list[str] = []

    async def slow(opened: _Opened) -> None:
        await stuck.wait()
        heard.append(opened.page_id)

    listeners.listen("session-1", slow)
    await _settled()
    engine.publish("session-1", "session-1")
    await _settled()
    engine.answer(2)
    await _settled()
    stuck.set()
    await _settled()

    assert heard == ["page-1", "page-2"]
    assert engine.sent == [
        ("events.subscribe", 1),
        ("$/credit", 16),
        ("session.on", 2),
        ("$/cancel", 1),
    ]
    assert listeners.endings == []


@pytest.mark.covers("story:11-62")
@pytest.mark.anyio
async def test_ends_each_listener_with_the_error_that_ended_the_subscription() -> None:
    """Each value hears it; the next listener sends another Subscription."""
    engine = _Engine()
    listeners = _Listeners(engine)
    crash = EnginePanickedError("the engine's bug")

    listeners.listen("session-1", lambda _: None)
    listeners.listen("session-2", lambda _: None)
    await _settled()
    engine.answer(1, crash)
    await _settled()
    ended = list(engine.sent)
    listeners.listen("session-1", lambda _: None)
    await _settled()

    assert listeners.endings == [crash, crash]
    assert ended == [
        ("events.subscribe", 1),
        ("$/credit", 16),
        ("session.on", 2),
        ("session.on", 3),
        ("$/cancel", 2),
        ("$/cancel", 3),
    ]
    assert engine.sent[len(ended) :] == [
        ("events.subscribe", 4),
        ("$/credit", 16),
        ("session.on", 5),
    ]


@pytest.mark.covers("story:11-62")
@pytest.mark.anyio
async def test_logs_a_warning_when_the_engine_fell_behind(
    caplog: pytest.LogCaptureFixture,
) -> None:
    """The events before `events.resync` are gone, which nothing else says."""
    engine = _Engine()
    listeners = _Listeners(engine)
    listened = listeners.listen("session-1", lambda _: None)
    await _settled()

    with caplog.at_level(logging.WARNING, CLIENT_LOGGER):
        engine.publish_events(("events.resync", {}))
    listened.close()
    await _settled()

    [warned] = [record for record in caplog.records if record.name == CLIENT_LOGGER]
    assert warned.levelno == logging.WARNING
    assert listeners.endings == []


@pytest.mark.anyio
async def test_drains_held_events_when_subscription_ends_mid_drain() -> None:
    """Subscription end during drain delivers held events then listener_events_lost."""
    engine = _Engine()
    listeners = _Listeners(engine, listener_queue=2)
    stuck = anyio.Event()
    stalled_seen: list[str] = []
    fast_seen: list[str] = []

    async def stalled(opened: _Opened) -> None:
        stalled_seen.append(opened.page_id)
        if len(stalled_seen) == 1:
            await stuck.wait()

    listeners.listen("session-stalled", stalled)
    listeners.listen("session-fast", lambda opened: fast_seen.append(opened.page_id))
    await _settled()

    # Bound=2 -> 2 held, 2 lost for session-stalled; session-fast unaffected.
    engine.publish(
        "session-stalled",
        "session-fast",
        "session-stalled",
        "session-stalled",
        "session-fast",
        "session-stalled",
    )
    await _settled()
    assert fast_seen == ["page-2", "page-5"]
    assert stalled_seen == ["page-1"]

    # End events.subscribe (call 1) while stalled listener is still draining.
    engine.answer(1)
    await _settled()

    # Release stalled listener: drain page-3, then report listener_events_lost.
    stuck.set()
    await _settled()

    assert stalled_seen == ["page-1", "page-3"]
    [ending] = listeners.endings
    assert isinstance(ending, ListenerEventsLostError)
    assert ending.code == "listener_events_lost"
    assert ending.retryable is False
    assert ending.details == {"event": "session.page", "lost": 2}


@pytest.mark.anyio
async def test_mid_drain_close_and_callback_error_do_not_fire_spurious_ended() -> None:
    """Explicit close() or callback exception mid-drain suppresses ended(end_error)."""
    # Case 1: explicit close() while draining an erroring Subscription.
    engine = _Engine()
    listeners = _Listeners(engine, listener_queue=3)
    stuck = anyio.Event()
    seen: list[str] = []

    async def stalled(opened: _Opened) -> None:
        seen.append(opened.page_id)
        await stuck.wait()

    sub = listeners.listen("session-1", stalled)
    await _settled()
    engine.publish("session-1", "session-1")
    await _settled()
    assert seen == ["page-1"]

    crash = EnginePanickedError("engine went away")
    engine.answer(1, crash)
    await _settled()

    sub.close()
    stuck.set()
    await _settled()

    assert seen == ["page-1"]
    assert listeners.endings == []
    assert listeners.failures == []

    # Case 2: listener callback raises while draining an erroring Subscription.
    engine2 = _Engine()
    listeners2 = _Listeners(engine2, listener_queue=3)
    stuck2 = anyio.Event()
    boom = RuntimeError("callback boom")

    async def failing(opened: _Opened) -> None:
        del opened
        await stuck2.wait()
        raise boom

    listeners2.listen("session-1", failing)
    await _settled()
    engine2.publish("session-1", "session-1")
    await _settled()

    engine2.answer(1, crash)
    await _settled()

    stuck2.set()
    await _settled()

    assert listeners2.failures == [boom]
    assert listeners2.endings == []


@pytest.mark.anyio
async def test_keys_shared_subscription_by_optional_run_id() -> None:
    """Keeps global (`None`) local and isolates one Subscription per active Run ID."""
    engine = _Engine()
    listeners = _Listeners(engine)
    global_pages: list[str] = []
    run1_a_pages: list[str] = []
    run1_b_pages: list[str] = []
    run2_pages: list[str] = []

    sub_global = listeners.listen(
        "sess-global", lambda opened: global_pages.append(opened.page_id)
    )
    sub_run1_a = listeners.listen(
        "sess-r1-a",
        lambda opened: run1_a_pages.append(opened.page_id),
        run_id="run-1",
    )
    sub_run1_b = listeners.listen(
        "sess-r1-b",
        lambda opened: run1_b_pages.append(opened.page_id),
        run_id="run-1",
    )
    sub_run2 = listeners.listen(
        "sess-r2",
        lambda opened: run2_pages.append(opened.page_id),
        run_id="run-2",
    )
    await anyio.wait_all_tasks_blocked()
    await _settled()

    assert [params for _, params in engine.subscribe_params] == [
        {},
        {"run_id": "run-1"},
        {"run_id": "run-2"},
    ]
    global_id, run1_id, run2_id = (call_id for call_id, _ in engine.subscribe_params)

    # Deliver on each entry independently.
    engine.publish_events(
        ("session.page", {"page_id": "p-global", "session_id": "sess-global"}),
        ("session.page", {"page_id": "p-leaked", "session_id": "sess-r1-a"}),
        call_id=global_id,
    )
    engine.publish_events(
        ("session.page", {"page_id": "p-r1-a", "session_id": "sess-r1-a"}),
        ("session.page", {"page_id": "p-r1-b", "session_id": "sess-r1-b"}),
        call_id=run1_id,
    )
    engine.publish_events(
        ("session.page", {"page_id": "p-r2", "session_id": "sess-r2"}),
        call_id=run2_id,
    )
    await _settled()

    assert global_pages == ["p-global"]
    assert run1_a_pages == ["p-r1-a"]
    assert run1_b_pages == ["p-r1-b"]
    assert run2_pages == ["p-r2"]

    # Closing one run-1 reader keeps run-1 open; closing the second cancels ONLY run-1.
    sub_run1_a.close()
    await _settled()
    assert ("$/cancel", run1_id) not in engine.sent

    sub_run1_b.close()
    await _settled()
    assert ("$/cancel", run1_id) in engine.sent
    assert ("$/cancel", global_id) not in engine.sent
    assert ("$/cancel", run2_id) not in engine.sent

    sub_global.close()
    sub_run2.close()
    await _settled()
    assert ("$/cancel", global_id) in engine.sent
    assert ("$/cancel", run2_id) in engine.sent

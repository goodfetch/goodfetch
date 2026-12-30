"""A listener's subscription (ADR 0081).

Its `on` call is sent when `on` is called and stays in flight. A page's
events come on that call itself, in `$/events` batches, never more than the
credits granted; a Session's come on the Connection's own Subscription,
which every such listener shares (`_shared_subscription`), and its call only
arms the listener in the engine. The listener gets the events one at a
time, in order, and an awaitable it returns is awaited before the next. On
its own call, a credit goes back only once it settled, so a slow listener
slows a lossless producer; on the shared Subscription, its own queue takes
each event and gives its credit back at once, so a slow listener slows no
other, and one whose queue is full is removed once it got what it held,
with `listener_events_lost`. One that throws is removed: its call is
cancelled and its value hears the failure. Closing the value, or its Run,
stops its listeners: one running is cancelled and awaited, as in a task
group the value owns.

`on` and a `Subscription`'s `close()` are plain methods, so what they send
is written by a task of its own, which runs beside the program's tasks,
never in them: on asyncio a task of the running loop, on Trio a system
task. An `Order` keeps what they send in the order the program called, and
before every later call of the Run. TypeScript's `listeners.ts` is its twin.
"""

from __future__ import annotations

import asyncio
import contextvars
import functools
import inspect
import logging
import math
from dataclasses import dataclass
from typing import TYPE_CHECKING, Any, ClassVar, Generic, Protocol, TypeVar, cast

import anyio

from goodfetch_collie_client._framing import object_members
from goodfetch_collie_client._relink import ReadItems, ResumableStream, ResumedStream
from goodfetch_collie_client._rpc import whole_bound
from goodfetch_collie_client.caller import result_of
from goodfetch_collie_client.generated.connection import DEFAULT_MAX_LISTENER_QUEUE
from goodfetch_collie_client.generated.errors import ListenerEventsLostError
from goodfetch_collie_client.goodfetch_error import BaseGoodfetchError, GoodfetchError
from goodfetch_collie_client.handle import Subscription
from goodfetch_collie_client.host_logging import CLIENT_LOGGER

if TYPE_CHECKING:
    from collections.abc import Awaitable, Callable, Coroutine, Mapping

    from anyio.streams.memory import (
        MemoryObjectReceiveStream,
        MemoryObjectSendStream,
    )
    from pydantic import BaseModel

    from goodfetch_collie_client._opened import Opened
    from goodfetch_collie_client._shared_subscription import SharedSubscription
    from goodfetch_collie_client.handle import AsyncListener, AsyncOpens

    _Work = Callable[[], Coroutine[Any, Any, None]]

__all__ = ["MAX_LISTENER_QUEUE"]

_Model = TypeVar("_Model", bound="BaseModel")

CREDITS = 16
"""The credits granted once the call is sent: at most this many events wait."""

REGRANT = 8
"""How many events its listener gets through before as many are granted again."""

MAX_LISTENER_QUEUE = DEFAULT_MAX_LISTENER_QUEUE
"""How many events a listener of published events holds in its own queue.

When `max_listener_queue` is left out: as many as the engine holds for a
`page.on` call.
"""


def listener_queue_of(given: object) -> int:
    """`connect()`'s `max_listener_queue`, checked before anything is reached.

    Raises:
        SettingInvalidError: It is no whole number of 1 or more.
    """
    return whole_bound(
        given,
        key="max_listener_queue",
        fix=(
            "Pass max_listener_queue a whole number of 1 or more, or leave it out"
            f" for its default of {MAX_LISTENER_QUEUE}."
        ),
    )


EVENTS = "$/events"
"""The notification that carries a batch of the call's events."""

_running: set[asyncio.Task[None]] = set()
"""The subscriptions' asyncio tasks, held until they end: the loop holds them weakly."""

_heard_by: contextvars.ContextVar[object] = contextvars.ContextVar(
    "goodfetch_heard_by", default=None
)
"""The subscription whose listener the current code runs in, if any."""


class Streams(Protocol):
    """What a subscription sends its call through: its Connection."""

    async def stream(
        self,
        method: str,
        params: Mapping[str, object],
        notified: Callable[[str, object], None] | None,
        *,
        sent: Callable[[int], None] | None = None,
        resume: ResumableStream | None = None,
    ) -> object:
        """Sends `method`, whose notifications `notified` hears; awaits its answer.

        A call that hears none, `notified` `None`, may be sent again as it
        was once a dropped link is reached again (spec 606).
        """
        ...

    async def notify(self, method: str, params: Mapping[str, object]) -> None:
        """Sends the engine the notification `method`, such as `$/credit`."""
        ...


class Order:
    """The order of what a Run's program sends without awaiting it (ADR 0081).

    `on` and a `Subscription`'s `close()` each take a hold when the program
    calls them, wait for the hold before theirs, write their message, then
    set theirs; a call of the Run waits for the last hold first. So each
    reaches the engine in the order the program called, and before any
    later call, as TypeScript's, written at once, do.
    """

    def __init__(self) -> None:
        """Starts with nothing held."""
        self._last: anyio.Event | None = None

    def hold(self) -> tuple[anyio.Event | None, anyio.Event]:
        """A new hold, set once its taker wrote its message, and the one before."""
        previous, self._last = self._last, anyio.Event()
        return previous, self._last

    async def settled(self) -> None:
        """Waits until every hold taken so far is set."""
        last = self._last
        if last is None:
            return
        if not last.is_set():
            await last.wait()
        if self._last is last:
            self._last = None


class Regranting:
    """Counts the events a call's listeners settled: every `REGRANT`, as many are due.

    A page's call and the Connection's Subscription grant through it alike.
    """

    def __init__(self) -> None:
        """Has counted none."""
        self._settled = 0

    def settle(self) -> bool:
        """Counts one event settled; whether `REGRANT` credits are due again."""
        self._settled += 1
        if self._settled < REGRANT:
            return False
        self._settled = 0
        return True


@dataclass(frozen=True)
class Listening(Generic[_Model]):
    """What a subscription listens to, and what it tells its value."""

    event: str
    """The event its listener gets, such as `page.console`; others are skipped."""
    payload: type[_Model]
    """The model of the event's payload."""
    listener: AsyncListener[_Model]
    """The program's listener."""
    failed: Callable[[Exception | BaseGoodfetchError], None]
    """Hears, once, what the listener threw, after it was removed for it.

    `attempt_ended` included, whose class is outside `Exception` (ADR 0093).
    """
    ended: Callable[[BaseGoodfetchError], None]
    """Hears the error that ended the call unasked, such as `page_events_lost`.

    Or `attempt_ended`, whose class is outside `Exception` (ADR 0093).
    """
    opened: Opened | None = None
    """The values `event` opens, whose own events the call also carries, if any."""


@dataclass(frozen=True, eq=False)
class Reader:
    """What reads the Connection's Subscription for one listener."""

    takes: Callable[[str, object], bool]
    """Whether it takes an event, by name and data, such as a page of its Session."""
    take: Callable[[object], None]
    """Takes an event's data, into its listener's queue or lost.

    Its credit is already back.
    """
    ended: Callable[[GoodfetchError | None], None]
    """Hears that the Subscription ended unasked, which it no longer reads.

    With the error that ended it, if one did.
    """


class Subscribed(Protocol):
    """A subscription, as its value sees it, whatever its payload's model."""

    @property
    def ended(self) -> bool:
        """Whether its call ended and nothing more is delivered."""
        ...

    def subscription(self) -> Subscription:
        """The `Subscription` its program closes."""
        ...

    async def stop(self) -> None:
        """Stops it as its value closed: a running listener is cancelled and awaited."""
        ...


def subscribe(
    connection: Streams,
    method: str,
    params: Mapping[str, object],
    listening: Listening[_Model],
    order: Order,
) -> Subscribed:
    """Sends the call `method` and delivers its events to `listening`'s listener.

    It returns at once, on the program's own event loop: the call is sent
    by a task of its own, after every hold `order` had.

    Raises:
        RuntimeError: No asyncio or Trio loop runs on this thread.
    """
    spawn = spawner()
    subscribed = _Subscribed(connection, method, params, listening, order)
    spawn(subscribed.run)
    return subscribed


async def wait_for(hold: anyio.Event | None) -> None:
    """Waits until `hold` is set; at once for none."""
    if hold is not None and not hold.is_set():
        await hold.wait()


class _Subscribed(Generic[_Model]):
    """One subscription's call, its deliveries and its close."""

    _carries_events: ClassVar[bool] = True
    """Whether its call's own notifications carry its events."""

    def __init__(
        self,
        connection: Streams,
        method: str,
        params: Mapping[str, object],
        listening: Listening[_Model],
        order: Order,
    ) -> None:
        self._connection = connection
        self._method = method
        self._params = params
        self._listening = listening
        self._order = order
        self._previous, self._sent = order.hold()
        self._closed = False
        self._draining_end = False
        self._ended = False
        self._closing: tuple[anyio.Event | None, anyio.Event] | None = None
        self._close_asked = anyio.Event()
        self._id: int | None = None
        self._events: MemoryObjectSendStream[object] | None = None
        self._hearing: tuple[anyio.CancelScope, anyio.Event] | None = None

    @property
    def ended(self) -> bool:
        """Whether its call ended and nothing more is delivered."""
        return self._ended

    def subscription(self) -> Subscription:
        """The `Subscription` its program closes."""
        return Subscription(self.close)

    async def stop(self) -> None:
        """Stops it as its value closed: a running listener is cancelled and awaited.

        The engine ends its call with the value, so nothing is sent. A
        listener that closed its own value is not awaited: it awaits that
        close.
        """
        self._closed = True
        hearing = self._hearing
        if hearing is None or _heard_by.get() is self:
            return
        scope, heard = hearing
        scope.cancel()
        await heard.wait()

    def close(self) -> None:
        """Removes the listener: its call is cancelled, after every earlier hold."""
        if self._closed:
            return
        self._closed = True
        if not self._ended:
            self._closing = self._order.hold()
        self._close_asked.set()

    async def run(self) -> None:
        """Sends the call once its turn came, and delivers its events until it ends."""
        try:
            await wait_for(self._previous)
            if not self._closed:
                await self._listen()
        except (Exception, BaseGoodfetchError):
            # A spawned task has no caller to raise to.
            logging.getLogger(CLIENT_LOGGER).exception(
                "invariant: %s's subscription failed", self._method
            )
        finally:
            self._ended = True
            self._sent.set()
            await self._release_close()

    async def _release_close(self) -> None:
        """Sets the close's hold, after the one before it, with nothing left to send."""
        if self._closing is None:
            return
        previous, closed = self._closing
        with anyio.CancelScope(shield=True):
            await wait_for(previous)
        closed.set()

    async def _listen(self) -> None:
        send, receive = anyio.create_memory_object_stream[object](math.inf)
        self._events = send
        async with anyio.create_task_group() as group:
            group.start_soon(self._deliver, receive)
            with send:
                await self._call()
            # What the call carried before it ended is still delivered.
        self._events = None

    async def _call(self) -> None:
        written = anyio.Event()

        def sent(call_id: int) -> None:
            self._id = call_id
            written.set()

        async with anyio.create_task_group() as group:
            group.start_soon(self._grant_first, written)
            with anyio.CancelScope() as call:
                group.start_soon(self._cancel_when_closed, call)
                try:
                    await self._connection.stream(
                        self._method,
                        self._params,
                        self._notified if self._carries_events else None,
                        sent=sent,
                    )
                except BaseGoodfetchError as error:
                    if not self._closed and not self._draining_end:
                        self._on_call_error(error)
            group.cancel_scope.cancel()
        await self._called()
        self._sent.set()
        await self._release_close()

    def _on_call_error(self, error: BaseGoodfetchError) -> None:
        """Reports an arming or stream call failure when not already closed."""
        self._listening.ended(error)

    async def _called(self) -> None:
        """What runs once the call ended, before its close's hold is set."""

    async def _grant_first(self, written: anyio.Event) -> None:
        await written.wait()
        await self._grant(CREDITS)
        self._sent.set()

    async def _cancel_when_closed(self, call: anyio.CancelScope) -> None:
        await self._close_asked.wait()
        if self._closing is not None:
            await wait_for(self._closing[0])
        call.cancel()

    async def _grant(self, credits: int) -> None:
        if self._id is None:
            return
        # A grant cut short would leave half a line on the transport.
        with anyio.CancelScope(shield=True):
            await self._connection.notify(
                "$/credit", {"id": self._id, "credits": credits}
            )

    def _notified(self, method: str, params: object) -> None:
        """Queues a batch for delivery; it runs on the reading task, so never blocks."""
        events = self._events
        if method != EVENTS or self._closed or events is None:
            return
        try:
            events.send_nowait(params)
        except (anyio.ClosedResourceError, anyio.BrokenResourceError):
            # The call ended: nothing more is delivered.
            return

    async def _deliver(self, receive: MemoryObjectReceiveStream[object]) -> None:
        regranting = Regranting()
        opened = self._listening.opened
        with receive:
            async for batch in receive:
                for event, data in batch_of(batch):
                    if self._closed:
                        return
                    if event == self._listening.event:
                        if not await self._heard(data):
                            return
                    elif opened is not None and opened.takes(event):
                        await opened.deliver(event, data, self._run_listener)
                    if self._closed:
                        return
                    if regranting.settle():
                        await self._grant(REGRANT)

    async def _run_listener(self, call: Callable[[], Awaitable[None] | None]) -> bool:
        """Runs one listener under the stop scope; false once the call closed."""
        if self._closed:
            return False
        scope, heard = anyio.CancelScope(), anyio.Event()
        self._hearing = (scope, heard)
        by = _heard_by.set(self)
        try:
            with scope:
                returned = call()
                if inspect.isawaitable(returned):
                    await returned
        finally:
            _heard_by.reset(by)
            self._hearing = None
            heard.set()
        return not self._closed

    async def _heard(self, data: object) -> bool:
        """Gives one event's payload to the listener; false once it threw or closed."""
        payload = result_of(self._listening.payload, object_members(data) or {})
        try:
            return await self._run_listener(
                functools.partial(self._listening.listener, payload)
            )
        except (Exception, BaseGoodfetchError) as error:
            # `attempt_ended` included: a listener is no attempt (ADR 0093).
            self.close()
            self._listening.failed(error)
            return False


class OpenedEventWait(Generic[_Model]):
    """One-shot event wait whose matched event opens a live value (ADR 0081).

    Keeps its `page.on` stream alive after handing back the matched opened
    handle (such as an `AsyncWebSocket`) so that the handle's own events
    (`web_socket.*`) keep being delivered until the handle closes or its page
    or Run closes.
    """

    def __init__(
        self,
        connection: Streams,
        operation: str,
        params: Mapping[str, object],
        event: str,
        payload: type[_Model],
        opens: AsyncOpens[Any, Any],
        opened: Opened,
        *,
        predicate: Callable[[Any], Awaitable[bool] | bool] | None = None,
        on_armed: Callable[[], None] | None = None,
        ended_error: Callable[[Exception | BaseGoodfetchError], None],
    ) -> None:
        self._connection = connection
        self._operation = operation
        self._params = params
        self._event = event
        self._payload = payload
        self._opens = opens
        self._opened = opened
        self._predicate = predicate
        self._on_armed = on_armed
        self._ended_error = ended_error
        self._id: int | None = None
        self._events: MemoryObjectSendStream[object] | None = None
        self._closed = False
        self._ended = False
        self._close_asked = anyio.Event()
        self._matched = anyio.Event()
        self._handed_over = anyio.Event()
        self._finished = anyio.Event()
        self._hearing: tuple[anyio.CancelScope, anyio.Event] | None = None
        self._pred_scope: anyio.CancelScope | None = None
        self.found = False
        self.matched_value: Any = None
        self.stream_error: Exception | BaseGoodfetchError | None = None
        self.predicate_error: Exception | BaseGoodfetchError | None = None

    @property
    def ended(self) -> bool:
        """Whether its call ended and nothing more is delivered."""
        return self._ended

    def subscription(self) -> Subscription:
        """The `Subscription` cancelling this wait's stream."""
        return Subscription(self.close)

    def close(self) -> None:
        """Cancels the stream and releases any waiting caller."""
        if self._closed:
            return
        self._closed = True
        pred_scope = self._pred_scope
        if pred_scope is not None:
            pred_scope.cancel()
        self._close_asked.set()
        self._handed_over.set()
        self._matched.set()

    async def stop(self) -> None:
        """Stops the wait as its page or Run closes."""
        self.close()
        hearing = self._hearing
        if hearing is None or _heard_by.get() is self:
            return
        scope, heard = hearing
        scope.cancel()
        await heard.wait()

    async def wait_matched(self) -> None:
        """Waits until a match is found, an error occurs, or the stream ends."""
        await self._matched.wait()

    def hand_over(self) -> None:
        """Unblocks delivery of opened-value events after handing back the handle."""
        self._handed_over.set()

    async def wait_finished(self) -> None:
        """Waits until the background task has stopped and sent any `$/cancel`."""
        await self._finished.wait()

    async def run(self) -> None:
        """Drives the stream and delivery tasks until closed or ended."""
        try:
            await self._listen()
        except (Exception, BaseGoodfetchError):
            logging.getLogger(CLIENT_LOGGER).exception(
                "invariant: %s's opened-event wait failed", self._operation
            )
        finally:
            self._ended = True
            self._matched.set()
            self._finished.set()

    async def _listen(self) -> None:
        send, receive = anyio.create_memory_object_stream[object](math.inf)
        self._events = send
        try:
            async with anyio.create_task_group() as group:
                group.start_soon(self._deliver, receive)
                with send:
                    await self._call()
        finally:
            self._events = None

    async def _call(self) -> None:
        written = anyio.Event()

        def sent(call_id: int) -> None:
            self._id = call_id
            written.set()

        async with anyio.create_task_group() as group:
            with anyio.CancelScope() as call:
                group.start_soon(self._grant_first, written, call.cancel)
                group.start_soon(self._cancel_when_closed, call)
                try:
                    await self._connection.stream(
                        self._operation,
                        self._params,
                        self._notified,
                        sent=sent,
                    )
                except (Exception, BaseGoodfetchError) as error:
                    if not self.found and not self._closed:
                        if self.stream_error is None:
                            self.stream_error = error
                    elif self.found and not self._closed:
                        self._ended_error(error)
            group.cancel_scope.cancel()

    async def _grant_first(
        self, written: anyio.Event, cancel_call: Callable[[], None]
    ) -> None:
        try:
            await written.wait()
            await self._grant(CREDITS)
            if self._on_armed is not None:
                self._on_armed()
        except (Exception, BaseGoodfetchError) as error:
            if not self.found and not self._closed and self.stream_error is None:
                self.stream_error = error
            cancel_call()

    async def _cancel_when_closed(self, call: anyio.CancelScope) -> None:
        await self._close_asked.wait()
        call.cancel()

    async def _grant(self, credits: int) -> None:
        if self._id is None:
            return
        with anyio.CancelScope(shield=True):
            await self._connection.notify(
                "$/credit", {"id": self._id, "credits": credits}
            )

    def _notified(self, method: str, params: object) -> None:
        events = self._events
        if method != EVENTS or self._closed or events is None:
            return
        try:
            events.send_nowait(params)
        except (anyio.ClosedResourceError, anyio.BrokenResourceError):
            return

    async def _run_listener(self, call: Callable[[], Awaitable[None] | None]) -> bool:
        if self._closed:
            return False
        scope, heard = anyio.CancelScope(), anyio.Event()
        self._hearing = (scope, heard)
        by = _heard_by.set(self)
        try:
            with scope:
                returned = call()
                if inspect.isawaitable(returned):
                    await returned
        finally:
            _heard_by.reset(by)
            self._hearing = None
            heard.set()
        return not self._closed

    async def _deliver(self, receive: MemoryObjectReceiveStream[object]) -> None:
        regranting = Regranting()
        try:
            with receive:
                async for batch in receive:
                    for item_event, data in batch_of(batch):
                        if self._closed:
                            return
                        if not self.found:
                            if item_event == self._event:
                                model_val = result_of(
                                    self._payload, object_members(data) or {}
                                )
                                candidate: Any = self._opens.build(
                                    model_val, self._opened.open(model_val)
                                )
                                matched = True
                                if self._predicate is not None:
                                    with anyio.CancelScope() as pred_scope:
                                        self._pred_scope = pred_scope
                                        try:
                                            checked = self._predicate(candidate)
                                            if inspect.isawaitable(checked):
                                                checked = await checked
                                            matched = bool(checked)
                                        except (
                                            Exception,
                                            BaseGoodfetchError,
                                        ) as error:
                                            self.predicate_error = error
                                            self.close()
                                            return
                                        finally:
                                            self._pred_scope = None
                                    if pred_scope.cancelled_caught or self._closed:
                                        return
                                if matched:
                                    self.found = True
                                    self.matched_value = candidate
                                    self._matched.set()
                                    await self._handed_over.wait()
                                    if self._closed:
                                        return
                                    if regranting.settle():
                                        await self._grant(REGRANT)
                                    continue
                                self._opened.untrack(model_val)
                        elif self._opened.takes(item_event):
                            await self._opened.deliver(
                                item_event, data, self._run_listener
                            )
                            if self._opened.is_empty:
                                self.close()
                                return
                        if self._closed:
                            return
                        if regranting.settle():
                            await self._grant(REGRANT)
        except (Exception, BaseGoodfetchError) as error:
            if not self.found and not self._closed and self.stream_error is None:
                self.stream_error = error
            elif self.found and not self._closed:
                self._ended_error(error)
            self.close()
        finally:
            if not self.found:
                self._matched.set()


def subscribe_published(
    connection: Streams,
    shared: SharedSubscription,
    method: str,
    params: Mapping[str, object],
    mine: Callable[[object], bool],
    listening: Listening[_Model],
    order: Order,
    *,
    run_id: str | None = None,
) -> Subscribed:
    """Delivers to `listening`'s listener the events of `shared` that `mine` takes.

    It joins `shared`, the Connection's Subscription (keyed by `run_id`), first,
    so that the Subscription is in flight before the engine arms the listener,
    then sends the call `method`, which arms it. Like `subscribe`, it returns at
    once and sends after every hold `order` had. The listener's own queue
    holds at most `shared.listener_queue` events, the one it has included,
    and each event's credit is back as it takes it. Past that bound, it
    loses each event it would take until it got those it held, then it is
    removed, and `listening` hears `listener_events_lost` naming how many it
    lost.

    Raises:
        RuntimeError: No asyncio or Trio loop runs on this thread.
    """
    spawn = spawner()
    published = _Published(
        connection, shared, method, params, mine, listening, order, run_id=run_id
    )
    spawn(published.run)
    return published


class _Published(_Subscribed[_Model]):
    """A listener of events published on the Connection's Subscription.

    Its call carries no events and takes no credits: the Subscription's
    carry them, given back as its queue takes them. So it hears no
    notification of its own, and a reconnect sends it again as it was.
    """

    _carries_events: ClassVar[bool] = False

    def __init__(
        self,
        connection: Streams,
        shared: SharedSubscription,
        method: str,
        params: Mapping[str, object],
        mine: Callable[[object], bool],
        listening: Listening[_Model],
        order: Order,
        *,
        run_id: str | None = None,
    ) -> None:
        super().__init__(connection, method, params, listening, order)
        self._shared = shared
        self._run_id = run_id
        self._reader = Reader(
            takes=lambda event, data: event == listening.event and mine(data),
            take=self._take,
            ended=self._shared_ended,
        )
        self._taken: MemoryObjectSendStream[object] | None = None
        self._bound = shared.listener_queue
        self._held = 0
        """The events its queue holds, the one its listener has included."""
        self._lost = 0
        """The events it lost since its queue was full."""
        self._end_error: BaseGoodfetchError | None = None
        self._left = False

    async def _listen(self) -> None:
        # Unbounded here: `_take` counts what it holds against `_bound`.
        send, receive = anyio.create_memory_object_stream[object](math.inf)
        self._taken = send
        async with anyio.create_task_group() as group:
            group.start_soon(self._deliver_taken, receive)
            with send:
                try:
                    await self._shared.join(self._reader, run_id=self._run_id)
                    if not self._closed:
                        # It leaves as the call ends, before the close's hold is set.
                        await self._call()
                finally:
                    # Also when the call was never sent.
                    await self._called()
            # What it took before it left is still delivered.

    async def _called(self) -> None:
        """Leaves the Subscription; once: it does nothing when it already left."""
        if self._left:
            return
        await self._shared.leave(self._reader, run_id=self._run_id)
        self._left = True

    async def _grant_first(self, written: anyio.Event) -> None:
        await written.wait()
        self._sent.set()

    def _on_call_error(self, error: BaseGoodfetchError) -> None:
        """Defers an arming-call error until held events finish draining."""
        if self._held == 0:
            if self._lost > 0:
                self._lost_events()
            else:
                self._listening.ended(error)
            return
        self._draining_end = True
        self._end_error = error
        taken = self._taken
        if taken is not None:
            taken.close()

    def _take(self, data: object) -> None:
        """Queues one event's payload, or loses it past the bound.

        It runs on the reading task, so never blocks.
        """
        taken = self._taken
        if self._left or self._closed or self._draining_end or taken is None:
            return
        if self._lost > 0 or self._held >= self._bound:
            self._lost += 1
            return
        try:
            taken.send_nowait(data)
        except (anyio.ClosedResourceError, anyio.BrokenResourceError):
            # It stopped listening: nothing more is delivered.
            return
        self._held += 1

    def _shared_ended(self, error: GoodfetchError | None) -> None:
        """The Subscription ended unasked: drain held events before ending."""
        if self._closed or self._draining_end:
            return
        self._draining_end = True
        self._end_error = error
        taken = self._taken
        if taken is not None:
            taken.close()
        self._close_asked.set()
        if self._held == 0:
            if self._lost > 0:
                self._lost_events()
            else:
                self.close()
                if error is not None:
                    self._listening.ended(error)

    async def _deliver_taken(self, receive: MemoryObjectReceiveStream[object]) -> None:
        with receive:
            async for data in receive:
                try:
                    if not self._closed:
                        await self._heard(data)
                finally:
                    self._held -= 1
                if self._held == 0:
                    if self._lost > 0:
                        self._lost_events()
                    elif self._draining_end and not self._closed:
                        end_error = self._end_error
                        self.close()
                        if end_error is not None:
                            self._listening.ended(end_error)

    def _lost_events(self) -> None:
        """It got what it held once its queue was full: it goes, and hears why."""
        if self._closed:
            return
        self.close()
        event = self._listening.event
        self._listening.ended(
            ListenerEventsLostError(
                f"the listener of `{event}` held {self._bound} events, as many as"
                f" its queue takes, so it was removed and lost {self._lost} more",
                fix=(
                    "Make the listener return sooner, or raise connect()'s"
                    " max_listener_queue, then listen again with `on`."
                ),
                details={"event": event, "lost": self._lost},
            )
        )


def batch_of(params: object) -> list[tuple[str, object]]:
    """The events of a `$/events` batch, each its name and data."""
    return [(name, fields.get("data")) for name, fields in _events_in(params)]


def _events_in(params: object) -> list[tuple[str, dict[str, object]]]:
    """Each event of a `$/events` batch, its name and its members, in order."""
    members = object_members(params)
    events = None if members is None else members.get("events")
    if not isinstance(events, list):
        return []
    found: list[tuple[str, dict[str, object]]] = []
    for item in cast("list[object]", events):
        fields = object_members(item)
        name = None if fields is None else fields.get("event")
        if fields is not None and isinstance(name, str):
            found.append((name, fields))
    return found


class ResumedEvents(ResumedStream[dict[str, object]]):
    """`events.subscribe`, sent again after the last event it read (spec 606).

    As the engine instance that published that event, preserving `run_id` and
    other original params alongside `after` with the credits granted less the
    events received, so its readers lose no event. TypeScript's
    `stream.ts` / `resumed-stream.ts` are its twins.
    """

    def __init__(
        self,
        notified: Callable[[str, object], None] | None,
        engine_instance: Callable[[], str | None],
        *,
        base_params: Mapping[str, object] | None = None,
        initial_after: dict[str, object] | None = None,
    ) -> None:
        """Wraps `notified`; `engine_instance` names the engine instance reached."""
        preserved: dict[str, object] = (
            {}
            if base_params is None
            else {k: v for k, v in base_params.items() if k != "after"}
        )

        def read(method: str, params: object) -> ReadItems[dict[str, object]] | None:
            if method != EVENTS:
                return None
            positions = [fields.get("position") for _, fields in _events_in(params)]
            instance = engine_instance()
            last: dict[str, object] | None = (
                {"engine_instance": instance, "position": positions[-1]}
                if positions and instance is not None
                else None
            )
            return ReadItems(count=len(positions), last=last)

        def build_params(last: dict[str, object] | None) -> dict[str, object]:
            effective = last if last is not None else initial_after
            if effective is None:
                return {**preserved}
            return {**preserved, "after": effective}

        super().__init__(
            read=read,
            params=build_params,
            notified=notified,
        )


def spawner() -> Callable[[_Work], None]:
    """What runs work beside the running loop's tasks, with the caller's context.

    The work raises nothing: a task no caller awaits has nowhere to raise to.

    Raises:
        RuntimeError: No asyncio or Trio loop runs on this thread.
    """
    context = contextvars.copy_context()
    try:
        loop = asyncio.get_running_loop()
    except RuntimeError:
        return _trio_spawner(context)

    def spawn(work: _Work) -> None:
        task = loop.create_task(work(), context=context)
        _running.add(task)
        task.add_done_callback(_running.discard)

    return spawn


def _trio_spawner(context: contextvars.Context) -> Callable[[_Work], None]:
    """`spawner` under Trio, the other loop AnyIO runs on.

    Raises:
        RuntimeError: No Trio loop runs on this thread either.
    """
    try:
        # Imported only when no asyncio loop runs, so maybe under Trio.
        import trio

        trio.lowlevel.current_trio_token()
    except (ImportError, RuntimeError):
        message = (
            "on: no event loop runs on this thread; call it from asyncio or"
            " Trio code, or through the sync Collie"
        )
        raise RuntimeError(message) from None

    def spawn(work: _Work) -> None:
        trio.lowlevel.spawn_system_task(work, context=context)

    return spawn

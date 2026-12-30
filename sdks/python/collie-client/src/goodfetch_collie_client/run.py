"""A Run, always opened by its program (ADRs 0078 and 0102).

Its members are the catalog's, generated (ADR 0099): `finish()` ends it and
answers its Run report. Hand-written here is what no catalog entry gives:
its ID and how it started, read without a call, and `close()`, which frees
the value and, while the Run is still running, stops it as an abort by its
Client, resumable by its Run ID. Any other call on a closed Run, or on a
value it opened, fails with `closed`. A listener of a value that threw is
raised once as `listener_failed`, by the next call on that value or the
`close()` that closes it, which first stops the value's listeners, or
logged at error once the value is released first (ADR 0081).
TypeScript's `run.ts` is its twin.
"""

from __future__ import annotations

import functools
import inspect
import logging
import math
import os
import threading
import weakref
from dataclasses import dataclass
from typing import TYPE_CHECKING, Any, Generic, Literal, Protocol, TypeVar, cast

import anyio

from goodfetch_collie_client._file_saving import save_file
from goodfetch_collie_client._followed import PagedReading
from goodfetch_collie_client._framing import object_members
from goodfetch_collie_client._once import Once
from goodfetch_collie_client._opened import Opened
from goodfetch_collie_client._waiters_core import (
    wait_event_budget,
    wait_event_deadline_error,
)
from goodfetch_collie_client.caller import result_of
from goodfetch_collie_client.effect import (
    Effect,
    EffectResult,
    run_effect_async,
    run_effect_sync,
)
from goodfetch_collie_client.generated.errors import (
    CallCancelledError,
    ClosedError,
    ListenerFailedError,
)
from goodfetch_collie_client.generated.handles import AsyncRun as AsyncRunMembers
from goodfetch_collie_client.generated.handles import Run as RunMembers
from goodfetch_collie_client.generated.operations import (
    DEPRECATED_OPERATIONS,
    EXPERIMENTAL_OPERATIONS,
)
from goodfetch_collie_client.goodfetch_error import (
    BaseGoodfetchError,
    GoodfetchError,
    is_engine_reply_error,
    runtime_message,
)
from goodfetch_collie_client.handle import AsyncOpens, NotGiven, Subscription, not_given
from goodfetch_collie_client.host_logging import CLIENT_LOGGER
from goodfetch_collie_client.key_value_store import AsyncKeyValueStore, KeyValueStore
from goodfetch_collie_client.listeners import (
    CREDITS,
    EVENTS,
    REGRANT,
    Listening,
    OpenedEventWait,
    Order,
    Regranting,
    Streams,
    Subscribed,
    batch_of,
    spawner,
    subscribe,
    subscribe_published,
)
from goodfetch_collie_client.markers import warn_entry
from goodfetch_collie_client.portal import (
    LoopStopped,
    call_sync,
    close_sync,
    open_sequence,
)
from goodfetch_collie_client.sequence import AsyncSequence, Reading, Reads
from goodfetch_collie_client.waiters import AsyncExpectContext, ExpectContext

if TYPE_CHECKING:
    from collections.abc import Awaitable, Callable, Iterable, Mapping
    from collections.abc import Sequence as Items
    from datetime import timedelta
    from typing import Self

    from pydantic import BaseModel, JsonValue

    from goodfetch_collie_client._relink import ResumableStream
    from goodfetch_collie_client._shared_subscription import SharedSubscription
    from goodfetch_collie_client.connection import ClientConnection
    from goodfetch_collie_client.generated.models import (
        ConfigExplainParams,
        KeyValueStoreAttempt,
        ProjectSettings,
        RecordingSaved,
        RunId,
        RunProgress,
        RunStarted,
        SettingLimit,
        SettingsExplanation,
    )
    from goodfetch_collie_client.handle import (
        AsyncHandleHost,
        AsyncListener,
        AsyncOpenedEvents,
        HandleHost,
        Listener,
        Opens,
    )
    from goodfetch_collie_client.portal import PrivateLoop
    from goodfetch_collie_client.sequence import Sequence

__all__ = ["AsyncRun", "Run"]

_Id = TypeVar("_Id")
_ChildId = TypeVar("_ChildId")
_Model = TypeVar("_Model", bound="BaseModel")
_Result = TypeVar("_Result")
_Item = TypeVar("_Item")
_Page = TypeVar("_Page")
_Progress = TypeVar("_Progress", bound="RunProgress")

_logger = logging.getLogger(CLIENT_LOGGER)


class RunHost(Streams, Protocol):
    """What a Run reaches its engine through: its Connection."""

    async def call(
        self,
        operation: str,
        params: BaseModel,
        *,
        timeout_setting: str | None = None,
        on_dispatch: Callable[[], None] | None = None,
    ) -> object:
        """Sends one call and returns its result, as `AsyncHandleHost.call` does."""
        ...

    def timeout_setting(self, key: str) -> SettingLimit | None:
        """The timeout setting `key` resolved by the engine's `hello` result, if any."""
        ...

    async def raw(self, operation: str, params: Mapping[str, object]) -> JsonValue:
        """Sends the raw call `operation`, its params and result as on the wire."""
        ...

    def ensure_owner(self, operation: str | None = None) -> None:
        """Raises unless the opener's process and event loop make the call."""
        ...

    def reachable(self) -> bool:
        """Whether the Connection can still reach the engine."""
        ...

    def forget(self, run: AsyncRun) -> None:
        """Forgets a closed Run."""
        ...

    @property
    def published(self) -> SharedSubscription:
        """Its own Subscription, which the listeners of published events share."""
        ...


@dataclass(frozen=True)
class _Failure:
    """A listener that threw, which a call or a close raises once."""

    value: _ValueScope | None
    """The value it listened to, or none for the Run's own."""
    error: ListenerFailedError
    """What raises it."""


class _RunScope:
    """What a Run and the calls made through it share.

    Its ID, where it stands, and its listeners that failed.
    """

    def __init__(self, run_id: str) -> None:
        self.id = run_id
        self.state: Literal["running", "ended", "closed"] = "running"
        self.save_recording_on_end: Callable[[], Awaitable[object]] | None = None
        self.order = Order()
        """What `on` and a `Subscription`'s `close()` send, before any later call."""
        self._failures: list[_Failure] = []
        # A sync value's release runs on the program's thread, its listener
        # failures on the private loop's.
        self._lock = threading.Lock()
        self._listening: list[tuple[_ValueScope | None, Subscribed]] = []

    def listening(self, value: _ValueScope | None, subscribed: Subscribed) -> None:
        """Keeps `subscribed`, a listener of `value`, for that value's close to stop."""
        self._listening = [
            (held, kept) for held, kept in self._listening if not kept.ended
        ]
        self._listening.append((value, subscribed))

    async def stop_listeners(self, value: _ValueScope | None) -> None:
        """Stops the listeners of `value`, or under it, closed (ADR 0081).

        A listener running is cancelled and awaited, so none runs once the
        close returns; `value` none is the whole Run.
        """
        stopping = [kept for held, kept in self._listening if _within(held, value)]
        self._listening = [
            (held, kept) for held, kept in self._listening if not _within(held, value)
        ]
        for subscribed in stopping:
            await subscribed.stop()

    def failed(self, failure: _Failure) -> None:
        """Keeps `failure` for a call or close to raise, or logs it once released."""
        with self._lock:
            logged = failure.value is not None and failure.value.released
            if not logged:
                self._failures.append(failure)
        if logged:
            _log_failures([failure.error])

    def take_failures(
        self, which: Callable[[_Failure], bool]
    ) -> list[ListenerFailedError]:
        """Takes the failed listeners `which` picks."""
        with self._lock:
            released = self._take_released()
            taken = [failure for failure in self._failures if which(failure)]
            self._failures = [
                failure for failure in self._failures if not which(failure)
            ]
        _log_failures(released)
        return [failure.error for failure in taken]

    def take_first(
        self, which: Callable[[_Failure], bool]
    ) -> ListenerFailedError | None:
        """Takes the first failed listener `which` picks; others stay for later."""
        taken = None
        with self._lock:
            released = self._take_released()
            for index, failure in enumerate(self._failures):
                if which(failure):
                    del self._failures[index]
                    taken = failure.error
                    break
        _log_failures(released)
        return taken

    def _take_released(self) -> list[ListenerFailedError]:
        """Takes the failed listeners of released values; the lock is held."""
        released = [
            failure.error
            for failure in self._failures
            if failure.value is not None and failure.value.released
        ]
        if released:
            self._failures = [
                failure
                for failure in self._failures
                if failure.value is None or not failure.value.released
            ]
        return released

    def raise_failures_within(self, value: _ValueScope | None) -> None:
        """Raises the first failed listener of `value`, or under it, once it is closed.

        It logs the others, which no later call on a closed value could raise.

        Raises:
            ListenerFailedError: A listener of `value`, or of a value it
                opened or built, threw.
        """
        failures = self.take_failures(lambda failure: _within(failure.value, value))
        if failures:
            _log_failures(failures[1:])
            raise failures[0]

    def released(self, value: _ValueScope) -> None:
        """Logs the failed listeners of `value`, whose handle its program released.

        It runs as the handle's finalizer, maybe within a garbage collection
        on a thread that holds the lock, so it never waits for it: when the
        lock is held, the next call or close logs them.
        """
        value.released = True
        if not self._lock.acquire(blocking=False):
            return
        try:
            released = self._take_released()
        finally:
            self._lock.release()
        _log_failures(released)

    def ensure_open(self, operation: str) -> None:
        """Raises `closed` when the Run is closed.

        Raises:
            ClosedError: The Run is closed.
        """
        if self.state == "closed":
            raise self.closed_error(operation)

    def closed_error(self, operation: str) -> ClosedError:
        """The error a call on the closed Run fails with."""
        fix = "Start the Run again by its Run ID to reach it."
        message = runtime_message(
            f"the Run {self.id} is closed", operation=operation, fix=fix
        )
        return ClosedError(message, operation=operation, fix=fix)

    async def publish_recording(self) -> None:
        """Disarms and runs any armed automatic Response recording write once."""
        save_on_end = self.save_recording_on_end
        if save_on_end is None:
            return
        self.save_recording_on_end = None
        await save_on_end()

    async def publish_recording_on_failure(self) -> None:
        """Disarms and runs any armed recording write after a terminal Run failure.

        Preserves the Run's own error precedence by logging any write failure
        after `_save_on_end` reports its `RunWarning` best-effort (ADRs 0105
        and 0116).
        """
        save_on_end = self.save_recording_on_end
        if save_on_end is None:
            return
        self.save_recording_on_end = None
        try:
            await save_on_end()
        except Exception as write_error:
            _logger.warning(
                "Could not write Response recording after Run failure: %s",
                write_error,
            )


class _ValueScope:
    """A value a program holds under a Run: a Session, a page, or a Locator."""

    def __init__(self, parent: _ValueScope | None) -> None:
        self.parent = parent
        """The value that opened or built it, when the Run did not."""
        self.closed = False
        """Whether its program closed it."""
        self.closing: anyio.Event | None = None
        """Set once its `close` in flight ends."""
        self.watched = False
        """Whether its handle is watched for release, as a listener on it asks."""
        self.released = False
        """Whether its program released its handle.

        A listener of it that throws then is logged at once.
        """

    def is_closed(self) -> bool:
        """Whether it, or a value that opened or built it, is closed."""
        held: _ValueScope | None = self
        while held is not None:
            if held.closed:
                return True
            held = held.parent
        return False


def _within(value: _ValueScope | None, within: _ValueScope | None) -> bool:
    """Whether `value` is `within`, or a value `within` opened or built."""
    if within is None:
        return True
    held = value
    while held is not None:
        if held is within:
            return True
        held = held.parent
    return False


def _log_failures(errors: list[ListenerFailedError]) -> None:
    """Logs at error the failed listeners nothing can raise any more."""
    for error in errors:
        _logger.error("%s", error, exc_info=error)


class _RunnableReads(Reads[_Item], Protocol):
    """A `Reads` whose `run()` coroutine drives its underlying stream."""

    async def run(self) -> None: ...


class _AsyncHost(Generic[_Id]):
    """What a handle of ID `id` in a Run reaches the engine through (ADR 0078).

    Each call fails with `closed`, with no round trip, once the Run, the
    handle's `value` or a value above it is closed. The Run's own calls,
    which have no `value`, also read their answer, since a Run report says
    when the Run ended.
    """

    def __init__(
        self,
        connection: RunHost,
        run: _RunScope,
        value: _ValueScope | None,
        handle_id: _Id,
    ) -> None:
        self._connection = connection
        self.run = run
        self._value = value
        self._id = handle_id

    @property
    def id(self) -> _Id:
        """The ID each of the handle's calls carries."""
        return self._id

    @property
    def connection(self) -> ClientConnection:
        """The Connection this handle's calls and copies reach the engine through."""
        return cast("ClientConnection", self._connection)

    def _ensure_callable(self, operation: str) -> None:
        """Raises what stops a call on the value: a closed value, or a failed listener.

        The listener is one of the value or of a value that opened or built
        it, and is raised in place of the call, once.

        Raises:
            ClosedError: The Run, the value or a value above it is closed.
            ListenerFailedError: A listener of the value, or above it, threw.
        """
        self._connection.ensure_owner(operation)
        self.run.ensure_open(operation)
        value = self._value
        if value is not None and value.is_closed():
            fix = "Open another from its Run: a closed value never reopens."
            message = runtime_message(
                "the value it is called on is closed, or the one that opened it is",
                operation=operation,
                fix=fix,
            )
            raise ClosedError(message, operation=operation, fix=fix)
        failed = self.run.take_first(
            lambda failure: failure.value is not None and _within(value, failure.value)
        )
        if failed is not None:
            raise failed

    async def call(
        self,
        operation: str,
        params: BaseModel,
        *,
        timeout_setting: str | None = None,
        on_dispatch: Callable[[], None] | None = None,
    ) -> object:
        """Sends one call, unless the Run or value is closed, after what `on` sent."""
        return await self._sent(
            operation,
            functools.partial(
                self._connection.call,
                operation,
                params,
                timeout_setting=timeout_setting,
                on_dispatch=on_dispatch,
            ),
        )

    def expect_call(
        self,
        operation: str,
        params: BaseModel,
        transform: Callable[[object], _Result],
        *,
        timeout_setting: str | None = None,
    ) -> AsyncExpectContext[_Result]:
        """Returns an async context manager arming `operation` before its block runs."""

        async def start(on_armed: Callable[[], None]) -> _Result:
            raw = await self.call(
                operation,
                params,
                timeout_setting=timeout_setting,
                on_dispatch=on_armed,
            )
            return transform(raw)

        return AsyncExpectContext(start)

    async def wait_event(
        self,
        operation: str,
        params: BaseModel,
        event: str,
        payload: type[_Model],
        *,
        predicate: Callable[[Any], Awaitable[bool] | bool] | None = None,
        timeout: timedelta | NotGiven | None = not_given,
        opens: AsyncOpens[Any, Any] | None = None,
    ) -> object:
        """Arms `operation` and waits for one matching `event` payload."""
        return await self.wait_event_armed(
            operation,
            params,
            event,
            payload,
            predicate=predicate,
            timeout=timeout,
            opens=opens,
        )

    def expect_event(
        self,
        operation: str,
        params: BaseModel,
        event: str,
        payload: type[_Model],
        *,
        predicate: Callable[[Any], Awaitable[bool] | bool] | None = None,
        timeout: timedelta | NotGiven | None = not_given,
        opens: AsyncOpens[Any, Any] | None = None,
    ) -> AsyncExpectContext[object]:
        """Returns an async context manager arming a one-shot `operation` event wait."""
        # Validate timeout synchronously when expect_event() is called.
        wait_event_budget(timeout, self._connection.timeout_setting("timeout.wait"))

        async def start(on_armed: Callable[[], None]) -> object:
            return await self.wait_event_armed(
                operation,
                params,
                event,
                payload,
                predicate=predicate,
                timeout=timeout,
                opens=opens,
                on_armed=on_armed,
            )

        return AsyncExpectContext(start)

    async def wait_event_armed(
        self,
        operation: str,
        params: BaseModel,
        event: str,
        payload: type[_Model],
        *,
        predicate: Callable[[Any], Awaitable[bool] | bool] | None = None,
        timeout: timedelta | NotGiven | None = not_given,
        opens: AsyncOpens[Any, Any] | None = None,
        on_armed: Callable[[], None] | None = None,
    ) -> object:
        """Arms a one-shot event stream and cancels it after one match or timeout."""
        self._ensure_callable(operation)
        budget = wait_event_budget(
            timeout, self._connection.timeout_setting("timeout.wait")
        )
        await self.run.order.settled()

        wire = _wire(params)
        started_at = anyio.current_time()
        deadline = (
            float("inf")
            if budget is None
            else started_at + (cast("int", budget.value) / 1000)
        )
        if opens is not None:
            return await self._wait_opened_event(
                operation,
                wire,
                event,
                payload,
                opens,
                predicate=predicate,
                budget=budget,
                started_at=started_at,
                deadline=deadline,
                on_armed=on_armed,
            )

        send, receive = anyio.create_memory_object_stream[object](math.inf)
        sent_event = anyio.Event()
        call_id: int | None = None
        done = False
        found = False
        matched_value: Any = None
        stream_error: Exception | BaseGoodfetchError | None = None
        predicate_error: Exception | BaseGoodfetchError | None = None

        def on_sent(message_id: int) -> None:
            nonlocal call_id
            call_id = message_id
            sent_event.set()

        def on_notified(method: str, note_params: object) -> None:
            if method != EVENTS or done:
                return
            try:
                send.send_nowait(note_params)
            except (anyio.ClosedResourceError, anyio.BrokenResourceError):
                return

        async def grant_credits(credits: int) -> None:
            if call_id is None:
                return
            with anyio.CancelScope(shield=True):
                await self._connection.notify(
                    "$/credit", {"id": call_id, "credits": credits}
                )

        async def grant_first(cancel_group: Callable[[], None]) -> None:
            nonlocal stream_error
            try:
                await sent_event.wait()
                await grant_credits(CREDITS)
                if on_armed is not None:
                    on_armed()
            except (Exception, BaseGoodfetchError) as error:
                if not done and stream_error is None:
                    stream_error = error
                cancel_group()

        async def stream_task() -> None:
            nonlocal stream_error
            try:
                await self._connection.stream(
                    operation, wire, on_notified, sent=on_sent
                )
            except (Exception, BaseGoodfetchError) as error:
                if not done and stream_error is None:
                    stream_error = error
            finally:
                send.close()

        async def consume_task(cancel_group: Callable[[], None]) -> None:
            nonlocal done, found, matched_value, predicate_error, stream_error
            regranting = Regranting()
            try:
                with receive:
                    async for batch in receive:
                        for item_event, data in batch_of(batch):
                            if done:
                                return
                            if item_event == event:
                                model_val = result_of(
                                    payload, object_members(data) or {}
                                )
                                matched = True
                                if predicate is not None:
                                    try:
                                        checked = predicate(model_val)
                                        if inspect.isawaitable(checked):
                                            checked = await checked
                                        matched = bool(checked)
                                    except (Exception, BaseGoodfetchError) as error:
                                        done = True
                                        predicate_error = error
                                        cancel_group()
                                        return
                                if matched:
                                    done = True
                                    found = True
                                    matched_value = model_val
                                    cancel_group()
                                    return
                            if regranting.settle():
                                await grant_credits(REGRANT)
            except (Exception, BaseGoodfetchError) as error:
                if not done and stream_error is None:
                    stream_error = error
                cancel_group()
            finally:
                if not done:
                    cancel_group()

        with anyio.CancelScope(deadline=deadline) as timeout_scope:
            async with anyio.create_task_group() as group:
                group.start_soon(grant_first, group.cancel_scope.cancel)
                group.start_soon(stream_task)
                group.start_soon(consume_task, group.cancel_scope.cancel)

        if found:
            return matched_value
        if predicate_error is not None:
            raise predicate_error
        if timeout_scope.cancelled_caught and budget is not None:
            elapsed_ms = round((anyio.current_time() - started_at) * 1000)
            raise wait_event_deadline_error(budget, event, elapsed_ms)
        if stream_error is not None:
            raise stream_error
        raise self._event_closed_error(operation, event)

    async def _wait_opened_event(
        self,
        operation: str,
        wire: Mapping[str, object],
        event: str,
        payload: type[_Model],
        opens: AsyncOpens[Any, Any],
        *,
        predicate: Callable[[Any], Awaitable[bool] | bool] | None,
        budget: SettingLimit | None,
        started_at: float,
        deadline: float,
        on_armed: Callable[[], None] | None,
    ) -> object:
        """Waits for an event that opens a live value and keeps its stream alive."""
        run = self.run
        value_scope = self._value
        if value_scope is not None and not value_scope.watched:
            value_scope.watched = True
            weakref.finalize(self, run.released, value_scope).atexit = False

        def failed_event(cause: Exception | BaseGoodfetchError, thrower: str) -> None:
            error = ListenerFailedError(
                f"{operation}: the listener of `{thrower}` threw, so it was removed",
                fix="Fix the listener, then listen again with `on`.",
                details={"event": thrower},
            )
            error.__cause__ = cause
            run.failed(_Failure(value_scope, error))

        def ended_error(error: Exception | BaseGoodfetchError) -> None:
            if isinstance(error, CallCancelledError | ClosedError):
                return
            _logger.error(
                "%s: the listener of `%s` stopped", operation, event, exc_info=error
            )

        opened = Opened(opens.namespace, opens.id, failed_event)
        waiter = OpenedEventWait(
            self._connection,
            operation,
            wire,
            event,
            payload,
            opens,
            opened,
            predicate=predicate,
            on_armed=on_armed,
            ended_error=ended_error,
        )
        spawn = spawner()
        spawn(waiter.run)
        self.run.listening(self._value, waiter)

        with anyio.CancelScope(deadline=deadline) as timeout_scope:
            try:
                await waiter.wait_matched()
            except BaseException:
                waiter.close()
                with anyio.CancelScope(shield=True):
                    await waiter.wait_finished()
                raise

        if waiter.found and not timeout_scope.cancelled_caught:
            waiter.hand_over()
            return waiter.matched_value

        waiter.close()
        with anyio.CancelScope(shield=True):
            await waiter.wait_finished()
        if waiter.predicate_error is not None:
            raise waiter.predicate_error
        if timeout_scope.cancelled_caught and budget is not None:
            elapsed_ms = round((anyio.current_time() - started_at) * 1000)
            raise wait_event_deadline_error(budget, event, elapsed_ms)
        if waiter.stream_error is not None:
            raise waiter.stream_error
        raise self._event_closed_error(operation, event)

    @staticmethod
    def _event_closed_error(operation: str, event: str) -> ClosedError:
        fix = (
            "Open another page from its Session, or arm `wait_for_event` / "
            "`expect_event` before the event happens."
        )
        return ClosedError(
            runtime_message(
                f"the page closed before `{event}` arrived",
                operation=operation,
                fix=fix,
            ),
            operation=operation,
            fix=fix,
        )

    async def raw(self, operation: str, params: Mapping[str, object]) -> JsonValue:
        """Sends the raw call `operation`, unless the Run or value is closed."""
        return await self._sent(
            operation, functools.partial(self._connection.raw, operation, params)
        )

    async def _sent(
        self, operation: str, send: Callable[[], Awaitable[_Result]]
    ) -> _Result:
        """Sends `operation` through `send` after what `on` sent, unless refused.

        `_ensure_callable` refuses it: a closed value, or a failed listener.
        """
        self._ensure_callable(operation)
        await self.run.order.settled()
        is_end = self._value is None and operation in _ENDING_OPERATIONS
        try:
            result = await send()
        except BaseException as error:
            if is_end and _is_terminal_ending_error(error):
                await self.run.publish_recording_on_failure()
            raise
        if self._value is None and self.run.state == "running" and _says_ended(result):
            self.run.state = "ended"
        if is_end and _says_ended(result):
            await self.run.publish_recording()
        return result

    def read(
        self,
        operation: str,
        params: Mapping[str, object],
        item_of: Callable[[str, object], _Item | None],
        *,
        resume: ResumableStream | None = None,
    ) -> AsyncSequence[_Item]:
        """Sends the Sequence `operation`, after what came before, as an iterator.

        Raises:
            ClosedError: The Run, the value or a value above it is closed.
            ListenerFailedError: A listener of the value, or above it, threw.
            RuntimeError: No asyncio or Trio loop runs on this thread.
        """
        self._ensure_callable(operation)
        spawn = spawner()
        reading = Reading(
            self._connection,
            operation,
            params,
            item_of,
            self.run.order,
            resume=resume,
        )
        spawn(reading.run)
        return AsyncSequence(reading)

    def open_sequence(
        self,
        operation: str,
        build: Callable[[Streams, Order], _RunnableReads[_Item]],
    ) -> AsyncSequence[_Item]:
        """Opens a custom bidirectional sequence (such as `run.add_seeds`)."""
        self._ensure_callable(operation)
        spawn = spawner()
        reading = build(self._connection, self.run.order)
        spawn(reading.run)
        return AsyncSequence(reading)

    def child(self, id: _ChildId) -> AsyncHandleHost[_ChildId]:
        """The host of a handle this one opens or builds, whose calls carry `id`."""
        return self.child_host(id)

    def child_host(self, id: _ChildId) -> _AsyncHost[_ChildId]:
        """`child`, as this class: what the sync twin's `child` wraps."""
        return _AsyncHost(self._connection, self.run, _ValueScope(self._value), id)

    async def close(self, operation: str, params: BaseModel) -> None:
        """Closes the value through `operation`, its own `close`; idempotent.

        Once it closed the value, or waited for the close in flight, it
        raises the first failed listener of the value or of one under it.

        Raises:
            RuntimeError: The handle is the Run's, which closes through its
                own `close()`.
        """
        value = self._value
        if value is None:
            message = (
                "invariant: a Run closes through its own close(), never its host's"
            )
            raise RuntimeError(message)
        self._connection.ensure_owner(operation)
        waited = False
        while True:
            # What its Run or the value above it closed is closed with it,
            # and the engine holds it no more: nothing is left to send.
            if self.run.state == "closed" or value.is_closed():
                value.closed = True
                if waited:
                    self.run.raise_failures_within(value)
                return
            if value.closing is not None:
                await value.closing.wait()
                waited = True
                continue
            # A close the engine refuses, or that was never sent, closed
            # nothing: the next one sends again.
            closing = anyio.Event()
            value.closing = closing
            try:
                await self.run.order.settled()
                await self._connection.call(operation, params)
                value.closed = True
            finally:
                value.closing = None
                closing.set()
            await self.run.stop_listeners(value)
            self.run.raise_failures_within(value)
            return

    def listen(
        self,
        operation: str,
        params: BaseModel,
        event: str,
        payload: type[_Model],
        listener: AsyncListener[Any],
        opens: AsyncOpens[Any, Any] | None = None,
    ) -> Subscription:
        """Sends `operation`, whose `event`s `listener` gets, after what came before.

        Raises:
            ClosedError: The Run, the value or a value above it is closed.
            ListenerFailedError: A listener of the value, or above it, threw.
        """
        listening = self._listening(operation, event, payload, listener, opens)
        subscribed = subscribe(
            self._connection, operation, _wire(params), listening, self.run.order
        )
        self.run.listening(self._value, subscribed)
        return subscribed.subscription()

    def listen_published(
        self,
        operation: str,
        params: BaseModel,
        event: str,
        param: str,
        payload: type[_Model],
        listener: AsyncListener[_Model],
    ) -> Subscription:
        """Joins the Connection's Subscription, then sends `operation`, which arms it.

        `listener` gets each `event` whose payload names the handle by
        `param`, after what came before.

        Raises:
            ClosedError: The Run, the value or a value above it is closed.
            ListenerFailedError: A listener of the value, or above it, threw.
        """
        listening = self._listening(operation, event, payload, listener)
        wire = _wire(params)
        owner = wire.get(param)

        def mine(data: object) -> bool:
            members = object_members(data)
            return members is not None and members.get(param) == owner

        subscribed = subscribe_published(
            self._connection,
            self._connection.published,
            operation,
            wire,
            mine,
            listening,
            self.run.order,
            run_id=self.run.id,
        )
        self.run.listening(self._value, subscribed)
        return subscribed.subscription()

    def _listening(
        self,
        operation: str,
        event: str,
        payload: type[_Model],
        listener: AsyncListener[Any],
        opens: AsyncOpens[Any, Any] | None = None,
    ) -> Listening[_Model]:
        """What a listener of the value's `event` tells it, once the value is watched.

        Raises:
            ClosedError: The Run, the value or a value above it is closed.
            ListenerFailedError: A listener of the value, or above it, threw.
        """
        self._ensure_callable(operation)
        run = self.run
        value = self._value
        if value is not None and not value.watched:
            value.watched = True
            # The callback holds the scopes, never the host it watches.
            weakref.finalize(self, run.released, value).atexit = False

        def failed_event(cause: Exception | BaseGoodfetchError, thrower: str) -> None:
            error = ListenerFailedError(
                f"{operation}: the listener of `{thrower}` threw, so it was removed",
                fix="Fix the listener, then listen again with `on`.",
                details={"event": thrower},
            )
            error.__cause__ = cause
            run.failed(_Failure(value, error))

        def failed(cause: Exception | BaseGoodfetchError) -> None:
            failed_event(cause, event)

        def ended(error: BaseGoodfetchError) -> None:
            # A call its Connection's close cancelled, or that stopped as its
            # value closed, ended with everything else; any other error,
            # such as `page_events_lost`, ended this listener alone, and
            # nothing else would say so.
            if isinstance(error, CallCancelledError | ClosedError):
                return
            _logger.error(
                "%s: the listener of `%s` stopped", operation, event, exc_info=error
            )

        if opens is None:
            return Listening(event, payload, listener, failed, ended)

        opened = Opened(opens.namespace, opens.id, failed_event)

        def on_opened(opened_payload: _Model) -> Awaitable[None] | None:
            return listener(opens.build(opened_payload, opened.open(opened_payload)))

        return Listening(event, payload, on_opened, failed, ended, opened=opened)


def _wire(params: BaseModel) -> dict[str, object]:
    """`params` as the call sends them."""
    from goodfetch_collie_client._internal import wire_params

    return wire_params(params)


class _SyncHost(Generic[_Id]):
    """What a sync handle reaches its engine through: its async twin's host."""

    def __init__(self, loop: PrivateLoop, host: _AsyncHost[_Id]) -> None:
        self._loop = loop
        self._host = host

    @property
    def id(self) -> _Id:
        """The ID each of the handle's calls carries."""
        return self._host.id

    @property
    def connection(self) -> ClientConnection:
        """The Connection this handle's calls and copies reach the engine through."""
        return self._host.connection

    @property
    def loop(self) -> PrivateLoop:
        """The private loop that drives this handle's async calls and Run copies."""
        return self._loop

    def call(
        self,
        operation: str,
        params: BaseModel,
        *,
        timeout_setting: str | None = None,
        on_dispatch: Callable[[], None] | None = None,
    ) -> object:
        """Sends one call on the private loop and waits for its result."""
        return call_sync(
            self._loop,
            operation,
            functools.partial(
                self._host.call,
                operation,
                params,
                timeout_setting=timeout_setting,
                on_dispatch=on_dispatch,
            ),
            closed=self._host.run.closed_error,
        )

    def expect_call(
        self,
        operation: str,
        params: BaseModel,
        transform: Callable[[object], _Result],
        *,
        timeout_setting: str | None = None,
    ) -> ExpectContext[_Result]:
        """Returns a context manager that arms `operation` on the private loop."""

        def start(on_armed: Callable[[], None]) -> Awaitable[_Result]:
            async def call_and_transform() -> _Result:
                raw = await self._host.call(
                    operation,
                    params,
                    timeout_setting=timeout_setting,
                    on_dispatch=on_armed,
                )
                return transform(raw)

            return call_and_transform()

        return ExpectContext(
            self._loop,
            start,
            on_stopped=lambda: self._host.run.closed_error(operation),
        )

    def _adapt_sync_event_wait(
        self,
        predicate: Callable[[Any], bool] | None,
        opens: Opens[Any, Any] | None,
    ) -> tuple[
        Callable[[Any], Awaitable[bool]] | None,
        AsyncOpens[Any, Any] | None,
    ]:
        async_predicate: Callable[[Any], Awaitable[bool]] | None = None
        if predicate is not None:

            async def in_worker(candidate: object) -> bool:
                return await anyio.to_thread.run_sync(predicate, candidate)

            async_predicate = in_worker

        async_opens: AsyncOpens[Any, Any] | None = None
        if opens is not None:
            loop = self._loop

            def build(opened_payload: object, events: AsyncOpenedEvents) -> object:
                return opens.build(opened_payload, _SyncOpenedEvents(loop, events))

            async_opens = AsyncOpens(opens.namespace, opens.id, build)

        return async_predicate, async_opens

    def wait_event(
        self,
        operation: str,
        params: BaseModel,
        event: str,
        payload: type[_Model],
        *,
        predicate: Callable[[Any], bool] | None = None,
        timeout: timedelta | NotGiven | None = not_given,
        opens: Opens[Any, Any] | None = None,
    ) -> object:
        """Arms `operation` on the private loop and waits for one matching `event`."""
        async_predicate, async_opens = self._adapt_sync_event_wait(predicate, opens)
        try:
            return self._loop.call(
                functools.partial(
                    self._host.wait_event,
                    operation,
                    params,
                    event,
                    payload,
                    predicate=async_predicate,
                    timeout=timeout,
                    opens=async_opens,
                )
            )
        except LoopStopped:
            raise self._host.run.closed_error(operation) from None

    def expect_event(
        self,
        operation: str,
        params: BaseModel,
        event: str,
        payload: type[_Model],
        *,
        predicate: Callable[[Any], bool] | None = None,
        timeout: timedelta | NotGiven | None = not_given,
        opens: Opens[Any, Any] | None = None,
    ) -> ExpectContext[object]:
        """Returns a context manager arming a one-shot event wait on the loop."""
        # Validate timeout synchronously when expect_event() is called.
        wait_event_budget(
            timeout, self._host.connection.timeout_setting("timeout.wait")
        )
        async_predicate, async_opens = self._adapt_sync_event_wait(predicate, opens)

        def start(on_armed: Callable[[], None]) -> Awaitable[object]:
            return self._host.wait_event_armed(
                operation,
                params,
                event,
                payload,
                predicate=async_predicate,
                timeout=timeout,
                opens=async_opens,
                on_armed=on_armed,
            )

        return ExpectContext(
            self._loop,
            start,
            on_stopped=lambda: self._host.run.closed_error(operation),
        )

    def raw(self, operation: str, params: Mapping[str, object]) -> JsonValue:
        """Sends the raw call on the private loop and waits for its result."""
        return call_sync(
            self._loop,
            operation,
            functools.partial(self._host.raw, operation, params),
            closed=self._host.run.closed_error,
        )

    def read(
        self,
        operation: str,
        params: Mapping[str, object],
        item_of: Callable[[str, object], _Item | None],
    ) -> Sequence[_Item]:
        """Sends the Sequence `operation` on the private loop, as an iterator.

        Any thread may read the iterator.
        """
        return open_sequence(
            self._loop,
            operation,
            functools.partial(self._host.read, operation, params, item_of),
            closed=self._host.run.closed_error,
        )

    def child(self, id: _ChildId) -> HandleHost[_ChildId]:
        """The host of a handle this one opens or builds, whose calls carry `id`."""
        return _SyncHost(self._loop, self._host.child_host(id))

    def close(self, operation: str, params: BaseModel) -> None:
        """Closes the value through `operation`; idempotent."""
        close_sync(
            self._loop,
            functools.partial(self._host.close, operation, params),
        )

    def listen(
        self,
        operation: str,
        params: BaseModel,
        event: str,
        payload: type[_Model],
        listener: Listener[Any],
        opens: Opens[Any, Any] | None = None,
    ) -> Subscription:
        """Sends `operation` on the private loop; `listener` runs on a worker thread.

        Never on the loop's thread, which reads every call's answer
        (ADR 0081).
        """
        async_opens: AsyncOpens[Any, Any] | None = None
        if opens is not None:
            loop = self._loop

            def build(opened_payload: object, events: AsyncOpenedEvents) -> object:
                return opens.build(opened_payload, _SyncOpenedEvents(loop, events))

            async_opens = AsyncOpens(opens.namespace, opens.id, build)
        return self._on_loop(
            operation,
            listener,
            lambda in_worker: self._host.listen(
                operation, params, event, payload, in_worker, async_opens
            ),
        )

    def listen_published(
        self,
        operation: str,
        params: BaseModel,
        event: str,
        param: str,
        payload: type[_Model],
        listener: Listener[_Model],
    ) -> Subscription:
        """Registers the listener on the private loop; it runs on a worker thread."""
        return self._on_loop(
            operation,
            listener,
            lambda in_worker: self._host.listen_published(
                operation, params, event, param, payload, in_worker
            ),
        )

    def _on_loop(
        self,
        operation: str,
        listener: Listener[_Model],
        listen: Callable[[AsyncListener[_Model]], Subscription],
    ) -> Subscription:
        """Calls `listen` on the private loop with `listener` run on a worker thread."""

        def stopped() -> Subscription:
            # Its Connection closed the Run before stopping the loop.
            raise self._host.run.closed_error(operation) from None

        return _listen_on_loop(self._loop, listener, listen, on_stopped=stopped)


def _listen_on_loop(
    loop: PrivateLoop,
    listener: Listener[_Model],
    listen: Callable[[AsyncListener[_Model]], Subscription],
    *,
    on_stopped: Callable[[], Subscription],
) -> Subscription:
    """Calls `listen` on `loop` with `listener` run on a worker thread."""

    async def in_worker(heard: _Model) -> None:
        await anyio.to_thread.run_sync(listener, heard)

    async def listening() -> Subscription:
        return listen(in_worker)

    try:
        subscription = loop.call(listening)
    except LoopStopped:
        return on_stopped()

    def close() -> None:
        close_sync(loop, subscription.close)

    return Subscription(close)


class _SyncOpenedEvents:
    """Adapts an opened value's async events for sync listeners on worker threads."""

    def __init__(self, loop: PrivateLoop, events: AsyncOpenedEvents) -> None:
        self._loop = loop
        self._events = events

    def listen(
        self,
        event: str,
        payload: type[_Model],
        listener: Listener[_Model],
    ) -> Subscription:
        """Registers `listener` on the private loop; it runs on a worker thread."""
        return _listen_on_loop(
            self._loop,
            listener,
            lambda in_worker: self._events.listen(event, payload, in_worker),
            on_stopped=lambda: Subscription(lambda: None),
        )


_held: weakref.WeakKeyDictionary[AsyncRun, tuple[_AsyncHost[RunId], RunStarted]] = (
    weakref.WeakKeyDictionary()
)
"""Each async Run's host, which its sync twin's host wraps, and its start
answer, which its sync twin's reads answer from."""


class AsyncRun(AsyncRunMembers):
    """A Run of the async API."""

    def __init__(
        self,
        connection: RunHost,
        started: RunStarted,
        *,
        detached: bool = False,
        record_path: str | None = None,
    ) -> None:
        """Takes its Connection and the engine's answer to its start.

        A `detached` start's Run outlives its program (ADR 0102): closing its
        value then stops nothing.
        """
        scope = _RunScope(started.run_id.root)
        if started.lifecycle != "running":
            # A start that found its Run ended: closing it stops nothing.
            scope.state = "ended"
        host = _AsyncHost(connection, scope, None, started.run_id)
        super().__init__(host, started)
        _held[self] = (host, started)
        self._connection = connection
        self._scope = scope
        self._detached = detached
        self._closing = Once()
        self.key_value_store = AsyncKeyValueStore(host)
        """Its Key-value store (ADR 0103), whose writes commit at once."""
        conn = cast("ClientConnection", connection)
        if record_path is not None and conn.engine.kind != "attached":
            target = os.fspath(record_path)

            async def _save_on_end() -> RecordingSaved:
                from goodfetch_collie_client.generated.models import RecordingSaved

                try:
                    raw = await save_file(
                        conn,
                        "recording.save_as",
                        {"run_id": scope.id, "filename": os.path.basename(target)},
                        target,
                        call="save_recording",
                    )
                except Exception as write_error:
                    await _report_recording_write_failure(
                        conn, scope.id, target, write_error
                    )
                    raise
                return result_of(RecordingSaved, raw)

            scope.save_recording_on_end = _save_on_end

    @property
    def id(self) -> str:
        """Its Run ID."""
        return self._scope.id

    async def save_recording(self, path: str | os.PathLike[str]) -> RecordingSaved:
        """Saves a Run's recorded Response recording to `path`.

        Saves a Run's recorded Response recording as a WARC 1.1 file, whole or
        not at all (ADRs 0105 and 0116). An Attached engine given the program's
        path writes it through a hidden temporary file beside it, synced and
        renamed over it, creating missing folders and replacing a file there;
        any other engine writes nothing on its own machine and sends the file in
        `$/chunk` notifications of at most 64 KiB, one per credit granted with
        `$/credit`, for the SDK to write. A Run that recorded no responses
        raises `recording_invalid`. Before replacement, a path that cannot be
        written raises `path_not_writable` and full or failing storage
        `file_write_failed`, leaving the path as it was; if folder
        synchronization fails after replacement, raises `file_write_failed`
        with `replaced: true` and `durability: "uncertain"`.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_entry("recording.save_as", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
        self._connection.ensure_owner("recording.save_as")
        self._scope.ensure_open("recording.save_as")
        target = os.fspath(path)
        raw = await save_file(
            cast("ClientConnection", self._connection),
            "recording.save_as",
            {"run_id": self._scope.id, "filename": os.path.basename(target)},
            target,
            call="save_recording",
        )
        from goodfetch_collie_client.generated.models import RecordingSaved

        return result_of(RecordingSaved, raw)

    def _attempt_key_value_store(
        self, attempt: KeyValueStoreAttempt
    ) -> AsyncKeyValueStore:
        """Its Key-value store bound to `attempt`, whose writes are staged with it.

        For a Product's own Run whose handlers have attempts, such as
        Foxhound's crawl Run.
        """
        return AsyncKeyValueStore(_held[self][0], attempt)

    def _read(
        self,
        operation: str,
        params: Mapping[str, object],
        item_of: Callable[[str, object], _Item | None],
        *,
        resume: ResumableStream | None = None,
    ) -> AsyncSequence[_Item]:
        """Sends the Sequence `operation` on the Run, read with `async for`.

        For a Product's own Run, such as Foxhound's crawl Run, whose reads,
        such as `run.records`, the Collie client package does not generate.

        Raises:
            ClosedError: The Run is closed; nothing is sent.
            RuntimeError: No asyncio or Trio loop runs on this thread.
        """
        return _held[self][0].read(operation, params, item_of, resume=resume)

    def _open_sequence(
        self,
        operation: str,
        build: Callable[[Streams, Order], _RunnableReads[_Item]],
    ) -> AsyncSequence[_Item]:
        """Opens a custom sequence `operation` on the Run (such as `run.add_seeds`)."""
        return _held[self][0].open_sequence(operation, build)

    async def explain_settings(
        self, keys: Iterable[str] | None = None
    ) -> SettingsExplanation:
        """What the Run runs with (ADR 0083), as `config explain` shows it.

        Shows each setting's effective value, the layer that set it and the
        layer that locked it, from the built-in defaults, the Operator policy,
        user configuration, the project configuration given and the run layer:
        the Connection's own settings with the run values given over them, a
        live Run's as it opened when `run_id` names one, or an open Session's
        over its Run's and Connection's when `session_id` names one; and lists
        the keys only the other Product honours as that Product's.

        It names this Run's ID, so it explains each setting under `keys`, each
        a key or a prefix of keys such as `timeout`, every one when left out,
        with the value the Run opened with and the origin that set it: its own
        `settings` over its Connection's. A Run that is no longer live fails
        with `run_not_found`, and a closed Run's value with `closed`.
        """
        from goodfetch_collie_client.generated.models import SettingsExplanation

        params = explain_params(keys, run_id=self.id)
        return result_of(
            SettingsExplanation, await self._host.call("config.explain", params)
        )

    async def effect(
        self,
        key: str,
        body: Callable[[Effect], Awaitable[_Result]],
        *,
        repeatable: bool = False,
    ) -> EffectResult[_Result]:
        """Undeclared calls run again whenever the code runs again (ADR 0003).

        Name the Run with a fixed Run ID when declaring Effects so a restart
        finds them in the Effect journal.

        Declares an Effect (ADR 0106): writes its entry in the Run's Effect
        journal before its body starts and answers `perform` with the entry and
        an `idempotency_key`, or the journal's answer, `journal` with the
        output an earlier attempt or start returned or `reconciled` after a
        person's "it happened", when the body must not run. An uncertain Effect
        raises `effect_uncertain`; a key declared again in one attempt while
        its body runs or after its answer raises `effect_key_reused`; across
        attempts of one namespace, the call waits until a body still running
        under its key is judged. Called by the SDKs' `run.effect` only.

        Records how an Effect's body ended (ADR 0106), judged by whether the
        engine sent anything for it: a body that returned a value the Effect
        journal keeps is `done` and never runs again; one that did not, with
        nothing sent or repeatable, is `dropped`, and runs at its next
        declaration; one that sent something and is not repeatable is
        `uncertain` until a person reconciles it. A returned value larger than
        `effect.output.max_size` with nothing sent raises
        `effect_output_invalid`. Called by the SDKs' `run.effect` only.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        return await run_effect_async(
            self._host.call, self.id, key, body, repeatable=repeatable
        )

    def progress(self) -> AsyncSequence[RunProgress]:
        """The Run's progress (`run.progress`, ADR 0102), read with `async for`.

        Reads a Run's progress: what it does and why it waits. Without `after`, it
        answers at once; given `after`, the position of the value the reader last
        read, it waits for a change and answers the latest value, so values in
        between are coalesced. The value whose `last` is true ends the sequence: the
        Run ended, and its `lifecycle` and `stop_reason` say how, or no engine works
        it (`writer: none`) until a start with its Run ID resumes it. A Run another
        engine works is read through that engine, the owner the Run index names, and
        one no engine works from its committed state; a read never takes the Run's
        writer lock. A Run ID the Run index does not list fails with
        `run_not_found`.

        Experimental: outside semver until it is promoted (ADR 0030).

        Its first read, without `after`, is sent when it is called; each next
        one is sent once the program reads the value before it, with that
        value's `position` as `after`, so values it did not read in time
        coalesce. Leaving an `async with` block, `aclose()`, `close()`
        or releasing it cancel its read at once.

        Raises:
            ClosedError: The Run is closed; nothing is sent.
            RuntimeError: No asyncio or Trio loop runs on this thread.
        """
        from goodfetch_collie_client.generated.models import RunProgress

        return self._progress(RunProgress)

    def _progress(self, model: type[_Progress]) -> AsyncSequence[_Progress]:
        """The Run's progress, each value read as `model`.

        For a Product's own Run whose progress carries its own parts, such
        as Foxhound's crawl Run (ADR 0120).
        """
        warn_entry("run.progress", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
        host = self._host

        async def read(after: int | None) -> _Progress:
            from goodfetch_collie_client.generated.models import RunProgressParams

            params = RunProgressParams(run_id=host.id)
            if after is not None:
                params.after = after
            return result_of(model, await host.call("run.progress", params))

        return self._paged(
            "run.progress",
            read,
            items=lambda value: (value,),
            position=lambda value: value.position,
            last=lambda value: value.last,
        )

    def _paged(
        self,
        operation: str,
        read: Callable[[int | None], Awaitable[_Page]],
        *,
        items: Callable[[_Page], Items[_Item]],
        position: Callable[[_Page], int],
        last: Callable[[_Page], bool],
        credits: int = 1,
        regrant: int = 1,
    ) -> AsyncSequence[_Item]:
        """A paged or followed read of `operation` on the Run, read with `async for`.

        `read` sends one read after a position; its first is sent at once,
        and each next one while the program has credit left, `credits` items
        at first and as many again each `regrant` items it reads.

        Raises:
            ClosedError: The Run is closed; nothing is sent.
            RuntimeError: No asyncio or Trio loop runs on this thread.
        """
        self._connection.ensure_owner(operation)
        self._scope.ensure_open(operation)
        reading = PagedReading(
            read,
            items=items,
            position=position,
            last=last,
            credits=credits,
            regrant=regrant,
        )
        spawner()(reading.run)
        return AsyncSequence(reading)

    async def close(self) -> None:
        """Leaving the scope or `close()` stops the Run with a Checkpoint.

        `finish()` ends it. Closing is idempotent.

        A Run still running is stopped with `run.abort`, resumable by its Run
        ID, and the Run report it answers is not returned; one no longer
        running, or started `detached`, which outlives its program, is
        closed with nothing sent.

        Stops a Run at its next safe point, `stopped` and `incomplete`: no attempt in
        flight commits, and its work items return to pending. Answers its Run
        report; an ended Run's report is answered as it is. A Run whose engine died
        is stopped by this engine, which takes its writer role at the next run
        epoch; a Run another engine writes is stopped by that engine, the owner the
        Run index names.

        Experimental: outside semver until it is promoted (ADR 0030).

        Raises:
            ListenerFailedError: A listener of the Run, or of a value it
                opened, threw; it is raised once the Run is closed.
        """
        self._connection.ensure_owner("run.abort")
        warn_entry("run.abort", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
        await self._closing.run(self._close)
        self._scope.raise_failures_within(None)

    async def _close(self) -> None:
        was = self._scope.state
        self._scope.state = "closed"
        try:
            await self._scope.order.settled()
            if self._detached:
                return
            if was == "ended":
                if self._connection.reachable():
                    await self._scope.publish_recording()
                return
            if was == "running" and self._connection.reachable():
                try:
                    from goodfetch_collie_client.generated.models import (
                        RunAbortParams,
                        RunId,
                    )

                    result = await self._connection.call(
                        "run.abort", RunAbortParams(run_id=RunId(self.id))
                    )
                except BaseException as error:
                    if _is_terminal_ending_error(error):
                        await self._scope.publish_recording_on_failure()
                    raise
                if _says_ended(result):
                    await self._scope.publish_recording()
        finally:
            self._connection.forget(self)
            await self._scope.stop_listeners(None)

    async def __aenter__(self) -> Self:
        """Holds the Run for an `async with` block, which closes it."""
        return self

    async def __aexit__(self, *_: object) -> None:
        """Closes the Run, shielded so exiting on cancellation still aborts it."""
        with anyio.CancelScope(shield=True):
            await self.close()


def explain_params(
    keys: Iterable[str] | None,
    *,
    run_id: str | None = None,
    project: ProjectSettings | None = None,
) -> ConfigExplainParams:
    """`config.explain`'s params, for the Run `run_id` or else the Connection.

    `project` is the project file the Connection read (ADR 0083). `keys`,
    `run_id` and `project` each stay off the wire when left out.
    """
    from goodfetch_collie_client.generated.models import ConfigExplainParams

    params = ConfigExplainParams()
    if run_id is not None:
        params.run_id = run_id
    if keys is not None:
        params.keys = list(keys)
    if project is not None:
        params.project = project
    return params


_ENDING_OPERATIONS = frozenset(
    {"run.finish", "run.stop", "run.abort", "run.report", "crawl.serve"}
)

_NON_TERMINAL_ENDING_CODES = frozenset(
    {
        "deadline_exceeded",
        "call_cancelled",
        "connection_lost",
        "closed",
        "engine_exited",
        "connection_overloaded",
        "too_many_calls",
        "run_in_use",
        "run_busy",
        "run_conflict",
        "run_not_found",
        "run_interrupted",
        "run_state_unavailable",
        "run_moved",
        "token_not_authorized",
        "invalid_params",
        "setting_invalid",
        "setting_not_applicable",
    }
)


def _is_terminal_ending_error(error: BaseException) -> bool:
    """Whether an ending-call error confirms Run Lifecycle termination (ADR 0102)."""
    if not isinstance(error, BaseGoodfetchError) or not is_engine_reply_error(error):
        return False
    return error.code == "run_ended" or error.code not in _NON_TERMINAL_ENDING_CODES


def _says_ended(result: object) -> bool:
    """Whether `result` is an answer that says its Run is no longer running."""
    members = object_members(result)
    if members is None:
        return False
    lifecycle = members.get("lifecycle")
    return lifecycle is not None and lifecycle != "running"


class Run(RunMembers):
    """A Run of the sync API, which any number of threads may share."""

    def __init__(self, loop: PrivateLoop, run: AsyncRun) -> None:
        """Takes its Connection's private loop and the Run it drives there."""
        async_host, started = _held[run]
        host = _SyncHost(loop, async_host)
        super().__init__(host, started)
        self._loop = loop
        self._run = run
        self.key_value_store = KeyValueStore(host)
        """Its Key-value store (ADR 0103), whose writes commit at once."""
        self._attempt_key_value_store = functools.partial(KeyValueStore, host)
        """Opens its Key-value store bound to an attempt, whose writes are staged.

        For a Product's own Run whose handlers have attempts, such as
        Foxhound's crawl Run. It holds the host alone, never the Run.
        """

    @property
    def id(self) -> str:
        """Its Run ID."""
        return self._run.id

    def save_recording(self, path: str | os.PathLike[str]) -> RecordingSaved:
        """Saves a Run's recorded Response recording to `path`.

        Saves a Run's recorded Response recording as a WARC 1.1 file, whole or
        not at all (ADRs 0105 and 0116). An Attached engine given the program's
        path writes it through a hidden temporary file beside it, synced and
        renamed over it, creating missing folders and replacing a file there;
        any other engine writes nothing on its own machine and sends the file in
        `$/chunk` notifications of at most 64 KiB, one per credit granted with
        `$/credit`, for the SDK to write. A Run that recorded no responses
        raises `recording_invalid`. Before replacement, a path that cannot be
        written raises `path_not_writable` and full or failing storage
        `file_write_failed`, leaving the path as it was; if folder
        synchronization fails after replacement, raises `file_write_failed`
        with `replaced: true` and `durability: "uncertain"`.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        scope = _held[self._run][0].run
        return call_sync(
            self._loop,
            "recording.save_as",
            functools.partial(self._run.save_recording, path),
            closed=scope.closed_error,
        )

    def explain_settings(
        self, keys: Iterable[str] | None = None
    ) -> SettingsExplanation:
        """What the Run runs with, as `AsyncRun.explain_settings` says.

        Shows each setting's effective value, the layer that set it and the
        layer that locked it, from the built-in defaults, the Operator policy,
        user configuration, the project configuration given and the run layer:
        the Connection's own settings with the run values given over them, a
        live Run's as it opened when `run_id` names one, or an open Session's
        over its Run's and Connection's when `session_id` names one; and lists
        the keys only the other Product honours as that Product's.
        """
        from goodfetch_collie_client.generated.models import SettingsExplanation

        params = explain_params(keys, run_id=self.id)
        return result_of(SettingsExplanation, self._host.call("config.explain", params))

    def effect(
        self,
        key: str,
        body: Callable[[Effect], _Result],
        *,
        repeatable: bool = False,
    ) -> EffectResult[_Result]:
        """Undeclared calls run again whenever the code runs again (ADR 0003).

        Name the Run with a fixed Run ID when declaring Effects so a restart
        finds them in the Effect journal.

        Declares an Effect (ADR 0106): writes its entry in the Run's Effect
        journal before its body starts and answers `perform` with the entry and
        an `idempotency_key`, or the journal's answer, `journal` with the
        output an earlier attempt or start returned or `reconciled` after a
        person's "it happened", when the body must not run. An uncertain Effect
        raises `effect_uncertain`; a key declared again in one attempt while
        its body runs or after its answer raises `effect_key_reused`; across
        attempts of one namespace, the call waits until a body still running
        under its key is judged. Called by the SDKs' `run.effect` only.

        Records how an Effect's body ended (ADR 0106), judged by whether the
        engine sent anything for it: a body that returned a value the Effect
        journal keeps is `done` and never runs again; one that did not, with
        nothing sent or repeatable, is `dropped`, and runs at its next
        declaration; one that sent something and is not repeatable is
        `uncertain` until a person reconciles it. A returned value larger than
        `effect.output.max_size` with nothing sent raises
        `effect_output_invalid`. Called by the SDKs' `run.effect` only.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        return run_effect_sync(
            self._host.call, self.id, key, body, repeatable=repeatable
        )

    def progress(self) -> Sequence[RunProgress]:
        """The Run's progress, read with `for`, as `AsyncRun.progress` says.

        Reads a Run's progress: what it does and why it waits. Without `after`, it
        answers at once; given `after`, the position of the value the reader last
        read, it waits for a change and answers the latest value, so values in
        between are coalesced. The value whose `last` is true ends the sequence: the
        Run ended, and its `lifecycle` and `stop_reason` say how, or no engine works
        it (`writer: none`) until a start with its Run ID resumes it. A Run another
        engine works is read through that engine, the owner the Run index names, and
        one no engine works from its committed state; a read never takes the Run's
        writer lock. A Run ID the Run index does not list fails with
        `run_not_found`.

        Experimental: outside semver until it is promoted (ADR 0030).

        Any thread may read it. Leaving a `with` block, `close()` or
        releasing it cancel its read at once.

        Raises:
            ClosedError: The Run is closed; nothing is sent.
        """
        run = self._run
        scope = _held[run][0].run
        return open_sequence(
            self._loop,
            "run.progress",
            run.progress,
            closed=scope.closed_error,
        )

    def close(self) -> None:
        """Leaving the scope or `close()` stops the Run with a Checkpoint.

        `finish()` ends it. Closing is idempotent.

        A Run still running is stopped with `run.abort`, resumable by its Run
        ID, unless it was started `detached`, as `AsyncRun.close` says.

        Stops a Run at its next safe point, `stopped` and `incomplete`: no attempt in
        flight commits, and its work items return to pending. Answers its Run
        report; an ended Run's report is answered as it is. A Run whose engine died
        is stopped by this engine, which takes its writer role at the next run
        epoch; a Run another engine writes is stopped by that engine, the owner the
        Run index names.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        close_sync(
            self._loop,
            self._run.close,
            warn=("run.abort", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS),
        )

    def __enter__(self) -> Self:
        """Holds the Run for a `with` block, which closes it."""
        return self

    def __exit__(self, *_: object) -> None:
        """Closes the Run."""
        self.close()


_RECORDING_WRITE_FAILURE_CODES = frozenset({"file_write_failed", "path_not_writable"})


async def _report_recording_write_failure(
    connection: RunHost,
    run_id: str,
    record_path: str,
    error: Exception,
) -> None:
    """Reports a program-side recording write failure to the Daemon best-effort.

    Persists a `RunWarning` carrying the path and structured details on the
    ended Run's report (ADRs 0105 and 0116). Called only on the failure path;
    never masks the write error or the Run's own error.
    """
    if (
        not isinstance(error, GoodfetchError)
        or error.code not in _RECORDING_WRITE_FAILURE_CODES
    ):
        return
    details = {key: value for key, value in error.details.items() if value is not None}
    reported_path = (
        details["path"] if isinstance(details.get("path"), str) else record_path
    )
    params: dict[str, object] = {
        "run_id": run_id,
        "code": error.code,
        "message": str(error),
        "path": reported_path,
    }
    if details:
        params["details"] = details
    try:
        await connection.raw("recording.report_write_failure", params)
    except Exception as report_error:
        _logger.debug(
            "Could not record Response recording write failure as RunWarning: %s",
            report_error,
        )

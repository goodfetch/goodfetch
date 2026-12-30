"""Leaf sync-to-async portal primitives shared by `portal` and `sequence` (ADR 0081).

Holds `PrivateLoop`, `CallGroup`, `LoopStopped`, the closed-Connection error
factory and constants, and the non-sequence sync bridge helpers (`call_sync`,
`close_sync`, `call_on_loop`) so `sequence.py` and `portal.py` form an acyclic
import graph with zero deferred imports.
"""

from __future__ import annotations

import concurrent.futures
import contextlib
import threading
from collections.abc import Awaitable
from contextvars import Context, ContextVar
from dataclasses import dataclass
from typing import TYPE_CHECKING, Generic, TypeVar

import anyio
from anyio.from_thread import BlockingPortal

from goodfetch_collie_client._interruption import Interruption
from goodfetch_collie_client._opening_process import OpeningProcess
from goodfetch_collie_client.generated.errors import ClosedError
from goodfetch_collie_client.goodfetch_error import BaseGoodfetchError, runtime_message
from goodfetch_collie_client.markers import warn_entry

if TYPE_CHECKING:
    from collections.abc import Callable, Generator, Mapping
    from collections.abc import Set as AbstractSet
    from typing import TypeAlias

    EntryWarning: TypeAlias = tuple[str, AbstractSet[str], Mapping[str, str]]

_T = TypeVar("_T")

THREAD_NAME = "goodfetch-collie"
"""The private thread's name, which a thread dump shows."""

WAIT_STEP_SECONDS = 0.1
"""How long a sync call's wait blocks before its thread checks for signals.

A signal's handler runs in the main thread, and only between waits: a
Ctrl+C that lands on another thread, as Windows's console delivers it,
would never end an untimed wait, which CPython makes interruptible on
Windows only from 3.14. The step bounds how late `KeyboardInterrupt`
reaches a blocked call on every OS; a call that ends wakes the wait at
once, so it adds nothing to the call's own time (ADR 0081).
"""

CONNECT_AGAIN = "Connect again: a closed Connection never reopens."
"""How to recover after a Connection has closed."""

CONNECTION_CLOSED = "this Connection is closed"
"""What failed, for a call on a closed Connection."""


class LoopStopped(Exception):
    """The private loop has stopped: its Connection is closed."""


def closed_error(operation: str) -> ClosedError:
    """The error a call on a closed Connection fails with."""
    message = runtime_message(CONNECTION_CLOSED, operation=operation, fix=CONNECT_AGAIN)
    return ClosedError(message, operation=operation, fix=CONNECT_AGAIN)


@dataclass(frozen=True)
class _Raised:
    """An error outside `Exception` a call raised, carried back as its result."""

    error: BaseGoodfetchError


class _Cancelled:
    """Sentinel returned when a sync call's own cancel scope was interrupted."""


_CANCELLED = _Cancelled()


class CallGroup:
    """The calls a thread makes through a private loop, which one cancel stops.

    Such as a sync crawl handler's, on a worker thread (ADR 0093): each of
    its calls runs as a task of the loop, outside the cancel scope of the
    task that started the thread, so closing its Run cancels them through
    the group. Once cancelled, a call in flight and each later one fail
    with `stopped`'s error. The calls made in `bound()`, and on the threads
    started there, which copy its context, join the group.
    """

    def __init__(self, stopped: Callable[[], Exception]) -> None:
        """Takes the error each call fails with once the group is cancelled."""
        self._stopped = stopped
        self._scopes: set[anyio.CancelScope] = set()
        self._cancelled = False

    @contextlib.contextmanager
    def bound(self) -> Generator[None]:
        """Joins the calls made in the block, and on the threads it starts, to it."""
        token = _bound_group.set(self)
        try:
            yield
        finally:
            _bound_group.reset(token)

    def cancel(self) -> None:
        """Cancels each call in flight, and fails each later one; on the loop."""
        self._cancelled = True
        for scope in self._scopes:
            scope.cancel()

    async def run(self, function: Callable[[], Awaitable[_T]]) -> _T:
        """Runs one call of the group on the loop, unless the group is cancelled.

        Raises:
            Exception: `stopped`'s error, once the group is cancelled.
        """
        if self._cancelled:
            raise self._stopped()
        with anyio.CancelScope() as scope:
            self._scopes.add(scope)
            try:
                return await function()
            finally:
                self._scopes.discard(scope)
        raise self._stopped()


_bound_group: ContextVar[CallGroup | None] = ContextVar(
    "goodfetch_call_group", default=None
)
"""The group the calls made in this context join; none outside `CallGroup.bound()`."""


def start_private_portal(
    run: Callable[[Callable[[], Awaitable[None]]], object] = anyio.run,
) -> tuple[threading.Thread, BlockingPortal]:
    """Starts the private loop's daemon thread and waits for its portal."""
    ready = threading.Event()
    holder: list[BlockingPortal] = []
    startup_error: list[BaseException] = []

    async def serve() -> None:
        async with BlockingPortal() as portal:
            holder.append(portal)
            ready.set()
            await portal.sleep_until_stopped()

    def run_loop() -> None:
        try:
            # Free-threaded CPython 3.14+ copies the caller's Context into
            # child threads (`thread_inherit_context=1`), which would carry
            # `sniffio`'s running async library or `_bound_group` into this
            # thread and make `anyio.run` fail before `ready.set()`.
            Context().run(run, serve)
        except BaseException as error:
            if not holder:
                startup_error.append(error)
                return
            raise
        finally:
            ready.set()

    thread = threading.Thread(target=run_loop, name=THREAD_NAME, daemon=True)
    thread.start()
    ready.wait()
    if startup_error:
        thread.join()
        raise startup_error[0]
    if not holder:
        thread.join()
        message = "invariant: the private loop exited before becoming ready"
        raise RuntimeError(message)
    return thread, holder[0]


class _Unset:
    """Sentinel for an armed call whose result has not been collected yet."""


_UNSET = _Unset()


class ArmedCall(Generic[_T]):
    """An already-armed call running on a `PrivateLoop`, awaited or cancelled later."""

    def __init__(
        self,
        await_result: Callable[[], _T],
        cancel: Callable[[], None],
    ) -> None:
        """Takes the await and cancel callbacks; a program never constructs one."""
        self._await_result = await_result
        self._cancel = cancel
        self._value: _T | _Unset = _UNSET
        self._error: BaseException | None = None

    def wait(self) -> _T:
        """Waits for the armed call to finish and returns its result; idempotent."""
        if self._error is not None:
            raise self._error
        if not isinstance(self._value, _Unset):
            return self._value
        try:
            value = self._await_result()
        except BaseException as error:
            self._error = error
            raise
        self._value = value
        return value

    def cancel(self) -> None:
        """Cancels the armed call if it has not already settled."""
        self._cancel()


class PrivateLoop:
    """An event loop on a daemon thread of its own."""

    def __init__(self) -> None:
        """Starts the thread and waits for its loop to run."""
        self._opener = OpeningProcess()
        self._thread, self._portal = start_private_portal()

    def call(self, function: Callable[[], Awaitable[_T]]) -> _T:
        """Runs `function` on the loop and waits for its result.

        An exception raised in the waiting thread, such as Ctrl+C's
        `KeyboardInterrupt`, cancels the call, which sends `$/cancel`
        without waiting, and propagates unchanged (ADR 0081); the wait
        is timed, in steps of `WAIT_STEP_SECONDS`, so a Ctrl+C that lands
        on another thread, as on Windows, still ends it, and before it
        propagates, the call's `Interruption` puts that `$/cancel` ahead of
        any request sent after it (issue 3517). The portal
        would raise an error outside `Exception` in the loop's thread too,
        which ends it, so `attempt_ended`'s comes back as a value and is
        raised here alone (ADR 0093). The portal runs `function` in a copy
        of the calling thread's context, so each request it makes carries
        that thread's Trace context (ADR 0132), as
        `test_trace_context.py`'s two threads show, and joins the
        `CallGroup` that context is bound to, if any.

        Raises:
            LoopStopped: The loop has stopped, so its Connection is closed.
            ConnectionForkedError: Another process than the one that started
                the loop, such as a forked child, which has no loop thread,
                made the call.
            BaseGoodfetchError: Foxhound's `AttemptEndedError`: `function`
                raised `attempt_ended`, whose class is outside `Exception`
                (ADR 0093).
        """
        self._opener.ensure_current()
        interruption = Interruption()

        pending: Callable[[], Awaitable[_T]] | None = function

        async def kept() -> _T | _Raised | _Cancelled:
            # Drop the closure's reference to `function` before awaiting so that
            # `kept`'s frame release drops any handles `function` closed over
            # prior to `BlockingPortal._call_func` waking the caller thread.
            nonlocal pending
            target = pending
            pending = None
            if target is None:
                message = "invariant: PrivateLoop.call's task runs once"
                raise RuntimeError(message)
            with anyio.CancelScope() as scope:
                unheard = interruption.add(scope.cancel)
                try:
                    if scope.cancel_called:
                        return _CANCELLED
                    interruption.govern()
                    group = _bound_group.get()
                    try:
                        awaitable = target() if group is None else group.run(target)
                        target = None
                        outcome = await awaitable
                        del awaitable
                        return outcome
                    except BaseGoodfetchError as error:
                        if isinstance(error, Exception):
                            raise
                        return _Raised(error)
                finally:
                    unheard()
            return _CANCELLED

        future: concurrent.futures.Future[_T | _Raised | _Cancelled] | None = None
        try:
            try:
                future = self._portal.start_task_soon(kept)
            except RuntimeError as stopped:
                raise LoopStopped from stopped
            return self._await_future(future, interruption)
        except LoopStopped:
            raise
        except BaseException:
            if future is None:
                self._interrupt(None, interruption)
            raise

    def start_armed(
        self,
        function: Callable[[Callable[[], None]], Awaitable[_T]],
    ) -> ArmedCall[_T]:
        """Starts `function(on_armed)` on the loop and blocks until `on_armed` fires.

        Used by sync `expect_*` context managers (ADRs 0080 and 0081): the
        arming request is written to the wire before this method returns,
        while the task keeps waiting for the engine's answer on the private
        loop until `ArmedCall.wait()` or `ArmedCall.cancel()`.

        Raises:
            LoopStopped: The loop has stopped, so its Connection is closed.
            ConnectionForkedError: Another process made the call.
            Exception: Any error raised before `on_armed` fired.
            BaseGoodfetchError: Any error outside `Exception` raised before
                `on_armed` fired.
        """
        self._opener.ensure_current()
        interruption = Interruption()
        armed = threading.Event()
        dispatched = False

        def mark_armed() -> None:
            nonlocal dispatched
            dispatched = True
            armed.set()

        pending: Callable[[Callable[[], None]], Awaitable[_T]] | None = function

        async def kept() -> _T | _Raised | _Cancelled:
            nonlocal pending
            target = pending
            pending = None
            if target is None:
                message = "invariant: PrivateLoop.start_armed's task runs once"
                raise RuntimeError(message)
            try:
                with anyio.CancelScope() as scope:
                    unheard = interruption.add(scope.cancel)
                    try:
                        if scope.cancel_called:
                            return _CANCELLED
                        interruption.govern()
                        group = _bound_group.get()
                        try:
                            fn = target
                            target = None
                            awaitable = (
                                fn(mark_armed)
                                if group is None
                                else group.run(lambda: fn(mark_armed))
                            )
                            outcome = await awaitable
                            del awaitable
                            return outcome
                        except BaseGoodfetchError as error:
                            if isinstance(error, Exception):
                                raise
                            return _Raised(error)
                    finally:
                        unheard()
                return _CANCELLED
            finally:
                armed.set()

        future: concurrent.futures.Future[_T | _Raised | _Cancelled] | None = None
        try:
            try:
                future = self._portal.start_task_soon(kept)
            except RuntimeError as stopped:
                raise LoopStopped from stopped
            while not armed.is_set() and not future.done():
                armed.wait(timeout=WAIT_STEP_SECONDS)
        except LoopStopped:
            raise
        except BaseException:
            if future is None or not future.done():
                self._interrupt(future, interruption)
            raise
        if not dispatched:
            self._await_future(future, interruption)
        active = future
        return ArmedCall(
            lambda: self._await_future(active, interruption),
            lambda: None if active.done() else self._interrupt(active, interruption),
        )

    def _await_future(
        self,
        future: concurrent.futures.Future[_T | _Raised | _Cancelled],
        interruption: Interruption,
    ) -> _T:
        """Waits for `future` in interruptible steps and unwraps its outcome."""
        try:
            while not future.done():
                concurrent.futures.wait((future,), timeout=WAIT_STEP_SECONDS)
            return self._unwrap_future(future)
        except BaseException:
            if not future.done():
                self._interrupt(future, interruption)
            raise

    @staticmethod
    def _unwrap_future(
        future: concurrent.futures.Future[_T | _Raised | _Cancelled],
    ) -> _T:
        result = future.result()
        if isinstance(result, _Raised):
            raise result.error
        if isinstance(result, _Cancelled):
            message = "invariant: a cancelled sync call never returns a result"
            raise RuntimeError(message)
        return result

    def _interrupt(
        self,
        future: concurrent.futures.Future[_T | _Raised | _Cancelled] | None,
        interruption: Interruption,
    ) -> None:
        """Interrupts the call, then cancels it, both on the loop, waiting for neither.

        The caller's thread waits for the loop to run both, as it would for
        the cancellation alone, not for the call's task to notice it. When
        interrupted before `start_task_soon` returned `future`, `interruption`
        still cancels the call's own cancel scope on the loop.
        """

        def on_the_loop() -> None:
            interruption.interrupt()
            if future is not None:
                future.cancel()

        try:
            self._portal.call(on_the_loop)
        except RuntimeError:
            # The loop stopped, and the call's task with it.
            return

    def stop(self) -> None:
        """Ends the loop once its calls are done, and joins the thread.

        In another process than the one that started it, such as a forked
        child, it does nothing: the thread is the opener's alone.
        """
        if not self._opener.is_current():
            return
        if threading.current_thread() is self._thread:
            message = "invariant: the private loop is never stopped from its own thread"
            raise RuntimeError(message)
        self._portal.call(self._portal.stop)
        self._thread.join()


def call_on_loop(
    loop: PrivateLoop,
    function: Callable[[], Awaitable[_T]],
    stopped: Callable[[], Exception],
) -> _T:
    """Runs `function` on `loop` and translates `LoopStopped` via `stopped()`."""
    try:
        return loop.call(function)
    except LoopStopped:
        raise stopped() from None


def call_sync(
    loop: PrivateLoop,
    operation: str,
    function: Callable[[], Awaitable[_T]],
    *,
    closed: Callable[[str], Exception] = closed_error,
    warn: EntryWarning | None = None,
) -> _T:
    """Runs `function` on `loop` and translates `LoopStopped` into a closed error.

    When `warn` is given as `(entry, experimental, deprecated)`, emits ADR 0030
    runtime markers on the caller thread attributed to the calling method's
    caller.

    Raises:
        ClosedError: The private loop has stopped (built by `closed(operation)`).
        ConnectionForkedError: Called from another process than the loop's opener.
        BaseGoodfetchError: `AttemptEndedError` raised on the loop (ADR 0093).
    """
    if warn is not None:
        warn_entry(warn[0], warn[1], warn[2], extra_frames=1)
    try:
        return loop.call(function)
    except LoopStopped:
        raise closed(operation) from None


def close_sync(
    loop: PrivateLoop,
    closing: Callable[[], Awaitable[object] | None],
    *,
    warn: EntryWarning | None = None,
) -> None:
    """Runs `closing` on `loop` and returns cleanly when `loop` has already stopped.

    Used by idempotent `close()` methods and `Sequence` finalizers: a stopped
    loop means the owning Connection has already closed the underlying resource.
    Non-`LoopStopped` exceptions propagate unchanged. When `warn` is given as
    `(entry, experimental, deprecated)`, emits ADR 0030 runtime markers on the
    caller thread attributed to the calling method's caller.
    """
    if warn is not None:
        warn_entry(warn[0], warn[1], warn[2], extra_frames=1)

    async def close_on_loop() -> None:
        outcome = closing()
        if isinstance(outcome, Awaitable):
            await outcome

    try:
        loop.call(close_on_loop)
    except LoopStopped:
        return

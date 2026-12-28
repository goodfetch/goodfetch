"""PrivateLoop startup inside running event loops and on startup failure.

A `PrivateLoop` runs `anyio.run` on a daemon thread of its own (ADR 0081).
Under free-threaded CPython 3.14+ (`sys.flags.thread_inherit_context == 1`),
a child thread inherits the caller's `contextvars.Context`, which would carry
`sniffio`'s running async library into the new thread and make `anyio.run`
raise before signalling readiness. Starting `anyio.run` inside a fresh empty
`Context` keeps the private loop isolated, and capturing startup exceptions
prevents `__init__` from deadlocking on `ready.wait()`.
"""

from __future__ import annotations

import collections
import gc
import inspect
import threading
import warnings
import weakref
from contextvars import ContextVar
from typing import TYPE_CHECKING

import anyio
import anyio.lowlevel
import pytest
from goodfetch_collie_client.connection import closed_error as connection_closed_error
from goodfetch_collie_client.generated.errors import ClosedError
from goodfetch_collie_client.goodfetch_error import BaseGoodfetchError
from goodfetch_collie_client.markers import ExperimentalWarning
from goodfetch_collie_client.portal import (
    THREAD_NAME,
    CallGroup,
    PrivateLoop,
    call_sync,
    close_sync,
    closed_error,
    open_sequence,
    start_private_portal,
)
from goodfetch_collie_client.sequence import AsyncSequence

if TYPE_CHECKING:
    from collections.abc import Awaitable, Callable


class _StartupFailed(Exception):
    """Test-owned startup error raised before the portal becomes ready."""


def _stray_loop_threads(earlier: set[threading.Thread]) -> list[threading.Thread]:
    return [
        thread
        for thread in threading.enumerate()
        if thread.name == THREAD_NAME and thread not in earlier and thread.is_alive()
    ]


@pytest.mark.anyio
async def test_private_loop_starts_cleanly_inside_a_running_event_loop() -> None:
    """`PrivateLoop()` starts and serves calls from inside asyncio and Trio loops."""
    caller_thread = threading.get_ident()
    loop = PrivateLoop()
    try:

        async def running_thread() -> int:
            await anyio.lowlevel.checkpoint()
            return threading.get_ident()

        loop_thread = loop.call(running_thread)
    finally:
        loop.stop()

    assert loop_thread != caller_thread


def test_start_private_portal_runs_in_a_fresh_context() -> None:
    """The private loop thread does not inherit the caller's ContextVars."""
    probe: ContextVar[str | None] = ContextVar("portal_probe", default=None)
    seen: list[str | None] = []

    def inspect_and_run(serve: Callable[[], Awaitable[None]]) -> None:
        seen.append(probe.get())
        anyio.run(serve)

    token = probe.set("caller-value")
    try:
        thread, portal = start_private_portal(inspect_and_run)
    finally:
        probe.reset(token)

    try:
        assert seen == [None]
    finally:
        portal.call(portal.stop)
        thread.join()


def test_start_private_portal_propagates_startup_exception_without_deadlocking() -> (
    None
):
    """A startup error in the loop runner propagates at once instead of deadlocking."""
    earlier = set(threading.enumerate())

    def failing_run(serve: Callable[[], Awaitable[None]]) -> None:
        del serve
        message = "loop startup boom"
        raise _StartupFailed(message)

    with pytest.raises(_StartupFailed, match="loop startup boom"):
        start_private_portal(failing_run)

    assert _stray_loop_threads(earlier) == []


def test_start_private_portal_raises_if_runner_exits_before_ready() -> None:
    """A runner that exits before starting the portal fails fast."""
    earlier = set(threading.enumerate())

    def early_exit(serve: Callable[[], Awaitable[None]]) -> None:
        del serve

    with pytest.raises(RuntimeError, match="before becoming ready"):
        start_private_portal(early_exit)

    assert _stray_loop_threads(earlier) == []


def test_private_loop_call_releases_closed_over_objects_before_returning() -> None:
    """`PrivateLoop.call` drops its callable before waking the caller thread."""

    class _Token:
        pass

    def invoke_once() -> weakref.ref[_Token]:
        token = _Token()
        ref = weakref.ref(token)

        def make_call(held: _Token) -> Callable[[], Awaitable[int]]:
            async def call() -> int:
                await anyio.lowlevel.checkpoint()
                return id(held)

            return call

        loop.call(make_call(token))
        return ref

    loop = PrivateLoop()
    try:
        for _ in range(25):
            ref = invoke_once()
            gc.collect()
            gc.collect()
            assert ref() is None
    finally:
        loop.stop()


class _FakeBaseAttemptEnded(BaseGoodfetchError):
    """Test-only BaseGoodfetchError outside Exception (mirrors AttemptEndedError)."""

    def __init__(self, message: str) -> None:
        super().__init__(
            message,
            code="attempt_ended",
            group="program",
            retryable=False,
            fix="Return from the handler.",
        )


class _FakeReads:
    """Minimal in-memory `Reads[str]` backing an `AsyncSequence` for portal tests."""

    regrant = 16

    def __init__(self, items: list[str], *, wait_after_first: bool = False) -> None:
        self.received: collections.deque[str] = collections.deque(items)
        self.ended = not wait_after_first
        self.closed = False
        self.failure: BaseException | None = None
        self._changed = anyio.Event()

    async def changed(self) -> None:
        await self._changed.wait()

    def close(self) -> None:
        self.closed = True
        self._changed.set()

    async def grant(self, credits: int) -> None:
        del credits


def test_call_sync_runs_and_translates_loop_stopped_to_closed_error() -> None:
    """`call_sync` runs on the loop and maps `LoopStopped` to `closed_error`."""
    assert closed_error is connection_closed_error
    loop = PrivateLoop()
    try:

        async def compute() -> int:
            await anyio.lowlevel.checkpoint()
            return 42

        assert call_sync(loop, "run.list", compute) == 42
    finally:
        loop.stop()

    async def never_runs() -> int:
        return 0

    with pytest.raises(ClosedError) as exc_info:
        call_sync(loop, "run.list", never_runs)
    assert exc_info.value.operation == "run.list"
    assert str(exc_info.value) == str(closed_error("run.list"))


def test_call_sync_uses_custom_run_scoped_closed_error_factory() -> None:
    """`call_sync` accepts a custom `closed` factory (e.g. Run-scoped)."""
    loop = PrivateLoop()
    loop.stop()

    def run_closed(operation: str) -> ClosedError:
        return ClosedError(
            f"the Run run-42 is closed during {operation}",
            operation=operation,
            fix="Start the Run again.",
        )

    async def never_runs() -> None:
        return None

    with pytest.raises(ClosedError) as exc_info:
        call_sync(loop, "page.click", never_runs, closed=run_closed)
    assert exc_info.value.operation == "page.click"
    assert "run-42" in str(exc_info.value)


def test_call_sync_preserves_base_goodfetch_error_and_call_group() -> None:
    """`call_sync` propagates `BaseGoodfetchError` and honors `CallGroup.cancel`."""
    loop = PrivateLoop()
    try:

        async def raise_attempt_ended() -> None:
            raise _FakeBaseAttemptEnded("attempt ended")

        with pytest.raises(_FakeBaseAttemptEnded, match="attempt ended"):
            call_sync(loop, "page.click", raise_attempt_ended)

        class _GroupStopped(Exception):
            pass

        group = CallGroup(_GroupStopped)

        async def cancel_group() -> None:
            group.cancel()

        loop.call(cancel_group)

        async def gated() -> int:
            return 1

        with group.bound(), pytest.raises(_GroupStopped):
            call_sync(loop, "page.click", gated)
    finally:
        loop.stop()


def test_call_sync_releases_closed_over_objects_before_returning() -> None:
    """`call_sync` drops its callable's closed-over objects before returning."""

    class _Token:
        pass

    def invoke_once() -> weakref.ref[_Token]:
        token = _Token()
        ref = weakref.ref(token)

        def make_call(held: _Token) -> Callable[[], Awaitable[int]]:
            async def call() -> int:
                await anyio.lowlevel.checkpoint()
                return id(held)

            return call

        call_sync(loop, "run.list", make_call(token))
        return ref

    loop = PrivateLoop()
    try:
        for _ in range(15):
            ref = invoke_once()
            gc.collect()
            gc.collect()
            assert ref() is None
    finally:
        loop.stop()


def test_open_sequence_supports_sync_and_awaitable_and_translates_loop_stopped() -> (
    None
):
    """`open_sequence` accepts sync/async openers and maps `LoopStopped`."""
    loop = PrivateLoop()
    try:
        sync_seq = open_sequence(
            loop,
            "run.records",
            lambda: AsyncSequence(_FakeReads(["a", "b"])),
        )
        assert list(sync_seq) == ["a", "b"]

        async def async_open() -> AsyncSequence[str]:
            await anyio.lowlevel.checkpoint()
            return AsyncSequence(_FakeReads(["x", "y"]))

        async_seq = open_sequence(loop, "run.records", async_open)
        assert list(async_seq) == ["x", "y"]

        # Opening drops closed-over objects even while the returned Sequence lives.
        class _Token:
            pass

        def open_with_token() -> tuple[weakref.ref[_Token], object]:
            token = _Token()
            ref = weakref.ref(token)

            def opener(held: _Token) -> Callable[[], AsyncSequence[str]]:
                def do_open() -> AsyncSequence[str]:
                    return AsyncSequence(_FakeReads([str(id(held))]))

                return do_open

            seq = open_sequence(loop, "run.records", opener(token))
            return ref, seq

        token_ref, live_seq = open_with_token()
        gc.collect()
        gc.collect()
        assert token_ref() is None
        del live_seq

        # Mid-iteration `LoopStopped` uses the supplied `closed` factory.
        def run_closed(operation: str) -> ClosedError:
            return ClosedError(
                f"the Run run-9 is closed during {operation}",
                operation=operation,
                fix="Start again.",
            )

        mid_seq = open_sequence(
            loop,
            "run.progress",
            lambda: AsyncSequence(_FakeReads(["first"], wait_after_first=True)),
            closed=run_closed,
        )
        assert next(mid_seq) == "first"
    finally:
        loop.stop()

    with pytest.raises(ClosedError) as mid_exc:
        next(mid_seq)
    assert mid_exc.value.operation == "run.progress"
    assert "run-9" in str(mid_exc.value)

    with pytest.raises(ClosedError) as open_exc:
        open_sequence(
            loop,
            "run.records",
            lambda: AsyncSequence(_FakeReads([])),
        )
    assert open_exc.value.operation == "run.records"


def test_close_sync_swallows_loop_stopped_and_propagates_other_errors() -> None:
    """`close_sync` handles async/sync closers, ignores `LoopStopped`, keeps errors."""
    loop = PrivateLoop()
    closed_events: list[str] = []
    try:

        async def async_close() -> None:
            await anyio.lowlevel.checkpoint()
            closed_events.append("async")

        def sync_close() -> None:
            closed_events.append("sync")

        close_sync(loop, async_close)
        close_sync(loop, sync_close)
        assert closed_events == ["async", "sync"]

        async def failing_close() -> None:
            msg = "close boom"
            raise RuntimeError(msg)

        with pytest.raises(RuntimeError, match="close boom"):
            close_sync(loop, failing_close)
    finally:
        loop.stop()

    # Stopped loop returns cleanly without raising.
    close_sync(loop, lambda: None)


def test_portal_helpers_attribute_warn_entry_to_caller_site() -> None:
    """`portal` helpers attribute ADR 0030 warnings to the user's call site."""
    exp_set = frozenset(
        {
            "portal.test.call_sync",
            "portal.test.open_sequence",
            "portal.test.close_sync",
            "portal.test.extra_frames",
        }
    )
    dep_map = {"portal.test.deprecated": "Use the replacement."}

    loop = PrivateLoop()
    try:

        class _SyncSurface:
            def do_call(self) -> int:
                async def work() -> int:
                    return 7

                return call_sync(
                    loop,
                    "portal.test.call_sync",
                    work,
                    warn=("portal.test.call_sync", exp_set, dep_map),
                )

            def do_deprecated_call(self) -> int:
                async def work() -> int:
                    return 8

                return call_sync(
                    loop,
                    "portal.test.deprecated",
                    work,
                    warn=("portal.test.deprecated", exp_set, dep_map),
                )

            def do_open(self) -> list[str]:
                seq = open_sequence(
                    loop,
                    "portal.test.open_sequence",
                    lambda: AsyncSequence(_FakeReads(["item"])),
                    warn=("portal.test.open_sequence", exp_set, dep_map),
                )
                return list(seq)

            def do_close(self) -> None:
                close_sync(
                    loop,
                    lambda: None,
                    warn=("portal.test.close_sync", exp_set, dep_map),
                )

            def _nested_call(self) -> int:
                async def work() -> int:
                    return 9

                return call_sync(
                    loop,
                    "portal.test.extra_frames",
                    work,
                    warn=("portal.test.extra_frames", exp_set, dep_map),
                    extra_frames=1,
                )

            def do_nested(self) -> int:
                return self._nested_call()

        surface = _SyncSurface()
        this_file = inspect.getsourcefile(
            test_portal_helpers_attribute_warn_entry_to_caller_site
        )
        assert this_file is not None

        with warnings.catch_warnings(record=True) as heard:
            warnings.simplefilter("always")
            frame = inspect.currentframe()
            assert frame is not None
            expected_call_line = frame.f_lineno + 1
            assert surface.do_call() == 7

            expected_dep_line = frame.f_lineno + 1
            assert surface.do_deprecated_call() == 8

            expected_open_line = frame.f_lineno + 1
            assert surface.do_open() == ["item"]

            expected_close_line = frame.f_lineno + 1
            surface.do_close()

            expected_nested_line = frame.f_lineno + 1
            assert surface.do_nested() == 9

        assert len(heard) == 5
        assert [(w.category, w.filename, w.lineno) for w in heard] == [
            (ExperimentalWarning, this_file, expected_call_line),
            (DeprecationWarning, this_file, expected_dep_line),
            (ExperimentalWarning, this_file, expected_open_line),
            (ExperimentalWarning, this_file, expected_close_line),
            (ExperimentalWarning, this_file, expected_nested_line),
        ]
    finally:
        loop.stop()

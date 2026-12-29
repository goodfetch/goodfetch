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

import gc
import threading
import weakref
from contextvars import ContextVar
from typing import TYPE_CHECKING

import anyio
import anyio.lowlevel
import pytest
from goodfetch_collie_client.portal import (
    THREAD_NAME,
    PrivateLoop,
    start_private_portal,
)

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
            if ref() is not None:
                # Reclaim young-generation cycles cheaply first; fall back to
                # full collections only if `token` is still alive (e.g.
                # promoted out of gen 0 or delayed reclamation on 3.14t) so
                # the loop avoids 50 full gen-2 sweeps over a large xdist heap.
                gc.collect(0)
                if ref() is not None:
                    gc.collect()
                if ref() is not None:
                    gc.collect()
            assert ref() is None
    finally:
        loop.stop()

"""The private thread a sync Connection runs its async core on (ADRs 0038 and 0081).

One per Connection, started by `connect()` and joined by `close()`, never
process-wide. It runs its own event loop, so it never touches the caller's:
the sync API works in a notebook cell, in Streamlit and in a sync tool's
thread. It is a daemon thread, so a program that forgets `close()` still
exits. Any number of threads may call through it at once. A forked child
has none of it: a call there fails with `connection_forked` (ADR 0078).
"""

from __future__ import annotations

import functools
from collections.abc import Awaitable
from typing import TYPE_CHECKING, TypeVar

from goodfetch_collie_client._portal import (
    CONNECT_AGAIN,
    CONNECTION_CLOSED,
    THREAD_NAME,
    WAIT_STEP_SECONDS,
    ArmedCall,
    CallGroup,
    LoopStopped,
    PrivateLoop,
    call_sync,
    close_sync,
    closed_error,
    start_private_portal,
)
from goodfetch_collie_client.markers import warn_entry
from goodfetch_collie_client.sequence import AsyncSequence, Sequence

if TYPE_CHECKING:
    from collections.abc import Callable

    from goodfetch_collie_client._portal import EntryWarning

__all__ = [
    "CONNECTION_CLOSED",
    "CONNECT_AGAIN",
    "THREAD_NAME",
    "WAIT_STEP_SECONDS",
    "ArmedCall",
    "CallGroup",
    "LoopStopped",
    "PrivateLoop",
    "call_sync",
    "close_sync",
    "closed_error",
    "open_sequence",
    "start_private_portal",
]

_T = TypeVar("_T")


def open_sequence(
    loop: PrivateLoop,
    operation: str,
    opening: Callable[[], AsyncSequence[_T] | Awaitable[AsyncSequence[_T]]],
    *,
    closed: Callable[[str], Exception] = closed_error,
    warn: EntryWarning | None = None,
) -> Sequence[_T]:
    """Opens an `AsyncSequence` on `loop` and wraps it as a sync `Sequence`.

    `opening` runs on the private loop thread and may return an `AsyncSequence`
    directly or an awaitable resolving to one. Both open and iteration
    translate `LoopStopped` via `closed(operation)`. When `warn` is given as
    `(entry, experimental, deprecated)`, emits ADR 0030 runtime markers on the
    caller thread attributed to the calling method's caller.

    Raises:
        ClosedError: The private loop has stopped (built by `closed(operation)`).
    """
    if warn is not None:
        warn_entry(warn[0], warn[1], warn[2], extra_frames=1)

    async def open_on_loop() -> AsyncSequence[_T]:
        opened = opening()
        if isinstance(opened, Awaitable):
            return await opened
        return opened

    try:
        sequence = loop.call(open_on_loop)
    except LoopStopped:
        raise closed(operation) from None

    return Sequence(loop, sequence, functools.partial(closed, operation))

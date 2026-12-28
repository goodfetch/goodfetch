"""How a Connection to a remote Daemon reaches it again once its link drops.

Spec 606 and ADR 0079: within `timeout.connect` of the drop, the channel
opens a new link, 250 ms before the first attempt, doubling each time and
capped at 10 s; the Connection greets the Daemon with the same `hello` and
sets its Limits again; then each call in flight whose operation is a read or
an idempotent write is sent again by its id, `events.subscribe` after the
last event it read, and every other one fails with `connection_lost`.
TypeScript's `reconnect.ts` is its twin; `listeners.ResumedEvents` is the
`events.subscribe` that `resumed-stream.ts` resumes there.
"""

from __future__ import annotations

from dataclasses import dataclass
from typing import TYPE_CHECKING, Generic, Literal, Protocol, TypeVar

from goodfetch_collie_client.generated.errors import ConnectionLostError

if TYPE_CHECKING:
    from collections.abc import Awaitable, Callable, Mapping

    from anyio.abc import ByteStream

    from goodfetch_collie_client.goodfetch_error import GoodfetchError

FIRST_DELAY = 0.25
"""The wait before the first attempt, in seconds."""

LONGEST_DELAY = 10.0
"""The longest wait between two attempts, in seconds."""

OperationClass = Literal["read", "idempotent_write", "effect"]
"""An operation's class (ADR 0011), as the generated `OPERATION_CLASSES` holds it."""

RESENT: frozenset[OperationClass] = frozenset({"read", "idempotent_write"})
"""The classes whose calls in flight are sent again on a new link (ADR 0079)."""


def reconnect_delay(attempt: int, elapsed: float, within: float | None) -> float | None:
    """The seconds to wait before attempt `attempt`, the first being 0.

    `elapsed` seconds after the drop; `None` once that attempt would start
    at or past `within`, the `timeout.connect` in force, which `None` leaves
    unbounded.
    """
    delay = min(FIRST_DELAY * 2**attempt, LONGEST_DELAY)
    return None if within is not None and elapsed + delay >= within else delay


def lost_call() -> ConnectionLostError:
    """The error a call in flight when its link dropped fails with, not sent again."""
    return ConnectionLostError(
        "the Connection to the engine dropped before the call was answered, so"
        " whether it took effect is unknown, and it was not sent again",
        fix=(
            "Check the Run's Effect journal for whether it happened before making"
            " the call again: the Client reaches the engine again by itself."
        ),
    )


def lost_stream() -> ConnectionLostError:
    """The error a stream open when its link dropped fails with, when not resumed."""
    return ConnectionLostError(
        "the Connection to the engine dropped while the stream was open, and it"
        " cannot be resumed, so it was not sent again",
        fix="Open the stream again: the Client reaches the engine again by itself.",
    )


@dataclass(frozen=True)
class ChannelRelinking:
    """What a channel reaches its engine again with, once its link drops."""

    resends: Callable[[str], bool]
    """Whether a call in flight of that method is sent again on the new link."""
    within: float | None
    """The seconds after the drop past which no attempt starts; `None` for none."""
    closing: Callable[[], bool]
    """Whether the Connection's close got past its Runs: the channel then ends."""
    reopen: Callable[[], Awaitable[ByteStream]]
    """Opens a new link to the engine."""
    greet: Callable[[Callable[[str, object], Awaitable[object]]], Awaitable[None]]
    """Greets the engine on the new link, with the call it is given, ahead of all."""
    gave_up: Callable[[BaseException | None], GoodfetchError]
    """The error the channel ends with once no attempt reached the engine in time."""


@dataclass(frozen=True)
class Reconnect:
    """How a Connection to a remote Daemon reaches it again once its link drops."""

    operation_classes: Mapping[str, OperationClass]
    """Each operation's class by its catalog name (ADR 0011)."""
    reopen: Callable[[], Awaitable[ByteStream]]
    """Opens a new link to the Daemon."""


class Resumable(Protocol):
    """A stream the channel sends again on a new link, after what it read."""

    def granted(self, credits: int) -> None:
        """Counts the credits a `$/credit` naming the stream grants."""
        ...

    def resumed(self) -> tuple[object, int]:
        """Its params on the new link, and the credits it still had."""
        ...


class ResumableStream(Resumable, Protocol):
    """A resumable stream adapter that also observes incoming notifications."""

    def notified(self, method: str, params: object) -> None:
        """Observes a stream notification carrying items for this call."""
        ...


_Position = TypeVar("_Position")


@dataclass(frozen=True)
class ReadItems(Generic[_Position]):
    """The items one notification of a stream carries, each using one credit."""

    count: int
    """How many items the notification carried."""
    last: _Position | None = None
    """Where the last of them stands, which the stream starts after when resent."""


class ResumedStream(Generic[_Position]):
    """A stream sent again on a new link after the last item it read (spec 606).

    Observes incoming notifications, keeps the last read position, and tracks
    granted-minus-received credits across one or more link drops.
    TypeScript's `resumed-stream.ts` is its twin.
    """

    def __init__(
        self,
        read: Callable[[str, object], ReadItems[_Position] | None],
        params: Callable[[_Position | None], object],
        notified: Callable[[str, object], None] | None = None,
    ) -> None:
        """Takes the notification reader, resend-params builder, and optional sink."""
        self._read = read
        self._params = params
        self._wrapped = notified
        self._last: _Position | None = None
        self._granted = 0
        self._received = 0

    def notified(self, method: str, params: object) -> None:
        """Counts received items, keeps the last position, and forwards."""
        items = self._read(method, params)
        if items is not None:
            self._received += items.count
            if items.last is not None:
                self._last = items.last
        if self._wrapped is not None:
            self._wrapped(method, params)

    def granted(self, credits: int) -> None:
        """Counts the credits granted."""
        self._granted += credits

    def resumed(self) -> tuple[object, int]:
        """Its params on the new link, and the credits it still had."""
        return self._params(self._last), self._granted - self._received

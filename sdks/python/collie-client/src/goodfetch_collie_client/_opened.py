"""The values the events of one listener's call open (ADR 0081).

Such as the WebSockets of a page's `websocket`, whose own events the same
call carries. Each value's listeners get its own events alone, in the call's
order, each awaited before the next, as the call's own listener's are; one
that throws is removed alone and its failure heard, and the call goes on. A
value's `close` event is the last it gets. TypeScript's `opened.ts` is its
twin.
"""

from __future__ import annotations

import functools
from dataclasses import dataclass
from typing import TYPE_CHECKING, Any, TypeVar

from goodfetch_collie_client._framing import object_members
from goodfetch_collie_client.caller import result_of
from goodfetch_collie_client.goodfetch_error import BaseGoodfetchError
from goodfetch_collie_client.handle import AsyncOpenedEvents, Subscription

if TYPE_CHECKING:
    from collections.abc import Awaitable, Callable

    from pydantic import BaseModel

    from goodfetch_collie_client.handle import AsyncListener

_Model = TypeVar("_Model", bound="BaseModel")


@dataclass(frozen=True, eq=False)
class _OwnListener:
    """A listener of one of an opened value's own events."""

    event: str
    """The event, as the engine names it, such as `web_socket.frame_received`."""
    payload: type[BaseModel]
    """The model of the event's payload."""
    listener: AsyncListener[Any]
    """The program's listener."""


class _OpenedEvents:
    """Registers listeners for one opened value's own events."""

    def __init__(self, listeners: dict[_OwnListener, None]) -> None:
        self._listeners = listeners

    def listen(
        self,
        event: str,
        payload: type[_Model],
        listener: AsyncListener[_Model],
    ) -> Subscription:
        """Registers `listener` for `event` until its `Subscription` closes."""
        own = _OwnListener(event, payload, listener)
        self._listeners[own] = None

        def close() -> None:
            self._listeners.pop(own, None)

        return Subscription(close)


class Opened:
    """The values one call's events opened, and the listeners of each one's events."""

    def __init__(
        self,
        namespace: str,
        id_field: str,
        failed: Callable[[Exception | BaseGoodfetchError, str], None],
    ) -> None:
        """Tracks values of `namespace` by `id_field`, reporting throws to `failed`."""
        self._prefix = f"{namespace}."
        self._close = f"{namespace}.close"
        self._id = id_field
        self._failed = failed
        self._values: dict[object, dict[_OwnListener, None]] = {}

    def open(self, payload: BaseModel) -> AsyncOpenedEvents:
        """Opens the value `payload` names, whose own events the call carries now."""
        listeners: dict[_OwnListener, None] = {}
        self._values[getattr(payload, self._id, None)] = listeners
        return _OpenedEvents(listeners)

    def untrack(self, payload: BaseModel) -> None:
        """Removes a tracked value (for example, one rejected by a predicate)."""
        self._values.pop(getattr(payload, self._id, None), None)

    @property
    def is_empty(self) -> bool:
        """Whether no opened values remain active."""
        return not self._values

    def takes(self, event: str) -> bool:
        """Whether `event` is one of an opened value's own."""
        return event.startswith(self._prefix)

    async def deliver(
        self,
        event: str,
        data: object,
        run: Callable[[Callable[[], Awaitable[None] | None]], Awaitable[bool]],
    ) -> None:
        """Hands `event` to the listeners of the value it names, in order.

        After the value's `close`, it gets nothing more. One that throws is
        removed alone and `failed` hears what it threw. Stops once `run`
        reports the call closed.
        """
        members = object_members(data) or {}
        value_id = members.get(self._id)
        listeners = self._values.get(value_id)
        if event == self._close:
            self._values.pop(value_id, None)
        if listeners is None:
            return
        # Copy: iterating the dict would visit a listener registered during delivery.
        for own in list(listeners):
            # A listener an earlier one removed, through its Subscription, is skipped.
            if own.event != event or own not in listeners:
                continue
            payload = result_of(own.payload, members)
            try:
                if not await run(functools.partial(own.listener, payload)):
                    return
            except (Exception, BaseGoodfetchError) as error:
                listeners.pop(own, None)
                self._failed(error, event)

"""Stopping or closing a subscription skips opened-value siblings and regrants."""

from __future__ import annotations

from typing import TYPE_CHECKING

import anyio
import anyio.lowlevel
import pytest
from goodfetch_collie_client._opened import Opened
from goodfetch_collie_client.listeners import (
    CREDITS,
    EVENTS,
    REGRANT,
    Listening,
    Order,
    subscribe,
)
from pydantic import BaseModel

if TYPE_CHECKING:
    from collections.abc import Callable, Mapping

    from goodfetch_collie_client._relink import ResumableStream
    from goodfetch_collie_client.handle import Subscription


class _OpenedPayload(BaseModel):
    socket_id: str


class _FramePayload(BaseModel):
    socket_id: str
    payload: str


class _Engine:
    """A single-stream Connection whose calls stay in flight until cancelled."""

    def __init__(self) -> None:
        self.sent: list[tuple[str, object]] = []
        self._call_id = 0
        self._notified: Callable[[str, object], None] | None = None
        self.ready = anyio.Event()

    async def stream(
        self,
        method: str,
        params: Mapping[str, object],
        notified: Callable[[str, object], None] | None,
        *,
        sent: Callable[[int], None] | None = None,
        resume: ResumableStream | None = None,
    ) -> object:
        del params, resume
        self._call_id += 1
        call_id = self._call_id
        self.sent.append((method, call_id))
        self._notified = notified
        if sent is not None:
            sent(call_id)
        try:
            await anyio.sleep_forever()
        except anyio.get_cancelled_exc_class():
            self.sent.append(("$/cancel", call_id))
            raise
        return None

    async def notify(self, method: str, params: Mapping[str, object]) -> None:
        self.sent.append((method, params.get("credits")))
        if method == "$/credit":
            self.ready.set()

    def send_events(self, *events: tuple[str, object]) -> None:
        """Queues a batch of events on the active stream."""
        assert self._notified is not None
        batch = [{"event": name, "data": data} for name, data in events]
        self._notified(EVENTS, {"events": batch})

    def credits(self) -> list[object]:
        """The credits granted so far, in order."""
        return [credits for method, credits in self.sent if method == "$/credit"]


@pytest.mark.anyio
async def test_stopping_subscription_cancels_opened_listener_and_skips_siblings() -> (
    None
):
    """Once `stop()` returns, no sibling opened-value listener runs."""
    engine = _Engine()
    steps: list[str] = []
    started = anyio.Event()
    opened = Opened("socket", "socket_id", lambda _err, _event: None)

    async def first(_frame: _FramePayload) -> None:
        steps.append("first began")
        started.set()
        try:
            await anyio.sleep_forever()
        finally:
            steps.append("first cancelled")

    async def second(_frame: _FramePayload) -> None:
        steps.append("second ran")

    def on_opened(payload: _OpenedPayload) -> None:
        events = opened.open(payload)
        events.listen("socket.frame", _FramePayload, first)
        events.listen("socket.frame", _FramePayload, second)

    order = Order()
    subscribed = subscribe(
        engine,
        "page.on",
        {"event": "socket"},
        Listening(
            event="page.socket",
            payload=_OpenedPayload,
            listener=on_opened,
            failed=lambda _err: None,
            ended=lambda _err: None,
            opened=opened,
        ),
        order,
    )
    await engine.ready.wait()
    engine.send_events(
        ("page.socket", {"socket_id": "s1"}),
        ("socket.frame", {"socket_id": "s1", "payload": "p1"}),
    )
    await started.wait()
    await subscribed.stop()
    once_stopped = list(steps)
    subscribed.subscription().close()
    for _ in range(5):
        await anyio.lowlevel.checkpoint()

    assert once_stopped == ["first began", "first cancelled"]
    assert steps == ["first began", "first cancelled"]


@pytest.mark.anyio
async def test_closing_on_regrant_boundary_skips_siblings_and_credit_regrant() -> None:
    """Closing on the regrant boundary skips sibling listeners and `$/credit`."""
    engine = _Engine()
    steps: list[str] = []
    closed_in_listener = anyio.Event()
    opened = Opened("socket", "socket_id", lambda _err, _event: None)
    subscription: Subscription | None = None

    def first(frame: _FramePayload) -> None:
        steps.append(f"first {frame.payload}")
        if frame.payload == f"p{REGRANT - 1}":
            assert subscription is not None
            subscription.close()
            closed_in_listener.set()

    def second(frame: _FramePayload) -> None:
        steps.append(f"second {frame.payload}")

    def on_opened(payload: _OpenedPayload) -> None:
        events = opened.open(payload)
        events.listen("socket.frame", _FramePayload, first)
        events.listen("socket.frame", _FramePayload, second)

    order = Order()
    subscribed = subscribe(
        engine,
        "page.on",
        {"event": "socket"},
        Listening(
            event="page.socket",
            payload=_OpenedPayload,
            listener=on_opened,
            failed=lambda _err: None,
            ended=lambda _err: None,
            opened=opened,
        ),
        order,
    )
    subscription = subscribed.subscription()
    await engine.ready.wait()
    # 1 open event + (REGRANT - 1) frame events = REGRANT settled events total.
    events: list[tuple[str, object]] = [("page.socket", {"socket_id": "s1"})]
    events.extend(
        ("socket.frame", {"socket_id": "s1", "payload": f"p{i}"})
        for i in range(1, REGRANT)
    )
    engine.send_events(*events)
    await closed_in_listener.wait()
    for _ in range(5):
        await anyio.lowlevel.checkpoint()

    assert f"first p{REGRANT - 1}" in steps
    assert f"second p{REGRANT - 1}" not in steps
    assert engine.credits() == [CREDITS]

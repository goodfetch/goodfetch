"""`events.subscribe` redirect/reissue state machine and stream credit routing.

Extracted from `connection.py` so `ClientConnection.stream()` and `notify()`
remain generic transport methods without per-method string branching or
parallel dict probing (ADR 0055, spec 606).
"""

from __future__ import annotations

import contextlib
from dataclasses import dataclass
from typing import TYPE_CHECKING, Literal, Protocol, cast

import anyio

from goodfetch_collie_client._framing import object_members
from goodfetch_collie_client.generated.errors import CallCancelledError
from goodfetch_collie_client.goodfetch_error import BaseGoodfetchError, GoodfetchError
from goodfetch_collie_client.listeners import ResumedEvents

if TYPE_CHECKING:
    from collections.abc import Callable, Mapping

    from anyio.abc import ByteStream

    from goodfetch_collie_client._rpc import CallDeadline, Channel

EVENTS_SUBSCRIBE = "events.subscribe"
"""The stream of the Connection's own Subscription, which a reconnect resumes."""


class RedirectOwner(Protocol):
    """Redirect channel owner tracking whether the redirected transport dropped."""

    transport_ended: bool


class EventsStreamHost(Protocol):
    """Narrow host surface `stream_events` needs from `ClientConnection`."""

    @property
    def primary_channel(self) -> Channel: ...

    @property
    def engine_instance(self) -> str | None: ...

    @property
    def has_hello_params(self) -> bool: ...

    @property
    def is_ended(self) -> bool: ...

    @property
    def closing_started(self) -> bool: ...

    @property
    def stream_router(self) -> StreamRouter: ...

    @property
    def active_redirect_scopes(self) -> set[anyio.CancelScope]: ...

    async def open_redirect_channel(
        self,
        advertise_url: str,
        *,
        deadline: CallDeadline | None,
        original: GoodfetchError,
    ) -> tuple[ByteStream, Channel, RedirectOwner, str | None]: ...


@dataclass
class _StreamRoute:
    """Single-table routing and credit state for one active stream call ID."""

    mode: Literal["pending", "redirecting", "redirected", "events"]
    pending_credits: int = 0
    redirecting_credits: int = 0
    events_credits: int = 0
    track_events: bool = False
    target: tuple[Channel, int] | None = None


def _strict_int(value: object) -> int | None:
    if isinstance(value, int) and not isinstance(value, bool):
        return value
    return None


class StreamRouter:
    """Routes `$/credit` and stream notifications across primary and redirect links."""

    def __init__(self) -> None:
        """Starts with no tracked streams."""
        self._routes: dict[int, _StreamRoute] = {}

    def begin_pending(self, call_id: int) -> None:
        """Tracks initial credits granted on a primary stream before first item."""
        self._routes[call_id] = _StreamRoute(mode="pending")

    def pop_pending(self, call_id: int) -> int:
        """Removes a pending primary stream and returns credits granted so far."""
        route = self._routes.pop(call_id, None)
        return 0 if route is None else route.pending_credits

    def begin_events(self, call_id: int) -> None:
        """Tracks cumulative credits granted on an `events.subscribe` stream."""
        self._routes[call_id] = _StreamRoute(mode="events", track_events=True)

    def begin_redirect(self, call_id: int, initial_credits: int = 0) -> None:
        """Marks `call_id` as switching to a redirected channel."""
        existing = self._routes.get(call_id)
        if existing is not None and existing.track_events:
            existing.mode = "redirecting"
            existing.redirecting_credits = initial_credits
            existing.target = None
            return
        self._routes[call_id] = _StreamRoute(
            mode="redirecting", redirecting_credits=initial_credits
        )

    def attach_redirect(
        self, call_id: int, channel: Channel, redirected_id: int
    ) -> None:
        """Routes notifications for `call_id` to `(channel, redirected_id)`."""
        route = self._routes.get(call_id)
        if route is None:
            self._routes[call_id] = _StreamRoute(
                mode="redirected", target=(channel, redirected_id)
            )
            return
        route.mode = "redirected"
        route.target = (channel, redirected_id)

    def take_redirecting_credits(self, call_id: int) -> int:
        """Returns and resets credits accumulated while `call_id` was redirecting."""
        route = self._routes.get(call_id)
        if route is None:
            return 0
        credits_given = route.redirecting_credits
        route.redirecting_credits = 0
        return credits_given

    def events_credits(self, call_id: int) -> int:
        """Returns total credits granted so far on an `events.subscribe` stream."""
        route = self._routes.get(call_id)
        return 0 if route is None else route.events_credits

    def finish(self, call_id: int) -> None:
        """Removes all routing state for `call_id`."""
        self._routes.pop(call_id, None)

    async def route_notify(self, method: str, params: Mapping[str, object]) -> bool:
        """Intercepts a notification for a tracked stream; returns True if handled."""
        call_id = _strict_int(params.get("id"))
        if call_id is None:
            return False
        route = self._routes.get(call_id)
        if route is None:
            return False
        credits_given = (
            _strict_int(params.get("credits")) if method == "$/credit" else None
        )
        if route.track_events and credits_given is not None:
            route.events_credits += credits_given
        if route.mode == "redirected" and route.target is not None:
            redir_channel, redir_id = route.target
            await redir_channel.notify(method, {**params, "id": redir_id})
            return True
        if route.mode == "redirecting":
            if credits_given is not None:
                route.redirecting_credits += credits_given
            return True
        if route.mode == "pending" and credits_given is not None:
            route.pending_credits += credits_given
        return False


def run_moved_advertise_url(error: GoodfetchError) -> str | None:
    """Extracts `advertise_url` from a `run_moved` error's details, when present."""
    if error.code != "run_moved":
        return None
    details = error.details
    if not isinstance(details, dict):
        return None
    url = details.get("advertise_url")
    return url if isinstance(url, str) and url else None


def _last_read_of(value: object) -> dict[str, object] | None:
    """Extracts a wire `LastRead` dict when valid."""
    members = object_members(value)
    if members is None:
        return None
    instance = members.get("engine_instance")
    position = members.get("position")
    if (
        isinstance(instance, str)
        and isinstance(position, int)
        and not isinstance(position, bool)
    ):
        return {"engine_instance": instance, "position": position}
    return None


def _event_positions(params: object) -> list[int]:
    """Extracts event positions from a `$/events` batch in order."""
    members = object_members(params)
    events = None if members is None else members.get("events")
    if not isinstance(events, list):
        return []
    positions: list[int] = []
    for item in cast("list[object]", events):
        fields = object_members(item)
        if fields is None or not isinstance(fields.get("event"), str):
            continue
        pos = fields.get("position")
        if isinstance(pos, int) and not isinstance(pos, bool):
            positions.append(pos)
    return positions


def _stream_redirect_of(result: object) -> tuple[str, str] | None:
    """Extracts `(url, owner)` from a `SubscriptionEnded` `StreamRedirect`, if any."""
    members = object_members(result)
    if members is None:
        return None
    redirect = object_members(members.get("redirect"))
    if redirect is None:
        return None
    url = redirect.get("url")
    owner = redirect.get("owner")
    if isinstance(url, str) and isinstance(owner, str):
        return url, owner
    return None


def _stream_redirect_error(run_id: str | None, owner: str, url: str) -> GoodfetchError:
    """Builds the canonical `RunMovedError` for an unfollowed `StreamRedirect`."""
    from goodfetch_collie_client.generated.errors import RunMovedError

    details: dict[str, object] = {}
    if run_id is not None:
        details["run_id"] = run_id
    if owner:
        details["owner"] = owner
    if url:
        details["advertise_url"] = url
    return RunMovedError(
        f"the event Subscription redirected to Group member `{owner}`",
        fix="Reconnect to the owning Group member or check its `daemon.advertise_url`.",
        details=details,
    )


async def stream_events(
    host: EventsStreamHost,
    params: Mapping[str, object],
    notified: Callable[[str, object], None] | None,
    *,
    sent: Callable[[int], None] | None = None,
) -> object:
    """Runs `events.subscribe` with Run-scoped `StreamRedirect` (ADR 0055).

    Preserves `run_id` alongside `after` across relinks, enforces fail-closed
    single-hop guardrails, and re-issues on primary after a mid-stream drop.
    """
    router = host.stream_router
    primary = host.primary_channel
    base_params: dict[str, object] = {k: v for k, v in params.items() if k != "after"}
    raw_run_id = base_params.get("run_id")
    run_id: str | None = (
        raw_run_id if isinstance(raw_run_id, str) and raw_run_id else None
    )
    last_read: dict[str, object] | None = _last_read_of(params.get("after"))
    active_instance: str | None = host.engine_instance
    received = 0
    on_redirected_link = False
    received_on_redirect = False
    reissued_without_event = False
    orig_id: int | None = None
    active_stream: ByteStream | None = None
    active_channel: Channel = primary
    active_owner: RedirectOwner | None = None

    def handle_notified(note_method: str, note_params: object) -> None:
        nonlocal active_instance, last_read, received, received_on_redirect
        nonlocal reissued_without_event
        if note_method == "$/events":
            if not on_redirected_link:
                active_instance = host.engine_instance
            positions = _event_positions(note_params)
            if positions:
                received += len(positions)
                if on_redirected_link:
                    received_on_redirect = True
                    reissued_without_event = False
                if active_instance is not None:
                    last_read = {
                        "engine_instance": active_instance,
                        "position": positions[-1],
                    }
        if notified is not None:
            notified(note_method, note_params)

    def call_params() -> dict[str, object]:
        return (
            {**base_params}
            if last_read is None
            else {**base_params, "after": last_read}
        )

    async def close_active_stream() -> None:
        nonlocal active_stream
        stream_to_close = active_stream
        active_stream = None
        if stream_to_close is not None:
            with anyio.CancelScope(shield=True):
                with contextlib.suppress(OSError):
                    await stream_to_close.send_eof()
                await stream_to_close.aclose()

    async def run_on_channel(
        channel: Channel, *, is_primary: bool, first_call: bool
    ) -> object:
        nonlocal orig_id
        sent_event = anyio.Event()
        call_id_holder: list[int] = []
        initial_outstanding: list[int] = []

        def on_call_sent(call_id: int) -> None:
            nonlocal orig_id
            call_id_holder.append(call_id)
            if first_call:
                orig_id = call_id
                router.begin_events(call_id)
                if sent is not None:
                    sent(call_id)
            elif orig_id is not None:
                total_granted = router.events_credits(orig_id)
                initial_outstanding.append(max(0, total_granted - received))
                router.attach_redirect(orig_id, channel, call_id)
                router.take_redirecting_credits(orig_id)
            sent_event.set()

        async def grant_outstanding() -> None:
            await sent_event.wait()
            if not call_id_holder or not initial_outstanding:
                return
            outstanding = initial_outstanding[0]
            if outstanding > 0:
                await channel.notify(
                    "$/credit", {"id": call_id_holder[0], "credits": outstanding}
                )

        req_params = call_params()
        if is_primary and primary.relinks:
            resumed = ResumedEvents(
                None,
                lambda: host.engine_instance,
                base_params=base_params,
                initial_after=last_read,
            )

            def primary_notified(note_method: str, note_params: object) -> None:
                resumed.notified(note_method, note_params)
                handle_notified(note_method, note_params)

            if first_call:
                return await channel.stream(
                    EVENTS_SUBSCRIBE,
                    req_params,
                    primary_notified,
                    sent=on_call_sent,
                    resume=resumed,
                )
            result: object = None
            err: Exception | BaseGoodfetchError | None = None
            async with anyio.create_task_group() as group:
                group.start_soon(grant_outstanding)
                try:
                    result = await channel.stream(
                        EVENTS_SUBSCRIBE,
                        req_params,
                        primary_notified,
                        sent=on_call_sent,
                        resume=resumed,
                    )
                except (Exception, BaseGoodfetchError) as exc:
                    err = exc
                group.cancel_scope.cancel()
            if err is not None:
                raise err
            return result

        if first_call:
            return await channel.stream(
                EVENTS_SUBSCRIBE, req_params, handle_notified, sent=on_call_sent
            )
        result = None
        err = None
        with anyio.CancelScope() as redirect_scope:
            if not is_primary:
                host.active_redirect_scopes.add(redirect_scope)
            try:
                async with anyio.create_task_group() as group:
                    group.start_soon(grant_outstanding)
                    try:
                        result = await channel.stream(
                            EVENTS_SUBSCRIBE,
                            req_params,
                            handle_notified,
                            sent=on_call_sent,
                        )
                    except (Exception, BaseGoodfetchError) as exc:
                        err = exc
                    group.cancel_scope.cancel()
            finally:
                host.active_redirect_scopes.discard(redirect_scope)
        if redirect_scope.cancelled_caught and err is None:
            raise CallCancelledError(
                "the call's Connection was closed",
                details={"by": "program", "closed": "connection"},
            )
        if err is not None:
            raise err
        return result

    first_call = True
    try:
        while True:
            try:
                value = await run_on_channel(
                    active_channel,
                    is_primary=not on_redirected_link,
                    first_call=first_call,
                )
                first_call = False
                redirect = _stream_redirect_of(value)
                if redirect is None:
                    return value
                url, owner_name = redirect
                redirect_err = _stream_redirect_error(run_id, owner_name, url)
                if on_redirected_link or run_id is None or not host.has_hello_params:
                    raise redirect_err
                if orig_id is not None:
                    router.begin_redirect(orig_id)
                (
                    active_stream,
                    active_channel,
                    active_owner,
                    target_instance,
                ) = await host.open_redirect_channel(
                    url, deadline=None, original=redirect_err
                )
                on_redirected_link = True
                received_on_redirect = False
                active_instance = target_instance
            except GoodfetchError as error:
                first_call = False
                if (
                    on_redirected_link
                    and run_id is not None
                    and active_owner is not None
                    and active_owner.transport_ended
                    and not host.is_ended
                    and not host.closing_started
                    and (received_on_redirect or not reissued_without_event)
                ):
                    if orig_id is not None:
                        router.begin_redirect(orig_id)
                    await close_active_stream()
                    active_owner = None
                    reissued_without_event = not received_on_redirect
                    on_redirected_link = False
                    received_on_redirect = False
                    active_channel = primary
                    active_instance = host.engine_instance
                    continue
                advertise_url = (
                    None
                    if on_redirected_link or run_id is None or not host.has_hello_params
                    else run_moved_advertise_url(error)
                )
                if advertise_url is not None:
                    if orig_id is not None:
                        router.begin_redirect(orig_id)
                    (
                        active_stream,
                        active_channel,
                        active_owner,
                        target_instance,
                    ) = await host.open_redirect_channel(
                        advertise_url, deadline=None, original=error
                    )
                    on_redirected_link = True
                    received_on_redirect = False
                    active_instance = target_instance
                    continue
                raise
    finally:
        if orig_id is not None:
            router.finish(orig_id)
        await close_active_stream()

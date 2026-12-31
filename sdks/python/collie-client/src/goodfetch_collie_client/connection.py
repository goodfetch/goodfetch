"""The Connection every Product's Connection type is built on (ADRs 0078 and 0095).

It opens with `hello`, naming the Product the Client needs, its version and
the form `python`, and holds the engine's answer; then it sets the
Connection's Limits, each a `usage.set` on scope `connection` (ADR 0080),
and a refused one fails the opening. It starts Runs and closes
them before itself; and once closed, every call fails with `closed`. The
only check of the engine's answers is the protocol version's (STYLE.md).
TypeScript's `client-connection.ts` is its twin.
"""

from __future__ import annotations

import base64
import contextlib
import logging
import math
import os
from dataclasses import dataclass, field
from pathlib import Path
from typing import TYPE_CHECKING, Literal, Protocol, TypeVar, cast

import anyio
import anyio.to_thread

from goodfetch_collie_client._attached_engine import EngineExit
from goodfetch_collie_client._events_stream import (
    EVENTS_SUBSCRIBE,
    RedirectOwner,
    StreamRouter,
    run_moved_advertise_url,
    stream_events,
)
from goodfetch_collie_client._framing import object_members
from goodfetch_collie_client._once import Once
from goodfetch_collie_client._opening_loop import OpeningLoop
from goodfetch_collie_client._opening_process import OpeningProcess
from goodfetch_collie_client._project_file import ProjectTimeout
from goodfetch_collie_client._relink import RESENT, ChannelRelinking
from goodfetch_collie_client._remote_transport import (
    open_remote_transport,
    parse_redirect_address,
)
from goodfetch_collie_client._rpc import (
    CallDeadline,
    Channel,
    ChannelBounds,
    InvalidLine,
    ReadFailed,
    WriteFailed,
    phase_exceeded,
    setting_limit_of,
)
from goodfetch_collie_client._shared_subscription import SharedSubscription
from goodfetch_collie_client._trace_context import carry, current, untraced
from goodfetch_collie_client.caller import result_of
from goodfetch_collie_client.generated.connection import (
    PRODUCT_VERSION,
    PROTOCOL_VERSION,
)
from goodfetch_collie_client.generated.errors import (
    CallCancelledError,
    ClosedError,
    DeadlineExceededError,
    EngineExitedError,
    EngineOutputInvalidError,
    ProtocolVersionUnsupportedError,
    RecordingInvalidError,
    ReplayNotAllowedError,
)
from goodfetch_collie_client.generated.operations import (
    DEPRECATED_OPERATIONS,
    EXPERIMENTAL_OPERATIONS,
    AsyncCollieOperations,
)
from goodfetch_collie_client.generated.settings import DEPRECATED_SETTINGS
from goodfetch_collie_client.goodfetch_error import (
    BaseGoodfetchError,
    GoodfetchError,
    mark_local_validation,
    runtime_message,
)
from goodfetch_collie_client.handle import NotGiven, not_given, timeout_of
from goodfetch_collie_client.handlerless import target_on_wire
from goodfetch_collie_client.host_logging import (
    CLIENT_LOGGER,
    RUN_LOGGER,
    log_engine_event,
    log_level_wire,
)
from goodfetch_collie_client.limits import Limits, limit_list
from goodfetch_collie_client.listeners import MAX_LISTENER_QUEUE
from goodfetch_collie_client.markers import warn_deprecated_settings, warn_entry
from goodfetch_collie_client.portal import (
    CONNECT_AGAIN,
    CONNECTION_CLOSED,
    closed_error,
)
from goodfetch_collie_client.run import AsyncRun, explain_params
from goodfetch_collie_client.run_view import AsyncRunView
from goodfetch_collie_client.secrets import (
    SECRETS_RESOLVE,
    serve_secret_resolver,
)
from goodfetch_collie_client.settings import settings_on_wire

if TYPE_CHECKING:
    from collections.abc import Awaitable, Callable, Iterable, Mapping, Sequence
    from datetime import timedelta

    from anyio.abc import ByteStream
    from pydantic import BaseModel, JsonValue

    from goodfetch_collie_client._attached_engine import AttachedEngine
    from goodfetch_collie_client._project_file import ConnectTimeout, ProjectFile
    from goodfetch_collie_client._relink import Reconnect, ResumableStream
    from goodfetch_collie_client._rpc import ServedRequest, TransportEnd
    from goodfetch_collie_client.generated.models import (
        ConvertParams,
        ConvertResult,
        Product,
        ProjectSettings,
        Recording,
        RunLimit,
        RunStarted,
        SettingLimit,
        SettingsExplanation,
        UsageSetParams,
    )
    from goodfetch_collie_client.generated.settings import RunSettings
    from goodfetch_collie_client.goodfetch_error import ErrorClass
    from goodfetch_collie_client.handlerless import CatalogTarget
    from goodfetch_collie_client.secrets import AsyncSecretResolver

__all__ = ["ClientConnection", "EngineFallback", "EngineInfo", "closed_error"]

_StartedRun = TypeVar("_StartedRun", bound=AsyncRun)

CONNECT_TIMEOUT = 30_000
"""How long opening waits for `hello`'s answer, in milliseconds (ADR 0083).

`timeout.connect`'s default, when `connect()`'s `timeout` is left out.
"""

CLOSE_TIMEOUT = 30.0
"""How long `close()` waits for an engine to stop, in seconds (ADR 0080).

`timeout.close`'s default.
"""

EXIT_GRACE = 2.0
"""How long an ended transport waits for its engine's exit status, in seconds."""

LOG = "$/log"
"""The notification that carries one of the engine's log events."""


EngineKind = Literal["attached", "daemon", "remote"]
"""How an engine is reached.

An Attached engine the Connection started, the Daemon of this machine, or a
remote Daemon.
"""


@dataclass(frozen=True)
class EngineFallback:
    """Why `auto` ran another engine than the Daemon it found, and what to do."""

    cause: str
    """Why it did."""
    fix: str
    """What to do about it."""


@dataclass(frozen=True)
class EngineInfo:
    """The engine a Connection reached, fixed when it opened (G6).

    It never holds a Daemon's token.
    """

    kind: EngineKind
    """How it is reached."""
    product: Product | str
    """The engine's Product, a newer one kept.

    `foxhound` serves a Collie Connection too (ADR 0095).
    """
    version: str
    """The engine's Product version, reported, never compared (ADR 0090)."""
    protocol_version: str
    """The protocol version `major.minor` it speaks."""
    project_file: str | None
    """The project file `connect()` read and carries to the engine (ADR 0083).

    By its absolute path, or `None` when it read none.
    """
    home: str | None
    """The Goodfetch home the engine runs in.

    `None` for a remote Daemon, or when none is known.
    """
    engine_path: str | None
    """The executable started, or `None` when none was."""
    url: str | None
    """Where a Daemon was reached.

    A remote one's URL, or this machine's socket path or loopback address;
    `None` for an Attached engine.
    """
    fallback: EngineFallback | None
    """Why `auto` ran another engine than the Daemon it found, and what to do.

    `None` when it ran the one it chose.
    """


@dataclass(frozen=True)
class Reached:
    """How a Connection's engine was reached, which `engine` reports."""

    kind: EngineKind
    """How it is reached."""
    home: str | None
    """The Goodfetch home it runs in, or `None` when none is known."""
    url: str | None
    """Where a Daemon was reached, or `None` for an Attached engine."""
    fallback: EngineFallback | None = None
    """Why `auto` ran an Attached engine in place of the Daemon it found (ADR 0098).

    `None` when it ran the one it chose.
    """


class _OpenRedirect(Protocol):
    async def __call__(
        self,
        advertise_url: str,
        *,
        deadline: CallDeadline | None,
        original: GoodfetchError,
    ) -> tuple[ByteStream, Channel, RedirectOwner, str | None]: ...


class _EventsStreamAdapter:
    """Private `EventsStreamHost` adapter over `ClientConnection` internals."""

    def __init__(
        self,
        *,
        primary_channel: Channel,
        engine_instance: Callable[[], str | None],
        has_hello_params: Callable[[], bool],
        is_ended: Callable[[], bool],
        closing_started: Callable[[], bool],
        stream_router: StreamRouter,
        active_redirect_scopes: set[anyio.CancelScope],
        open_redirect_channel: _OpenRedirect,
    ) -> None:
        self._primary_channel = primary_channel
        self._engine_instance = engine_instance
        self._has_hello_params = has_hello_params
        self._is_ended = is_ended
        self._closing_started = closing_started
        self._stream_router = stream_router
        self._active_redirect_scopes = active_redirect_scopes
        self._open_redirect_channel = open_redirect_channel

    @property
    def primary_channel(self) -> Channel:
        return self._primary_channel

    @property
    def engine_instance(self) -> str | None:
        return self._engine_instance()

    @property
    def has_hello_params(self) -> bool:
        return self._has_hello_params()

    @property
    def is_ended(self) -> bool:
        return self._is_ended()

    @property
    def closing_started(self) -> bool:
        return self._closing_started()

    @property
    def stream_router(self) -> StreamRouter:
        return self._stream_router

    @property
    def active_redirect_scopes(self) -> set[anyio.CancelScope]:
        return self._active_redirect_scopes

    async def open_redirect_channel(
        self,
        advertise_url: str,
        *,
        deadline: CallDeadline | None,
        original: GoodfetchError,
    ) -> tuple[ByteStream, Channel, RedirectOwner, str | None]:
        return await self._open_redirect_channel(
            advertise_url, deadline=deadline, original=original
        )


ATTACHED_ELSEWHERE = Reached("attached", None, None)
"""An Attached engine with no home known, as over a transport a test gives."""


@dataclass(frozen=True)
class DaemonHello:
    """What a Daemon's `hello` takes beyond an Attached engine's."""

    token: str = field(repr=False)
    """The Daemon's token, which `hello` carries and nothing else holds."""
    closed_at_hello: Callable[[], GoodfetchError]
    """What fails the opening when the Daemon closes before it answers."""


@dataclass(frozen=True)
class WorkerTarget:
    """How an extra worker process reaches this Connection's engine (ADR 0024)."""

    kind: Literal["private", "daemon", "remote"]
    transport: Literal["unix", "tcp", "ws"]
    address: str
    token_file: str | None = None
    token: str | None = field(default=None, repr=False)


class ClientConnection:
    """The common Connection under each Product's Connection type."""

    def __init__(
        self,
        transport: ByteStream,
        engine: AttachedEngine | None,
        error_classes: Mapping[str, ErrorClass],
        close_timeout: float,
        reached: Reached = ATTACHED_ELSEWHERE,
        listener_queue: int = MAX_LISTENER_QUEUE,
        bounds: ChannelBounds | None = None,
        project: ProjectFile | None = None,
        *,
        needs: Product | str,
        worker_target: WorkerTarget | None = None,
        resolve_secret: AsyncSecretResolver | None = None,
        cafile: str | None = None,
    ) -> None:
        """Takes the transport, its engine when one started, and the code classes.

        The running event loop is the only one that may use it, and `needs`
        names the Product whose sync client its `event_loop_mismatch` names.
        `reached` says how the engine was reached, which `engine` reports;
        `listener_queue`, already checked, bounds the queue of each listener
        of its own Subscription, and `bounds`, already checked, its calls.
        `project` is the project file `connect()` read, which each Run's
        start and `config.explain` carry.
        """
        self._engine = engine
        self._reached = reached
        self._worker_target: WorkerTarget | None = worker_target
        self._project: ProjectSettings | None = (
            None if project is None else project.carried
        )
        self._opener = OpeningProcess()
        self._opening_loop = OpeningLoop(needs)
        self._error_classes = error_classes
        self._bounds = bounds
        self._channel = Channel(transport, self, error_classes, bounds)
        self._operations = AsyncCollieOperations(self)
        self._runs: dict[AsyncRun, None] = {}
        self._served: dict[str, Callable[[ServedRequest], None]] = {}
        """What serves the engine's requests of each method, by `serve`."""
        if resolve_secret is not None:
            self._served[SECRETS_RESOLVE] = serve_secret_resolver(resolve_secret)
        self._published = SharedSubscription(self, listener_queue)
        self._info: EngineInfo | None = None
        self._ended = False
        self._closing = Once()
        self._runs_closed = False
        """Whether the close got past its Runs, after which no link is reached again.

        A Run closing while the link is down waits for it to be reached
        again, as TypeScript's `#closeInOrder` does (spec 606).
        """
        self._close_timeout = close_timeout
        self._log_level: str = log_level_wire()
        """The level of the engine's logs the engine was last told.

        By `hello` or `connection.set_log_level`.
        """
        self._hello_params: dict[str, object] | None = None
        """What `hello` sent, which reaching the engine again sends again."""
        self._engine_instance: str | None = None
        """The engine instance the last `hello` answered from."""
        self._default_empty_replay = False
        """Whether Runs without `recording` replay an empty one (`TestEngine`)."""
        self._cafile = cafile
        """Optional `SSL_CERT_FILE` PEM bundle preserved across redirects."""
        self._connect_timeout: ConnectTimeout = not_given
        """`timeout.connect` value shared by redirect handshakes."""
        self._stream_router = StreamRouter()
        """Routes `$/credit` and stream notifications across primary and redirects."""
        self._active_redirect_scopes: set[anyio.CancelScope] = set()
        """Cancel scopes of in-flight redirected streams aborted on `close()`."""

    def enable_empty_replay_by_default(self) -> None:
        """Marks this Connection as belonging to a `TestEngine` (ADR 0105)."""
        self._default_empty_replay = True

    async def prepare_recording(
        self, recording: Recording | None
    ) -> tuple[Recording | None, str | None]:
        """Reads a replay recording's bytes or applies `TestEngine`'s empty default."""
        is_remote = self._info is not None and self._info.kind == "remote"
        return await _prepare_recording(
            recording, self._default_empty_replay, is_remote=is_remote
        )

    @classmethod
    async def open(
        cls,
        transport: ByteStream,
        *,
        needs: Product | str,
        error_classes: Mapping[str, ErrorClass],
        engine: AttachedEngine | None = None,
        reached: Reached = ATTACHED_ELSEWHERE,
        daemon: DaemonHello | None = None,
        close_timeout: float = CLOSE_TIMEOUT,
        limits: Sequence[RunLimit] = (),
        connect_timeout: ConnectTimeout = not_given,
        connect_started_at: float | None = None,
        listener_queue: int = MAX_LISTENER_QUEUE,
        settings: Mapping[str, object] | None = None,
        bounds: ChannelBounds | None = None,
        reconnect: Reconnect | None = None,
        project: ProjectFile | None = None,
        handlers: Mapping[str, Sequence[str]] | None = None,
        serve_handlers: Mapping[str, Callable[[ServedRequest], None]] | None = None,
        worker_target: WorkerTarget | None = None,
        resolve_secret: AsyncSecretResolver | None = None,
        cafile: str | None = None,
    ) -> ClientConnection:
        """Opens a Connection over `transport`, finishing `hello` before it returns.

        Then each of `limits`, the wire's list of the Connection's Limits,
        is set on it. `reached` says how the engine was reached, and
        `daemon` gives a Daemon's token, which `hello` carries, as it
        carries `settings`, the Connection's own (ADR 0083), typed by the
        Product's package, by their wire spelling. A key the engine refuses,
        such as one outside the Connection's scope
        (`setting_not_applicable`), fails the opening with the engine's
        error. `listener_queue`, already checked by
        `listener_queue_of`, bounds the queue of each listener of its own
        Subscription; `bounds`, already checked by `bounds_of`, bound its
        calls from `hello` on, the defaults' when left out.
        `connect_timeout`, already checked by `timeout_of`, or the project
        file's, is how many
        milliseconds `hello` waits for its answer: `timeout.connect`'s 30 s
        when left out, none for `None`, counted from `connect_started_at`,
        on anyio's clock, when given, as for a Daemon a refused one handed
        over to (ADR 0098), else from now. A refused Product, protocol version
        or Limit raises here, once the transport and its engine are ended;
        so does a cancelled opening, and a `hello` unanswered within
        `connect_timeout`, with `DeadlineExceededError`. A Daemon that
        closes the Connection before it answers `hello`, as one does for a
        token it does not take, fails it with `daemon`'s `closed_at_hello`.
        With `reconnect`, once opened, a dropped link is reached again
        (spec 606), as `_reconnect_with` says. `project` is the project file
        `connect()` read (ADR 0083), which each Run's start and
        `config.explain` carry and `engine` names; none when left out.
        """
        connection = cls(
            transport,
            engine,
            error_classes,
            close_timeout,
            reached,
            listener_queue,
            bounds,
            project,
            needs=needs,
            worker_target=worker_target,
            resolve_secret=resolve_secret,
            cafile=cafile,
        )
        connection._connect_timeout = connect_timeout
        if serve_handlers is not None:
            for method, served in serve_handlers.items():
                connection.serve(method, served)
        try:
            # The Connection's own, for every caller: no Trace context (ADR 0132).
            with untraced():
                await connection._hello(
                    needs,
                    daemon,
                    connect_timeout,
                    anyio.current_time()
                    if connect_started_at is None
                    else connect_started_at,
                    settings,
                    handlers,
                )
                for limit in limits:
                    await connection._set_limit(limit)
        except BaseException:
            with anyio.CancelScope(shield=True):
                await connection._end()
            raise
        # Only an engine that answered `hello` is reached again: one that closes
        # the link before it answers refuses the Client, as for a wrong token.
        if reconnect is not None:
            connection._reconnect_with(reconnect, limits, connect_timeout)
        return connection

    def _reconnect_with(
        self,
        reconnect: Reconnect,
        limits: Sequence[RunLimit],
        connect_timeout: ConnectTimeout,
    ) -> None:
        """Reaches the engine again through `reconnect` whenever the link drops.

        Within `timeout.connect` of the drop, it greets the engine with the
        same `hello`, the level of its logs the current one, and sets the
        Connection's `limits` again (spec 606).
        """
        classes = reconnect.operation_classes
        connect_ms = _connect_timeout_ms(connect_timeout)
        url = self._reached.url

        async def greet(call: Callable[[str, object], Awaitable[object]]) -> None:
            if self._hello_params is None:
                message = "invariant: an open Connection has finished its hello"
                raise TypeError(message)
            params: dict[str, object] = {
                **self._hello_params,
                "log_level": self._log_level,
            }
            try:
                self._greeted(await call("hello", params))
                for limit in limits:
                    await call("usage.set", _wire(_usage_set_params(limit)))
            except GoodfetchError:
                self._ended = True
                raise
            logging.getLogger(CLIENT_LOGGER).info(
                "The Connection reached the engine at %s again after its link dropped.",
                url or "its address",
                extra={"url": url},
            )

        def gave_up(cause: BaseException | None) -> GoodfetchError:
            self._ended = True
            error = ClosedError(
                runtime_message(
                    "the Connection's link to the engine dropped, and reaching the"
                    " engine again failed within timeout.connect",
                    fix=CONNECT_AGAIN,
                ),
                fix=CONNECT_AGAIN,
            )
            error.__cause__ = cause
            return error

        self._channel.relink_with(
            ChannelRelinking(
                resends=lambda method: classes.get(method) in RESENT,
                within=None if connect_ms is None else connect_ms / 1000,
                closing=lambda: self._runs_closed,
                reopen=reconnect.reopen,
                greet=greet,
                gave_up=gave_up,
            )
        )

    @property
    def engine(self) -> EngineInfo:
        """The engine reached."""
        if self._info is None:
            message = "invariant: an open Connection has finished its hello"
            raise TypeError(message)
        return self._info

    async def call(
        self,
        operation: str,
        params: BaseModel,
        *,
        timeout_setting: str | None = None,
        resend: bool = True,
        dispatch_timeout: timedelta | None = None,
        on_dispatch: Callable[[], None] | None = None,
    ) -> object:
        """Sends one call and returns its result as the engine sent it.

        `timeout_setting` is the setting the call's own `timeout` sets, such
        as `timeout.navigation`, which bounds its queued wait (either from
        its explicit `timeout` or from `hello`'s resolved `timeouts`).
        Run-lifetime openers (`run.start`, `recipe.start`, `catalog_run.start`,
        `crawl.start`) never treat `timeout` as a queued call-wait deadline;
        pass `dispatch_timeout` to bound their client-side wait without
        rewriting `timeout.run`.
        The engine's answers are not validated beyond `hello`'s protocol
        version (STYLE.md), nor are the params, which the engine checks. It
        carries its caller's Trace context (ADR 0132).
        """
        self.ensure_owner(operation)
        wire = carry(_wire(params), current())
        if dispatch_timeout is not None:
            ms = timeout_of(dispatch_timeout, "timeout.run")
            deadline: CallDeadline | None = (
                None
                if ms is None
                else CallDeadline(
                    key="timeout.run", value=ms, rewrite_timeout_param=False
                )
            )
        else:
            deadline = (
                None
                if timeout_setting is None or operation in _RUN_LIFETIME_OPENERS
                else _deadline_of(timeout_setting, wire, allow_setting=True)
            )
        return await self._call_with_redirect(
            operation,
            wire,
            deadline=deadline,
            resend=resend,
            on_dispatch=on_dispatch,
        )

    async def raw(self, operation: str, params: Mapping[str, object]) -> JsonValue:
        """Sends the raw call `operation` (ADR 0099), unless the Connection is closed.

        Its params and its result are the wire's JSON, unconverted; for
        operations other than Run-lifetime openers (`run.start`, `recipe.start`,
        `catalog_run.start`, `crawl.start`), an explicit positive integer
        `timeout` bounds its wait in the queue and is reduced by the time
        spent queued before dispatch.
        """
        self.ensure_owner(operation)
        self.ensure_open(operation)
        deadline = (
            None
            if operation in _RUN_LIFETIME_OPENERS
            else _deadline_of("timeout", params)
        )
        result = await self._call_with_redirect(
            operation,
            carry(params, current()),
            deadline=deadline,
        )
        # Engine answers are not validated beyond `hello`'s protocol version
        # (STYLE.md): a result is the JSON the channel decoded.
        return cast("JsonValue", result)

    async def _call_with_redirect(
        self,
        operation: str,
        wire: Mapping[str, object],
        *,
        deadline: CallDeadline | None = None,
        resend: bool = True,
        on_dispatch: Callable[[], None] | None = None,
    ) -> object:
        """Sends `operation` and follows a `run_moved` redirect once (ADR 0055)."""
        outcome = await self._channel.call_outcome(
            operation,
            wire,
            deadline=deadline,
            resend=resend,
            on_dispatch=on_dispatch,
        )
        if outcome.ok:
            return outcome.value
        error = outcome.error
        if error is None:
            message = "invariant: failed CallOutcome always carries an error"
            raise TypeError(message)
        if not isinstance(error, GoodfetchError):
            raise error
        advertise_url = run_moved_advertise_url(error)
        if advertise_url is None or self._hello_params is None:
            raise error
        return await self._follow_run_moved(
            advertise_url,
            operation,
            wire,
            deadline=deadline,
            first_dispatched_timeout_ms=outcome.first_dispatched_timeout_ms,
            client_expires_at=outcome.client_expires_at,
            original=error,
        )

    async def _open_redirect_channel(
        self,
        advertise_url: str,
        *,
        deadline: CallDeadline | None,
        original: GoodfetchError,
        call_budget_ms: int | None = None,
    ) -> tuple[ByteStream, Channel, _RedirectChannelOwner, str | None]:
        """Opens a temporary redirected WebSocket channel and completes `hello`.

        Validates `advertise_url` via `parse_redirect_address` (raising
        `original` if refused), preserves `SSL_CERT_FILE`, bounds open + `hello`
        by the tighter of `timeout.connect` and `call_budget_ms` (or
        `deadline.value`), registers the handshake scope with
        `_active_redirect_scopes` so `close()` cancels in-flight dials,
        refreshes target defaults, and checks `speaks()` on `hello`.
        """
        address = parse_redirect_address(advertise_url)
        if address is None or self._hello_params is None:
            raise original
        connect_ms = _connect_timeout_ms(self._connect_timeout)
        call_ms = (
            call_budget_ms
            if call_budget_ms is not None
            else (deadline.value if deadline is not None else None)
        )
        bound_ms: int | None = connect_ms
        if call_ms is not None and (bound_ms is None or call_ms < bound_ms):
            bound_ms = call_ms
        started_at = anyio.current_time()
        handshake_deadline = (
            float("inf") if bound_ms is None else started_at + bound_ms / 1000
        )
        stream: ByteStream | None = None
        channel: Channel | None = None
        owner = _RedirectChannelOwner(self)
        target_instance: str | None = None
        hello: dict[str, object] = {**self._hello_params, "log_level": self._log_level}
        with anyio.CancelScope(deadline=handshake_deadline) as handshake:
            self._active_redirect_scopes.add(handshake)
            try:
                if self._closing.started:
                    raise CallCancelledError(
                        "the call's Connection was closed",
                        details={"by": "program", "closed": "connection"},
                    )
                stream = await open_remote_transport(
                    address.ws_url, cafile=self._cafile, address=address
                )
                channel = Channel(stream, owner, self._error_classes, self._bounds)
                try:
                    answer = await channel.call("hello", hello)
                    fields, _ = _check_protocol_version(answer)
                    cap = fields.get("max_calls_in_flight")
                    channel.cap_calls_in_flight(
                        cap
                        if isinstance(cap, int)
                        and not isinstance(cap, bool)
                        and cap >= 1
                        else None
                    )
                    channel.bound_by_timeout_settings(
                        _timeout_settings_of(fields.get("timeouts"))
                    )
                    raw_instance = fields.get("engine_instance")
                    target_instance = (
                        raw_instance if isinstance(raw_instance, str) else None
                    )
                except BaseException:
                    with anyio.CancelScope(shield=True):
                        with contextlib.suppress(OSError):
                            await stream.send_eof()
                        await stream.aclose()
                    raise
            finally:
                self._active_redirect_scopes.discard(handshake)
        if handshake.cancelled_caught:
            if stream is not None:
                with anyio.CancelScope(shield=True):
                    with contextlib.suppress(OSError):
                        await stream.send_eof()
                    await stream.aclose()
            if self._closing.started:
                raise CallCancelledError(
                    "the call's Connection was closed",
                    details={"by": "program", "closed": "connection"},
                )
            connect = connect_limit(self._connect_timeout)
            if connect is not None and bound_ms == connect[0]:
                limit = connect[1]
            else:
                from goodfetch_collie_client.generated.models import (
                    RunOrigin,
                    SettingLimit,
                    SettingsLayer,
                )

                limit = SettingLimit(
                    key=("timeout.connect" if deadline is None else deadline.key),
                    value=bound_ms or 0,
                    layer=SettingsLayer.run,
                    origin=RunOrigin.argument,
                )
            raise phase_exceeded(
                f"{limit.key} ({bound_ms} ms) passed before the Group member at "
                f"{advertise_url} completed the redirected handshake",
                fix=(
                    "Raise connect()'s timeout, or check why the target Group member "
                    f"at {advertise_url} did not answer."
                ),
                limit=limit,
                started_at=started_at,
                waited_for="hello",
            )
        if stream is None or channel is None:
            message = "invariant: completed redirect handshake has stream and channel"
            raise TypeError(message)
        return stream, channel, owner, target_instance

    async def _follow_run_moved(
        self,
        advertise_url: str,
        operation: str,
        wire: Mapping[str, object],
        *,
        deadline: CallDeadline | None,
        first_dispatched_timeout_ms: int | None = None,
        client_expires_at: float | None = None,
        original: GoodfetchError,
    ) -> object:
        """Follows a `run_moved` redirect to `advertise_url` once (ADR 0038, ADR 0055).

        For engine-kept explicit timeouts, sends any reduced
        `first_dispatched_timeout_ms` untouched as wire `params["timeout"]`
        without subtracting redirect RTT or handshake duration; for Client-kept
        deadlines (`rewrite_timeout_param=False`, e.g. `dispatch_timeout`),
        fails closed when already expired and carries remaining wall budget
        (1 ms floor) across handshake and redirected call without mutating wire
        `params["timeout"]`.
        """
        client_deadline_value = (
            deadline.value
            if deadline is not None
            and not deadline.rewrite_timeout_param
            and deadline.value is not None
            and client_expires_at is not None
            else None
        )
        handshake_budget_ms = first_dispatched_timeout_ms
        if (
            deadline is not None
            and client_deadline_value is not None
            and client_expires_at is not None
        ):
            remaining_before = client_expires_at - anyio.current_time()
            if remaining_before <= 0:
                raise self._client_deadline_exceeded(
                    operation, deadline.key, client_deadline_value, client_expires_at
                )
            handshake_budget_ms = max(1, math.ceil(remaining_before * 1000))
        stream, channel, _, _ = await self._open_redirect_channel(
            advertise_url,
            deadline=deadline,
            call_budget_ms=handshake_budget_ms,
            original=original,
        )
        if (
            deadline is not None
            and client_deadline_value is not None
            and client_expires_at is not None
        ):
            remaining_after = client_expires_at - anyio.current_time()
            if remaining_after <= 0:
                with anyio.CancelScope(shield=True):
                    with contextlib.suppress(OSError):
                        await stream.send_eof()
                    await stream.aclose()
                raise self._client_deadline_exceeded(
                    operation, deadline.key, client_deadline_value, client_expires_at
                )
            redirect_wire: Mapping[str, object] = wire
            redirect_deadline: CallDeadline | None = CallDeadline(
                key=deadline.key,
                value=max(1, math.ceil(remaining_after * 1000)),
                rewrite_timeout_param=False,
            )
        else:
            redirect_wire = (
                {**wire, "timeout": first_dispatched_timeout_ms}
                if first_dispatched_timeout_ms is not None
                else wire
            )
            redirect_deadline = (
                CallDeadline(
                    key=deadline.key,
                    value=first_dispatched_timeout_ms,
                    rewrite_timeout_param=deadline.rewrite_timeout_param,
                )
                if first_dispatched_timeout_ms is not None and deadline is not None
                else deadline
            )
        try:
            return await channel.call(
                operation, redirect_wire, deadline=redirect_deadline
            )
        finally:
            with anyio.CancelScope(shield=True):
                with contextlib.suppress(OSError):
                    await stream.send_eof()
                await stream.aclose()

    def _client_deadline_exceeded(
        self,
        operation: str,
        key: str,
        value: int,
        client_expires_at: float,
        *,
        limit: SettingLimit | None = None,
    ) -> DeadlineExceededError:
        from goodfetch_collie_client.generated.models import (
            RunOrigin,
            SettingLimit,
            SettingsLayer,
        )

        started_at = client_expires_at - value / 1000
        elapsed = max(0, round((anyio.current_time() - started_at) * 1000))
        resolved_limit = (
            limit
            if limit is not None
            else SettingLimit(
                key=key,
                value=value,
                layer=SettingsLayer.run,
                origin=RunOrigin.argument,
            )
        )
        return DeadlineExceededError(
            f"the call waited {value} ms after dispatch without an answer",
            code="deadline_exceeded",
            group="deadline_exceeded",
            retryable=True,
            operation=operation,
            fix="Inspect the Run through authorized reads before trying again.",
            limit=resolved_limit,
            details={"elapsed": elapsed},
        )

    async def stream_events(
        self,
        params: Mapping[str, object],
        notified: Callable[[str, object], None] | None,
        *,
        sent: Callable[[int], None] | None = None,
    ) -> object:
        """Runs `events.subscribe` with Run-scoped `StreamRedirect` (ADR 0055).

        Preserves `run_id` alongside `after` across relinks, enforces fail-closed
        single-hop guardrails, and re-issues on primary after a mid-stream drop.
        """
        self.ensure_owner(EVENTS_SUBSCRIBE)
        self.ensure_open(EVENTS_SUBSCRIBE)
        host = _EventsStreamAdapter(
            primary_channel=self._channel,
            engine_instance=lambda: self._engine_instance,
            has_hello_params=lambda: self._hello_params is not None,
            is_ended=lambda: self._ended,
            closing_started=lambda: self._closing.started,
            stream_router=self._stream_router,
            active_redirect_scopes=self._active_redirect_scopes,
            open_redirect_channel=self._open_redirect_channel,
        )
        return await stream_events(host, carry(params, current()), notified, sent=sent)

    async def stream(
        self,
        method: str,
        params: Mapping[str, object],
        notified: Callable[[str, object], None] | None,
        *,
        sent: Callable[[int], None] | None = None,
        deadline: CallDeadline | None = None,
        resume: ResumableStream | None = None,
    ) -> object:
        """Sends `method`, answered once the engine streamed what the Client granted.

        `notified` hears each notification naming the call's id, such as
        `$/chunk`, on the reading task, so it must not block; `sent` is told
        that id once the call is written, for the credits `notify` grants. A
        call that hears none, `notified` `None`, is sent again as it was once
        a dropped link is reached again, when its operation may be. If a
        streaming call fails with `run_moved` carrying an `advertise_url`
        before any item arrives, it follows the redirect once on a temporary
        channel and routes credits and cancellation to it until the stream
        ends (ADR 0055). When `deadline` is given, it bounds the stream and
        any single-hop redirect. It carries its caller's Trace context
        (ADR 0132).
        """
        self.ensure_owner(method)
        self.ensure_open(method)
        params = carry(params, current())
        received_any = False
        orig_id: int | None = None

        def on_notified(note_method: str, note_params: object) -> None:
            nonlocal received_any
            received_any = True
            if notified is not None:
                notified(note_method, note_params)

        def on_sent(call_id: int) -> None:
            nonlocal orig_id
            orig_id = call_id
            self._stream_router.begin_pending(call_id)
            if sent is not None:
                sent(call_id)

        wrapped_notified = None if notified is None else on_notified
        try:
            if not self._channel.relinks or resume is None:
                outcome = await self._channel.stream_outcome(
                    method,
                    params,
                    wrapped_notified,
                    sent=on_sent,
                    deadline=deadline,
                )
            else:

                def resumed_notified(note_method: str, note_params: object) -> None:
                    resume.notified(note_method, note_params)
                    if wrapped_notified is not None:
                        wrapped_notified(note_method, note_params)

                outcome = await self._channel.stream_outcome(
                    method,
                    params,
                    resumed_notified,
                    sent=on_sent,
                    deadline=deadline,
                    resume=resume,
                )
            if outcome.ok:
                return outcome.value
            error = outcome.error
            if error is None:
                message = "invariant: failed CallOutcome always carries an error"
                raise TypeError(message)
            initial_credits = (
                0 if orig_id is None else self._stream_router.pop_pending(orig_id)
            )
            advertise_url = (
                run_moved_advertise_url(error)
                if isinstance(error, GoodfetchError)
                else None
            )
            if received_any or advertise_url is None or self._hello_params is None:
                raise error
            return await self._follow_stream_run_moved(
                advertise_url,
                method,
                params,
                notified,
                orig_id=orig_id,
                initial_credits=initial_credits,
                deadline=deadline,
                client_expires_at=outcome.client_expires_at,
                client_deadline_limit=outcome.client_deadline_limit,
                original=cast("GoodfetchError", error),
            )
        finally:
            if orig_id is not None:
                self._stream_router.finish(orig_id)

    async def _follow_stream_run_moved(
        self,
        advertise_url: str,
        method: str,
        params: Mapping[str, object],
        notified: Callable[[str, object], None] | None,
        *,
        orig_id: int | None,
        initial_credits: int,
        deadline: CallDeadline | None = None,
        client_expires_at: float | None = None,
        client_deadline_limit: SettingLimit | None = None,
        original: GoodfetchError,
    ) -> object:
        """Follows a `run_moved` redirect once for a streaming call (ADR 0055)."""
        if orig_id is not None:
            self._stream_router.begin_redirect(orig_id, initial_credits)
        stream: ByteStream | None = None
        client_deadline_value = (
            client_deadline_limit.value
            if client_deadline_limit is not None
            and isinstance(client_deadline_limit.value, int)
            and not isinstance(client_deadline_limit.value, bool)
            else (deadline.value if deadline is not None else None)
        )
        handshake_budget_ms: int | None = None
        try:
            if (
                deadline is not None
                and not deadline.rewrite_timeout_param
                and client_deadline_value is not None
                and client_expires_at is not None
            ):
                remaining_before = client_expires_at - anyio.current_time()
                if remaining_before <= 0:
                    raise self._client_deadline_exceeded(
                        method,
                        deadline.key,
                        client_deadline_value,
                        client_expires_at,
                        limit=client_deadline_limit,
                    )
                handshake_budget_ms = max(1, math.ceil(remaining_before * 1000))
            stream, channel, _, _ = await self._open_redirect_channel(
                advertise_url,
                deadline=deadline,
                call_budget_ms=handshake_budget_ms,
                original=original,
            )
            if (
                deadline is not None
                and not deadline.rewrite_timeout_param
                and client_deadline_value is not None
                and client_expires_at is not None
            ):
                remaining_after = client_expires_at - anyio.current_time()
                if remaining_after <= 0:
                    raise self._client_deadline_exceeded(
                        method,
                        deadline.key,
                        client_deadline_value,
                        client_expires_at,
                        limit=client_deadline_limit,
                    )
                redirect_deadline: CallDeadline | None = CallDeadline(
                    key=deadline.key,
                    value=max(1, math.ceil(remaining_after * 1000)),
                    rewrite_timeout_param=False,
                )
            else:
                redirect_deadline = deadline
            redir_sent = anyio.Event()
            redir_id_holder: list[int] = []

            def on_redir_sent(call_id: int) -> None:
                redir_id_holder.append(call_id)
                if orig_id is not None:
                    self._stream_router.attach_redirect(orig_id, channel, call_id)
                redir_sent.set()

            async def grant_initial() -> None:
                await redir_sent.wait()
                credits_to_grant = (
                    initial_credits
                    if orig_id is None
                    else self._stream_router.take_redirecting_credits(orig_id)
                )
                if credits_to_grant > 0 and redir_id_holder:
                    await channel.notify(
                        "$/credit",
                        {"id": redir_id_holder[0], "credits": credits_to_grant},
                    )

            result: object = None
            stream_error: Exception | BaseGoodfetchError | None = None
            with anyio.CancelScope() as redirect_scope:
                self._active_redirect_scopes.add(redirect_scope)
                try:
                    async with anyio.create_task_group() as group:
                        group.start_soon(grant_initial)
                        try:
                            result = await channel.stream(
                                method,
                                params,
                                notified,
                                sent=on_redir_sent,
                                deadline=redirect_deadline,
                            )
                        except (Exception, BaseGoodfetchError) as error:
                            stream_error = error
                        group.cancel_scope.cancel()
                finally:
                    self._active_redirect_scopes.discard(redirect_scope)
            if redirect_scope.cancelled_caught and stream_error is None:
                raise CallCancelledError(
                    "the call's Connection was closed",
                    details={"by": "program", "closed": "connection"},
                )
            if stream_error is not None:
                raise stream_error
            return result
        finally:
            if orig_id is not None:
                self._stream_router.finish(orig_id)
            if stream is not None:
                with anyio.CancelScope(shield=True):
                    with contextlib.suppress(OSError):
                        await stream.send_eof()
                    await stream.aclose()

    async def notify(self, method: str, params: Mapping[str, object]) -> None:
        """Sends the engine the notification `method`, such as `$/credit`."""
        self.ensure_owner(method)
        if await self._stream_router.route_notify(method, params):
            return
        await self._channel.notify(method, params)

    async def start(
        self,
        *,
        run_id: str | None = None,
        tags: Iterable[str] | None = None,
        limits: Limits | None = None,
        settings: RunSettings | None = None,
        timeout: timedelta | NotGiven | None = not_given,
        plan: str | None = None,
        recording: Recording | None = None,
        accept_plugin_change: Iterable[str] | None = None,
        group_member: str | None = None,
        resend: bool = True,
        dispatch_timeout: timedelta | None = None,
        on_dispatch: Callable[[], None] | None = None,
        _warn: bool = True,
    ) -> AsyncRun:
        """Leaving the scope or `close()` stops the Run with a Checkpoint.

        `finish()` ends it.

        In a service, close the Run on `SIGINT` and `SIGTERM`: the SDK installs
        no signal handler, and a signal the program does not handle ends it as
        a crash would (ADRs 0078, 0093). Python's `KeyboardInterrupt` unwinds
        into `close()`; `SIGTERM` does not.

        Starts a Run its program drives, and answers once it is started. A Run ID
        names the Run for good, and a start under one acts on what the Run index
        holds (ADR 0102): no such Run begins it, `new`; an interrupted Run, stopped,
        failed, or running with no live writer, resumes from its committed state at
        the next run epoch, `resumed`, as `run.resume` does; a finished Run is
        answered as it ended with no handler called, `ended`. A Run live with a
        writer, in this engine or another, fails with `run_in_use`; a Run started
        with other inputs or by another caller with `run_conflict` listing each
        difference; a Run the Run index lists whose state is missing or unreadable
        with `run_state_unavailable`, never starting afresh.

        Experimental: outside semver until it is promoted (ADR 0030).

        `timeout` is how long the Run may last, as `timeout.run` for this
        Run: its setting's value when left out, none for `None`, a
        `timedelta` sent in whole milliseconds. `plan` is the Plan file the
        Run follows, `recording` the Response recording it replays or
        records (ADR 0105), and `accept_plugin_change` names each Plugin
        whose change since the Run's Checkpoint a resume accepts (ADR 0033).

        A start that resumed its Run is logged at info, and one that found it
        ended at warning, on the `goodfetch.client.run` logger. A `limits`
        amount the SDK cannot turn exactly, or a `timeout` of zero or less,
        fails with `setting_invalid` before anything is sent. A start whose
        task is cancelled once it is sent sends `$/cancel` naming it. When
        the effective level of `goodfetch.engine` changed since the engine
        was last told, the start tells it first with
        `connection.set_log_level`.
        """
        if _warn:
            warn_entry("run.start", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
            warn_deprecated_settings(settings, DEPRECATED_SETTINGS)
        extra: dict[str, object] = {}
        if plan is not None:
            extra["plan"] = plan
        accepted = [] if accept_plugin_change is None else list(accept_plugin_change)
        if accepted:
            extra["accept_plugin_change"] = accepted
        from goodfetch_collie_client.generated.models import RunStartParams

        return await self._start_built_run(
            "run.start",
            lambda fields: RunStartParams.model_construct(None, **fields, **extra),
            run_id=run_id,
            tags=tags,
            limits=limits,
            settings=settings,
            recording=recording,
            timeout=timeout,
            detached=False,
            group_member=group_member,
            resend=resend,
            dispatch_timeout=dispatch_timeout,
            on_dispatch=on_dispatch,
        )

    async def start_recipe(
        self,
        recipe: str,
        *,
        run_id: str | None = None,
        tags: Iterable[str] | None = None,
        limits: Limits | None = None,
        settings: RunSettings | None = None,
        recording: Recording | None = None,
        timeout: timedelta | NotGiven | None = not_given,
        detached: bool = False,
        group_member: str | None = None,
        resend: bool = True,
        dispatch_timeout: timedelta | None = None,
        on_dispatch: Callable[[], None] | None = None,
        _warn: bool = True,
    ) -> AsyncRun:
        """Starts a Recipe's run and returns once it is started (ADR 0102).

        Starts a Recipe's run, a Run with no handler in the program, and answers once
        it is started. Its Run ID works as `run.start`'s. With `detached`, the Run
        outlives the program that started it: closing its value frees only the
        value, `run.finish` waits for its end and `run.stop` stops it.

        Experimental: outside semver until it is promoted (ADR 0030).

        `recipe` is an installed Recipe's name or the path to its manifest.
        It takes `start`'s options, and `recording`, the Response recording
        the Run replays or records (ADR 0105); `timeout`, how long the Run
        may last, as `timeout.run` for this Run: its setting's value when
        left out, none for `None`, a `timedelta` sent in whole milliseconds;
        and `detached`, with which the Run outlives its program, so closing
        its value, or the Connection, sends no `run.abort`. A `limits`
        amount the SDK cannot turn exactly, or a `timeout` of zero or less,
        fails with `setting_invalid` before anything is sent.
        """
        if _warn:
            warn_entry("recipe.start", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
            warn_deprecated_settings(settings, DEPRECATED_SETTINGS)
        from goodfetch_collie_client.generated.models import RecipeStartParams

        return await self._start_built_run(
            "recipe.start",
            lambda fields: RecipeStartParams.model_construct(
                None, recipe=recipe, **fields
            ),
            run_id=run_id,
            tags=tags,
            limits=limits,
            settings=settings,
            recording=recording,
            timeout=timeout,
            detached=detached,
            group_member=group_member,
            resend=resend,
            dispatch_timeout=dispatch_timeout,
            on_dispatch=on_dispatch,
        )

    async def start_catalog_run(
        self,
        target: CatalogTarget,
        *,
        run_id: str | None = None,
        tags: Iterable[str] | None = None,
        limits: Limits | None = None,
        settings: RunSettings | None = None,
        recording: Recording | None = None,
        timeout: timedelta | NotGiven | None = not_given,
        detached: bool = False,
        group_member: str | None = None,
        resend: bool = True,
        dispatch_timeout: timedelta | None = None,
        on_dispatch: Callable[[], None] | None = None,
        _warn: bool = True,
    ) -> AsyncRun:
        """Starts a code-free catalog run and returns once it is started (ADR 0036).

        Starts a code-free catalog run, a Run with no handler in the program whose
        verbs come from the catalog (ADR 0036): an Extraction of a page by a schema,
        `extract`, an Agent task, `agent`, or a Plan replayed with no model call,
        `plan_replay`; and answers once it is started. Its Run ID works as
        `run.start`'s. With `detached`, the Run outlives the program that started
        it: closing its value frees only the value, `run.finish` waits for its end
        and `run.stop` stops it.

        Experimental: outside semver until it is promoted (ADR 0030).

        `target` is an `ExtractTarget`, an `AgentTarget` or a
        `PlanReplayTarget`. Its options are `start_recipe`'s.
        """
        if _warn:
            warn_entry(
                "catalog_run.start", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS
            )
            warn_deprecated_settings(settings, DEPRECATED_SETTINGS)
        from goodfetch_collie_client.generated.models import CatalogRunStartParams

        return await self._start_built_run(
            "catalog_run.start",
            lambda fields: CatalogRunStartParams.model_construct(
                None, target=target_on_wire(target), **fields
            ),
            run_id=run_id,
            tags=tags,
            limits=limits,
            settings=settings,
            recording=recording,
            timeout=timeout,
            detached=detached,
            group_member=group_member,
            resend=resend,
            dispatch_timeout=dispatch_timeout,
            on_dispatch=on_dispatch,
        )

    async def _start_built_run(
        self,
        operation: str,
        build_params: Callable[[dict[str, object]], BaseModel],
        *,
        run_id: str | None,
        tags: Iterable[str] | None,
        limits: Limits | None,
        settings: RunSettings | None,
        recording: Recording | None,
        timeout: timedelta | NotGiven | None,
        detached: bool,
        group_member: str | None,
        resend: bool,
        dispatch_timeout: timedelta | None,
        on_dispatch: Callable[[], None] | None,
    ) -> AsyncRun:
        """Shared orchestration for `start`, `start_recipe`, and `start_catalog_run`."""
        self.ensure_owner(operation)
        self.ensure_open(operation)
        prepared_recording, recording_bytes = await _prepare_recording(
            recording,
            self._default_empty_replay,
            is_remote=self._info is not None and self._info.kind == "remote",
        )
        fields = _start_fields(
            run_id,
            tags,
            limits,
            settings,
            prepared_recording,
            timeout,
            self._project,
            recording_bytes=recording_bytes,
            group_member=group_member,
        )
        if detached:
            fields["detached"] = True
        params = build_params(fields)
        await self._follow_log_level()
        self.ensure_open(operation)
        from goodfetch_collie_client.generated.models import RunStarted

        started = result_of(
            RunStarted,
            await self.call(
                operation,
                params,
                resend=resend,
                dispatch_timeout=dispatch_timeout,
                on_dispatch=on_dispatch,
            ),
        )
        record_path = (
            prepared_recording.path
            if prepared_recording is not None and prepared_recording.mode == "record"
            else None
        )
        return self._held_run(started, detached=detached, record_path=record_path)

    def _held_run(
        self,
        started: RunStarted,
        *,
        detached: bool,
        record_path: str | None = None,
    ) -> AsyncRun:
        """The Run a start answered, held until the Connection closes."""
        _log_start(started)
        run = AsyncRun(self, started, detached=detached, record_path=record_path)
        self._runs[run] = None
        return run

    @property
    def project(self) -> ProjectSettings | None:
        """The project file the Connection read at its opening, if any.

        A Product's own start operation, such as Foxhound's `crawl.start`,
        carries it as `run.start` does (ADR 0083).
        """
        return self._project

    async def start_run(
        self,
        operation: str,
        start: Callable[[], Awaitable[RunStarted]],
        make: Callable[[RunStarted], _StartedRun],
    ) -> _StartedRun:
        """Opens a Run a Product's own start operation answers (ADR 0102).

        Such as Foxhound's `crawl.start`: `start` sends it, as `start()`
        sends `run.start`, and `make` builds the Run of its answer, which
        the Connection then closes with itself.

        Raises:
            ClosedError: The Connection is closed; nothing is sent.
        """
        self.ensure_owner(operation)
        self.ensure_open(operation)
        await self._follow_log_level()
        self.ensure_open(operation)
        started = await start()
        _log_start(started)
        run = make(started)
        self._runs[run] = None
        return run

    async def open_run(self, run_id: str) -> AsyncRunView:
        """Opens a view of the Run `run_id` names, with no round trip (ADR 0102).

        The Run is one another program started, such as a detached Run. The
        view takes no writer role, and closing it frees only the view.

        Raises:
            ClosedError: The Connection is closed.
        """
        self.ensure_owner("open_run")
        self.ensure_open("open_run")
        return AsyncRunView(self, run_id)

    async def explain_settings(
        self, keys: Iterable[str] | None = None
    ) -> SettingsExplanation:
        """What the Connection runs with (ADR 0083), as `config explain` shows it.

        Shows each setting's effective value, the layer that set it and the
        layer that locked it, from the built-in defaults, the Operator policy,
        user configuration, the project configuration given and the run layer:
        the Connection's own settings with the run values given over them, a
        live Run's as it opened when `run_id` names one, or an open Session's
        over its Run's and Connection's when `session_id` names one; and lists
        the keys only the other Product honours as that Product's.

        It explains each setting under `keys`, each a key or a prefix of keys
        such as `timeout`, every one when left out, with the origin that set
        it too, the project file `connect()` read as the project
        configuration. The Connection's own `settings` are what each Run it
        starts inherits. Raises `closed` once the Connection is closed.
        """
        self.ensure_owner("config.explain")
        self.ensure_open("config.explain")
        return await self._operations.config_explain(
            explain_params(keys, project=self._project)
        )

    async def convert(self, params: ConvertParams) -> ConvertResult:
        """Converts caller-supplied Base64 bytes (HTML or PDF) offline.

        Converts caller-supplied Base64 bytes (HTML or PDF) offline into text,
        Markdown, fields, or per-page/layout views with zero network, browser,
        Run, or persistence.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        self.ensure_owner("document.convert")
        self.ensure_open("document.convert")
        return await self._operations.document_convert(params)

    def notified(self, method: str, params: object) -> None:
        """Logs each of the engine's `$/log` events; drops any other notification."""
        if method == LOG:
            log_engine_event(params)

    def serve(self, method: str, served: Callable[[ServedRequest], None]) -> None:
        """Serves the engine's requests of `method` with `served`.

        Such as Foxhound's `crawl_request.handle` (ADR 0093). `served` runs
        on the reading task, so it must not block: it starts the request's
        `serve` where its work runs, such as a Run's task group. A method
        none serves is answered as JSON-RPC's unknown method.
        """
        self._served[method] = served

    async def keep_reading(self) -> None:
        """Reads the engine's messages until its side ends.

        A call reads only until its own answer comes, so what serves the
        engine's requests between two calls, such as a crawl's Run, holds
        this read while it runs, and cancels it to stop.
        """
        await self._channel.wait_ended()

    def serves(self, request: ServedRequest) -> bool:
        """Hands the engine's `request` to what serves its method, if one does."""
        served = self._served.get(request.method)
        if served is None:
            return False
        served(request)
        return True

    def reachable(self) -> bool:
        """Whether the Connection can still reach the engine."""
        return not self._ended

    @property
    def worker_target(self) -> WorkerTarget | None:
        """How an extra worker process reaches this Connection's engine (ADR 0024)."""
        return self._worker_target

    def forget(self, run: AsyncRun) -> None:
        """Forgets a closed Run."""
        self._runs.pop(run, None)

    @property
    def published(self) -> SharedSubscription:
        """Its own Subscription, which the listeners of published events share."""
        return self._published

    async def close(self) -> None:
        """Closes the Connection; idempotent, and every caller waits for the one close.

        It closes each Run it opened first, stopping one still running,
        cancels the calls in flight, then ends its Attached engine and waits
        for it to stop, all within the close timeout. Cancelling the caller
        does not cut the close short: the timeout bounds it.

        Raises:
            DeadlineExceededError: The close outlasted its timeout, so the
                engine was killed.
            GoodfetchError: Closing a Run failed; the first failure is raised.
            ConnectionForkedError: Another process than the one that opened
                it, such as a forked child, closed it, which leaves the
                opener's engine untouched.
        """
        self.ensure_owner()
        await self._closing.run(self._close, shield=True)

    async def ended(self, end: TransportEnd) -> GoodfetchError:
        """The error each call still waiting, and every later one, fails with."""
        self._ended = True
        if isinstance(end, InvalidLine):
            if self._engine is not None:
                self._engine.kill()
            return EngineOutputInvalidError(
                "the engine wrote a line that is not one JSON-RPC message, "
                "so the Connection ended",
                details={"line": end.line},
            )
        if self._closing.started:
            return ClosedError(
                runtime_message(CONNECTION_CLOSED, fix=CONNECT_AGAIN),
                fix=CONNECT_AGAIN,
            )
        exit_ = await self._exit_of_engine()
        how = exit_.signal or (
            None if exit_.exit_code is None else f"exit code {exit_.exit_code}"
        )
        error = EngineExitedError(
            "the engine ended before its Connection was closed"
            + ("" if how is None else f", with {how}"),
            details={
                "exit_code": exit_.exit_code,
                "signal": exit_.signal,
                "stderr_tail": exit_.stderr_tail,
            },
        )
        if isinstance(end, ReadFailed | WriteFailed):
            error.__cause__ = end.cause
        return error

    def ensure_open(self, operation: str) -> None:
        """Raises `closed` once the Connection's close has begun.

        Raises:
            ClosedError: The Connection is closed.
        """
        if self._closing.started:
            raise closed_error(operation)

    def ensure_owner(self, operation: str | None = None) -> None:
        """Raises unless the opener's process and event loop make the call.

        Raises:
            ConnectionForkedError: Another process, such as a forked child,
                made the call.
            EventLoopMismatchError: Another event loop, or a thread running
                none, made the call.
        """
        self._opener.ensure_current(operation)
        self._opening_loop.ensure_current(operation)

    async def _hello(
        self,
        needs: Product | str,
        daemon: DaemonHello | None,
        connect_timeout: ConnectTimeout,
        connect_started_at: float,
        settings: Mapping[str, object] | None,
        handlers: Mapping[str, Sequence[str]] | None = None,
    ) -> None:
        params: dict[str, object] = {
            "protocol_version": PROTOCOL_VERSION,
            "surface": "sdk_python",
            "needs": str(needs),
            "product_version": PRODUCT_VERSION,
            "form": "python",
            "log_level": self._log_level,
        }
        if daemon is not None:
            # Set only for a Daemon, so an Attached engine's hello holds no token.
            params["token"] = daemon.token
        if settings is not None:
            params["settings"] = settings_on_wire(settings)
        if handlers:
            params["handlers"] = {
                kind: list(names) for kind, names in handlers.items() if names
            }
        self._hello_params = params
        try:
            answer = await self._hello_answer(
                params, connect_timeout, connect_started_at
            )
        except EngineExitedError as error:
            if daemon is None:
                raise
            raise daemon.closed_at_hello() from error
        self._greeted(answer)

    def _greeted(self, answer: object) -> None:
        """Takes `hello`'s answer: the protocol it speaks, the engine and its cap.

        Raises:
            ProtocolVersionUnsupportedError: The engine speaks another major.
        """
        fields, spoken = _check_protocol_version(answer)
        product = fields.get("product")
        version = fields.get("product_version")
        self._info = EngineInfo(
            kind=self._reached.kind,
            product=_product_of(product),
            version=version if isinstance(version, str) else "",
            protocol_version=spoken,
            project_file=None if self._project is None else self._project.path,
            home=self._reached.home,
            engine_path=None if self._engine is None else self._engine.path,
            url=self._reached.url,
            fallback=self._reached.fallback,
        )
        instance = fields.get("engine_instance")
        self._engine_instance = instance if isinstance(instance, str) else None
        cap = fields.get("max_calls_in_flight")
        # The Scripted engine names no cap: then calls are never queued.
        self._channel.cap_calls_in_flight(
            cap
            if isinstance(cap, int) and not isinstance(cap, bool) and cap >= 1
            else None
        )
        self._channel.bound_by_timeout_settings(
            _timeout_settings_of(fields.get("timeouts"))
        )
        private = object_members(fields.get("private_endpoint"))
        if private is not None:
            address = object_members(private.get("address"))
            token_file = private.get("token_file")
            if address is not None and isinstance(token_file, str):
                unix = address.get("unix")
                tcp = address.get("tcp")
                if isinstance(unix, str):
                    self._worker_target = WorkerTarget(
                        kind="private",
                        transport="unix",
                        address=unix,
                        token_file=token_file,
                    )
                elif isinstance(tcp, str):
                    self._worker_target = WorkerTarget(
                        kind="private",
                        transport="tcp",
                        address=tcp,
                        token_file=token_file,
                    )

    async def _hello_answer(
        self,
        params: Mapping[str, object],
        connect_timeout: ConnectTimeout,
        started_at: float,
    ) -> object:
        """`hello`'s answer, once it came within `connect_timeout` of `started_at`.

        Past it, raises `DeadlineExceededError`, its `limit` naming
        `timeout.connect` and the layer that set it, and `waited_for`
        `hello` (ADR 0083).
        """
        self.ensure_owner("hello")
        wire = carry(params, current())
        bound_ms = _connect_timeout_ms(connect_timeout)
        if bound_ms is None:
            return await self._call_with_redirect("hello", wire)
        with anyio.CancelScope(deadline=started_at + bound_ms / 1000):
            return await self._call_with_redirect("hello", wire)
        connect = connect_limit(connect_timeout)
        if connect is None:
            message = "invariant: non-None connect_timeout yields a connect_limit"
            raise TypeError(message)
        value, limit = connect
        raise phase_exceeded(
            f"timeout.connect ({value} ms) passed before the engine answered hello",
            fix=(
                "Raise connect()'s timeout, or find why the engine does not answer "
                "in the engine's stderr, which the logger got."
            ),
            limit=limit,
            started_at=started_at,
            waited_for="hello",
        )

    async def _follow_log_level(self) -> None:
        """Tells the engine the level `goodfetch.engine` records, if it changed.

        With `connection.set_log_level`, once the engine answered; nothing
        is sent when it did not change, and nothing polls it. The engine's
        logs are telemetry, so a refusal fails no start: it goes to the
        `goodfetch.client` logger at warning, and the level the engine kept
        stays the one told, so the next Run's start tells it again, as after
        a cancelled call. A Connection that ended or is closing fails with
        its own error.
        """
        level = log_level_wire()
        before = self._log_level
        if level == before:
            return
        self._log_level = level
        try:
            from goodfetch_collie_client.generated.models import (
                LogLevel,
                SetLogLevelParams,
            )

            await self._operations.connection_set_log_level(
                SetLogLevelParams(log_level=LogLevel(level))
            )
        except BaseException as error:
            # Refused, failed or cancelled: the engine may keep the level it
            # had, so the next start tells it again, unless a start begun
            # meanwhile told it a newer one.
            if self._log_level == level:
                self._log_level = before
            if (
                not isinstance(error, GoodfetchError)
                or self._ended
                or self._closing.started
            ):
                raise
            logging.getLogger(CLIENT_LOGGER).warning(
                "The engine refused the log level `%s`; it keeps sending its logs "
                "at `%s`.",
                level,
                before,
                exc_info=error,
                extra={"log_level": str(level)},
            )

    async def _set_limit(self, limit: RunLimit) -> None:
        """Sets `limit` on the Connection: no `scope_id`, no period (ADR 0080)."""
        await self._operations.usage_set(_usage_set_params(limit))

    async def _close(self) -> None:
        """Closes in order within the close timeout; past it, kills the engine."""
        started_at = anyio.current_time()
        failure: Exception | None = None
        with anyio.move_on_after(self._close_timeout) as scope:
            failure = await self._close_in_order()
        if scope.cancelled_caught:
            self._runs_closed = True
            self._cancel_calls()
            if self._engine is not None:
                self._engine.kill()
            await self._channel.close()
            if self._engine is not None:
                await self._engine.exited()
            await self._channel.abandon()
            limit = round(self._close_timeout * 1000)
            from goodfetch_collie_client.generated.models import (
                SettingLimit,
                SettingsLayer,
            )

            raise phase_exceeded(
                f"the Connection did not close within timeout.close ({limit} ms), "
                "so its engine was stopped",
                fix=(
                    "Raise timeout.close, or find why the engine stopped answering "
                    "in the engine's stderr, which the logger got."
                ),
                limit=SettingLimit(
                    key="timeout.close", value=limit, layer=SettingsLayer.default
                ),
                started_at=started_at,
                waited_for="close",
            )
        if failure is not None:
            raise failure

    async def _close_in_order(self) -> Exception | None:
        """Closes each Run, cancels the calls in flight and ends the engine.

        Returns:
            The first Run's failure to close, if any.
        """
        failure: Exception | None = None
        for run in list(self._runs):
            try:
                await run.close()
            except Exception as error:
                # Every Run is closed before the first failure is raised.
                failure = failure or error
        self._runs_closed = True
        await self._channel.notify_cancelled(self._cancel_calls())
        await self._channel.close()
        # An Attached engine stops at the end of its input.
        if self._engine is not None:
            await self._engine.exited()
        await self._channel.wait_ended()
        await self._channel.abandon()
        return failure

    def _cancel_calls(self) -> list[int]:
        """Fails every call in flight as the program's close cancelled it.

        `call_cancelled`, by the program, its Connection closed under it
        (ADRs 0078 and 0113); a call made once it is closed fails with
        `closed`.

        Returns:
            The ids of the calls it cancelled, as `cancel_all` returns them.
        """
        for scope in list(self._active_redirect_scopes):
            scope.cancel()
        return self._channel.cancel_all(
            CallCancelledError(
                "the call's Connection was closed",
                details={"by": "program", "closed": "connection"},
            )
        )

    async def _end(self) -> None:
        """Ends a Connection that never opened: both sides, then the engine."""
        await self._channel.abandon()
        if self._engine is not None:
            await self._engine.stop(self._close_timeout)
        await self._channel.wait_ended()

    async def _exit_of_engine(self) -> EngineExit:
        if self._engine is not None:
            with anyio.move_on_after(EXIT_GRACE):
                return await self._engine.exited()
        return EngineExit(None, None, "")


def _log_start(started: RunStarted) -> None:
    """Tells the host how a start with an existing Run ID reached its Run.

    Resumed at info, ended at warning, since the Run then takes no new work
    (ADR 0102). A new Run is not logged.
    """
    run_id = started.run_id.root
    # Engine answers are not validated (STYLE.md): `started_as` may be a bare string.
    fields = {"run_id": run_id, "started_as": str(started.started_as)}
    logger = logging.getLogger(RUN_LOGGER)
    match str(started.started_as):
        case "new":
            return
        case "resumed":
            logger.info(
                "The start resumed the Run `%s` from its committed state.",
                run_id,
                extra=fields,
            )
        case "ended":
            logger.warning(
                "The start found the Run `%s` ended: it is returned as it ended "
                "and takes no new work.",
                run_id,
                extra=fields,
            )
        case _:
            return


def prepare_recording_sync(
    recording: Recording | None,
    default_empty_replay: bool,
    *,
    is_remote: bool = False,
) -> tuple[Recording | None, str | None]:
    """Prepares a replay recording synchronously on the program's machine.

    See ADR 0105 and #4868.
    """
    if recording is None:
        if default_empty_replay:
            from goodfetch_collie_client.generated.models import (
                Recording,
                RecordingMode,
            )

            return Recording(mode=RecordingMode.replay, path=""), ""
        return None, None
    if recording.mode == "strict_replay":
        if is_remote:
            if not recording.allow_remote_transfer:
                raise mark_local_validation(
                    ReplayNotAllowedError(
                        "Strict replay refuses transferring a local Response "
                        "recording to a remote engine unless "
                        "`allow_remote_transfer=True` is explicitly set.",
                        details={
                            "reason": "remote_transfer_not_allowed",
                            "service": "remote_engine",
                            "fix": (
                                "Run strict replay locally, or set "
                                "`allow_remote_transfer=True` on `recording` to "
                                "explicitly transfer the archive."
                            ),
                        },
                    )
                )
            return _read_recording_bytes_sync(recording)
        if recording.path and not Path(recording.path).is_absolute():
            resolved = recording.model_copy(
                update={"path": os.path.abspath(recording.path)}
            )
            return resolved, None
        return recording, None
    if recording.mode != "replay":
        return recording, None
    return _read_recording_bytes_sync(recording)


def _read_recording_bytes_sync(recording: Recording) -> tuple[Recording, str]:
    try:
        raw = Path(recording.path).read_bytes()
    except OSError as error:
        reason = str(error)
        raise mark_local_validation(
            RecordingInvalidError(
                f"Could not read the Response recording `{recording.path}`: {reason}",
                details={"recording": recording.path, "reason": reason},
                fix="Record the file again, or name another.",
            )
        ) from error
    return recording, base64.b64encode(raw).decode("ascii")


async def _prepare_recording(
    recording: Recording | None,
    default_empty_replay: bool,
    *,
    is_remote: bool = False,
) -> tuple[Recording | None, str | None]:
    """Prepares a replay recording on the program's machine (ADR 0105, #4868)."""
    needs_read = recording is not None and (
        recording.mode == "replay"
        or (
            recording.mode == "strict_replay"
            and is_remote
            and bool(recording.allow_remote_transfer)
        )
    )
    if not needs_read:
        return prepare_recording_sync(
            recording, default_empty_replay, is_remote=is_remote
        )
    return await anyio.to_thread.run_sync(
        lambda: prepare_recording_sync(
            recording, default_empty_replay, is_remote=is_remote
        )
    )


def _start_fields(
    run_id: str | None,
    tags: Iterable[str] | None,
    limits: Limits | None,
    settings: RunSettings | None,
    recording: Recording | None,
    timeout: timedelta | NotGiven | None,
    project: ProjectSettings | None,
    *,
    recording_bytes: str | None = None,
    group_member: str | None = None,
) -> dict[str, object]:
    """The fields every start takes, each one given, and the project file read.

    Raises:
        SettingInvalidError: A `limits` amount the SDK cannot turn exactly,
            or a `timeout` of zero or less.
    """
    fields: dict[str, object] = {}
    if run_id is not None:
        fields["run_id"] = run_id
    if tags is not None:
        fields["tags"] = list(tags)
    run_limits = limit_list(limits)
    if run_limits:
        fields["limits"] = run_limits
    if settings is not None:
        fields["settings"] = settings_on_wire(settings)
    if recording is not None:
        fields["recording"] = recording
    if recording_bytes is not None:
        fields["recording_bytes"] = recording_bytes
    if not isinstance(timeout, NotGiven):
        fields["timeout"] = timeout_of(timeout, "timeout.run")
    if project is not None:
        fields["project"] = project
    if group_member is not None:
        fields["group_member"] = group_member
    return fields


class _RedirectChannelOwner:
    """Channel owner for a one-shot `run_moved` redirected call (ADR 0055)."""

    def __init__(self, parent: ClientConnection) -> None:
        self._parent = parent
        self.transport_ended = False

    async def ended(self, end: TransportEnd) -> GoodfetchError:
        _ = end
        self.transport_ended = True
        return ClosedError(
            runtime_message(
                "the redirected Group member closed the connection",
                fix=CONNECT_AGAIN,
            ),
            fix=CONNECT_AGAIN,
        )

    def notified(self, method: str, params: object) -> None:
        self._parent.notified(method, params)

    def serves(self, request: ServedRequest) -> bool:
        return self._parent.serves(request)


def _check_protocol_version(answer: object) -> tuple[Mapping[str, object], str]:
    """Validates `protocol_version` on a `hello` reply without mutating state.

    Raises:
        ProtocolVersionUnsupportedError: The engine speaks an unsupported version.
    """
    fields = object_members(answer) or {}
    spoken = fields.get("protocol_version")
    if not isinstance(spoken, str) or not speaks(spoken):
        raise _unsupported(spoken if isinstance(spoken, str) else None, fields)
    return fields, spoken


def _wire(params: BaseModel) -> dict[str, object]:
    """`params` as the wire spells them, a field left unset left out."""
    from goodfetch_collie_client._internal import wire_params

    return wire_params(params)


def _usage_set_params(limit: RunLimit) -> UsageSetParams:
    """The `usage.set` that sets `limit` on the Connection (ADR 0080)."""
    from goodfetch_collie_client.generated.models import UsageSetParams

    return UsageSetParams(scope="connection", **limit.model_dump(exclude_unset=True))


def _connect_timeout_ms(connect_timeout: ConnectTimeout) -> int | None:
    """Milliseconds `timeout.connect` gives `hello`, without loading `models`."""
    if connect_timeout is None:
        return None
    if isinstance(connect_timeout, NotGiven):
        return CONNECT_TIMEOUT
    if isinstance(connect_timeout, ProjectTimeout):
        return connect_timeout.value
    return connect_timeout


def connect_limit(
    connect_timeout: ConnectTimeout,
) -> tuple[int, SettingLimit] | None:
    """How many milliseconds `timeout.connect` gives `hello`, and the setting.

    `connect_timeout`, already checked by `timeout_of`, at the run layer,
    given as an argument, the project file's at `project_configuration`, or
    else `timeout.connect`'s 30 s default; `None` for none.
    """
    if connect_timeout is None:
        return None
    from goodfetch_collie_client.generated.models import (
        RunOrigin,
        SettingLimit,
        SettingsLayer,
    )

    if isinstance(connect_timeout, NotGiven):
        return CONNECT_TIMEOUT, SettingLimit(
            key="timeout.connect", value=CONNECT_TIMEOUT, layer=SettingsLayer.default
        )
    if isinstance(connect_timeout, ProjectTimeout):
        return connect_timeout.value, SettingLimit(
            key="timeout.connect",
            value=connect_timeout.value,
            layer=SettingsLayer.project_configuration,
        )
    return connect_timeout, SettingLimit(
        key="timeout.connect",
        value=connect_timeout,
        layer=SettingsLayer.run,
        origin=RunOrigin.argument,
    )


_RUN_LIFETIME_OPENERS: frozenset[str] = frozenset(
    {"run.start", "recipe.start", "catalog_run.start", "crawl.start"}
)
"""Operations whose `timeout` sets a Run's lifetime, not a call wait (ADR 0080)."""


def _timeout_settings_of(raw: object) -> list[SettingLimit]:
    """The resolved `timeout.*` settings `hello`'s result advertised."""
    if not isinstance(raw, list):
        return []
    limits: list[SettingLimit] = []
    for item in cast("list[object]", raw):
        limit = setting_limit_of(item)
        if limit is not None:
            limits.append(limit)
    return limits


def _deadline_of(
    key: str, wire: Mapping[str, object], *, allow_setting: bool = False
) -> CallDeadline | None:
    """The call's timeout, `key`, as its params `wire` carry it or from `hello`.

    An explicit `timeout` of `None`, `0`, or any non-positive/non-integer
    value bounds nothing here: `None` disables the call wait timeout, and
    invalid values are sent, in turn, for the engine's `setting_invalid`
    (ADR 0080). When `timeout` is omitted and `allow_setting` is true,
    returns `CallDeadline(key, None)` so the channel resolves `key` from
    `hello.timeouts`.
    """
    if "timeout" in wire:
        value = wire["timeout"]
        if isinstance(value, int) and not isinstance(value, bool) and value >= 1:
            return CallDeadline(key, value)
        return None
    if allow_setting:
        return CallDeadline(key, None)
    return None


def _product_of(value: object) -> Product | str:
    return value if isinstance(value, str) else ""


def _unsupported(
    spoken: str | None, answer: Mapping[str, object]
) -> ProtocolVersionUnsupportedError:
    own = f"this Client speaks protocol {PROTOCOL_VERSION}"
    use = (
        f"Use the engine and the SDK of one Product version: this SDK"
        f" {PRODUCT_VERSION} speaks protocol {PROTOCOL_VERSION}"
    )
    if spoken is None:
        return ProtocolVersionUnsupportedError(
            f"{own}, and the engine's answer names no protocol version",
            fix=f"{use}.",
            details={
                "client_protocol_version": PROTOCOL_VERSION,
                "engine_protocol_version": None,
            },
        )
    version = answer.get("product_version")
    engine = version if isinstance(version, str) else "of an unknown version"
    return ProtocolVersionUnsupportedError(
        f"{own}, and the engine answered with {spoken}",
        fix=f"{use}, and the engine {engine} speaks {spoken}.",
        details={
            "client_protocol_version": PROTOCOL_VERSION,
            "engine_protocol_version": spoken,
        },
    )


def speaks(version: str) -> bool:
    """Whether an engine of protocol `version` takes this Client (ADR 0030).

    The same line, at the same or a newer minor. During `0.y` previews each
    `0.y` minor is a line of its own, as `goodfetch-protocol`'s rule reads a
    `hello`.
    """
    try:
        major, minor = (int(part) for part in version.split(".")[:2])
        own_major, own_minor = (int(part) for part in PROTOCOL_VERSION.split("."))
    except ValueError:
        return False
    if major == 0:
        return own_major == 0 and minor == own_minor
    return major == own_major and minor >= own_minor

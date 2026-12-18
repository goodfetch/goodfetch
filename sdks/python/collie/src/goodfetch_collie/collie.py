"""Collie's Connection types (ADRs 0078, 0081, 0090 and 0095).

`AsyncCollie.connect()` and the sync `Collie.connect()` find Collie's
executable, start it as an Attached engine with exactly the program's
environment map, finish `hello`, naming Collie, and set the Connection's
Limits before they return.
Everything else is the client package's common Connection. The sync
`Collie` runs it on a private thread of its own, which `close()` joins.
TypeScript's `collie.ts` is its twin.
"""

from __future__ import annotations

import functools
import threading
from pathlib import Path
from typing import TYPE_CHECKING, Unpack

from goodfetch_collie_client._lifecycle import Opening, open_sync
from goodfetch_collie_client._sdk_handlers import (
    declared_handlers,
    serve_async_handlers,
    serve_sync_handlers,
)
from goodfetch_collie_client.connection import ClientConnection, closed_error
from goodfetch_collie_client.connection_type import AsyncConnection, Connection
from goodfetch_collie_client.generated.connection import (
    COLLIE_ENGINE_PATH_VARIABLE,
    COLLIE_EXECUTABLE,
)
from goodfetch_collie_client.generated.errors import ERROR_CLASSES
from goodfetch_collie_client.generated.operations import (
    DEPRECATED_OPERATIONS,
    EXPERIMENTAL_OPERATIONS,
    OPERATION_CLASSES,
)
from goodfetch_collie_client.generated.settings import DEPRECATED_SETTINGS
from goodfetch_collie_client.handle import NotGiven, not_given
from goodfetch_collie_client.identities import AsyncIdentities, Identities
from goodfetch_collie_client.listeners import MAX_LISTENER_QUEUE
from goodfetch_collie_client.markers import warn_deprecated_settings, warn_entry
from goodfetch_collie_client.portal import LoopStopped, PrivateLoop
from goodfetch_collie_client.product_connection import (
    ProductPackage,
    open_engine,
    open_over,
)
from goodfetch_collie_client.raw_call import raw_params
from goodfetch_collie_client.run import AsyncRun, Run
from goodfetch_collie_client.run_view import RunView
from goodfetch_collie_client.schedules import AsyncSchedules, Schedules
from goodfetch_collie_client.secrets import sync_secret_resolver

from goodfetch_collie._internal import register_connection

if TYPE_CHECKING:
    import os
    from collections.abc import Awaitable, Callable, Generator, Iterable, Mapping
    from datetime import timedelta

    from anyio.abc import ByteStream
    from goodfetch_collie_client.connection import EngineInfo
    from goodfetch_collie_client.engine_choice import EngineChoice
    from goodfetch_collie_client.generated.models import (
        ConvertParams,
        ConvertResult,
        Form,
        Recording,
        SettingsExplanation,
    )
    from goodfetch_collie_client.generated.plugins import (
        AsyncSdkHandlerOptions,
        SdkHandlerOptions,
    )
    from goodfetch_collie_client.generated.settings import RunSettings, Settings
    from goodfetch_collie_client.handlerless import CatalogTarget
    from goodfetch_collie_client.limits import Limits
    from goodfetch_collie_client.run_view import AsyncRunView
    from goodfetch_collie_client.secrets import AsyncSecretResolver, SecretResolver
    from pydantic import JsonValue

__all__ = ["AsyncCollie", "Collie", "Connecting", "async_connect_over", "connect_over"]

_COLLIE = ProductPackage(
    needs="collie",
    name="Collie",
    package="goodfetch-collie",
    executable=COLLIE_EXECUTABLE,
    engine_path_variable=COLLIE_ENGINE_PATH_VARIABLE,
    error_classes=ERROR_CLASSES,
    bin_folder=Path(__file__).parent / "bin",
    operation_classes=OPERATION_CLASSES,
)
"""What makes this package Collie's.

The Product its `hello` names, its executable and the one variable it reads.
"""


class AsyncCollie(AsyncConnection):
    """A Connection to an engine: the entry point of the async API.

    The engine is Collie's or Foxhound's (ADR 0095).
    Each one is independent, and many may be open in one process. Opened by
    `connect()`, never constructed directly; `async with` closes it.
    """

    def __init__(self, connection: ClientConnection) -> None:
        """Wraps an open Connection."""
        self._connection = connection
        self._schedules = AsyncSchedules(connection)
        self._identities = AsyncIdentities(connection)
        register_connection(self, connection)

    @property
    def schedules(self) -> AsyncSchedules:
        """The Schedules of the engine's major: create, list and get each one.

        Spec 589. Reached without a round trip.
        """
        return self._schedules

    @property
    def identities(self) -> AsyncIdentities:
        """The Saved identities of the engine's major: list, import, delete and export.

        ADRs 0035 and 0056. Reached without a round trip.
        """
        return self._identities

    @staticmethod
    def connect(
        *,
        env: Mapping[str, str] | None = None,
        engine: EngineChoice = "auto",
        limits: Limits | None = None,
        timeout: timedelta | NotGiven | None = not_given,
        max_listener_queue: int = MAX_LISTENER_QUEUE,
        settings: Settings | None = None,
        project: str | os.PathLike[str] | NotGiven | None = not_given,
        resolve_secret: AsyncSecretResolver | None = None,
        **sdk_handlers: Unpack[AsyncSdkHandlerOptions],
    ) -> Connecting:
        """Reaches Collie's engine and finishes `hello`.

        Await it, or open it with `async with`, which closes it. `engine`
        chooses the engine (ADR 0024): `auto`, the default, takes the remote
        Daemon `GOODFETCH_URL` names with `GOODFETCH_TOKEN`'s token, else
        the running Daemon of the Goodfetch home, else starts an Attached
        engine; `attached` always starts one; `daemon` reaches the Daemon,
        starting it when none runs; `RemoteDaemon(url, token)` reaches that
        remote Daemon, on a loopback `ws://` address. This machine's Daemon
        refusing Collie by Product or version is waited past when it hands
        over to its major's pick; otherwise `auto` starts an Attached engine
        in its place, `engine.fallback` saying why, with one warning on
        `goodfetch.client`, and `daemon` raises the refusal, its `fix`
        naming this executable's `daemon restart` (ADR 0098). The engine
        reached is logged at info on `goodfetch.client`. `env` is the
        environment map, read here and never at import: the process's own
        when left out.
        `limits` caps the Connection (ADR 0080); it only lowers what covers
        its work. `timeout` is how long `hello` waits for the engine's
        answer: `timeout.connect`'s 30 s when left out, none for `None`;
        past it, `DeadlineExceededError` naming `timeout.connect` raises
        (ADR 0083). `max_listener_queue` is how many events a Session's
        listener holds that it has not yet got (1,024 when left out): past
        it, the listener loses those that follow and, once it got the ones
        it held, is removed and ends with `listener_events_lost`, logged at
        error on `goodfetch.client`; the other listeners go on. Events come
        up to 16 at a time, so a bound below 16 can end even a listener that
        returns at once. An amount the SDK cannot turn exactly, a `timeout`
        of zero or less, a `max_listener_queue` that is no whole number of 1
        or more, a refused `engine` or `GOODFETCH_URL`, or a deployment
        variable set but empty, not Unicode or unparsable by the engine
        (`setting_invalid`), a
        `GOODFETCH_` variable off the closed list (`setting_unknown`, naming
        the closest), a missing executable (`engine_not_found`), a Daemon
        nothing reaches or that refuses its token (`daemon_unreachable`), a
        refused Product (`not_in_product`) or version, or a refused Limit
        raises here, with a `fix`, leaving no Attached engine behind; so
        does a cancelled opening. The engine sends its logs from the
        effective level of `goodfetch.engine`, read here (ADR 0078).

        `settings` are the Connection's own, sent in `hello`, which every
        Run it starts inherits (ADR 0083): a key left out inherits
        configuration, `None` clears one that can be cleared, a duration is
        a `timedelta`, sent in whole milliseconds, and a Run's own
        `settings` win over them key by key. A key the Connection does not
        take fails the opening with the engine's error, such as
        `setting_not_applicable` or `setting_locked`.

        `project` is the project file to read (ADR 0083), sent to the
        engine as the project configuration of each Run the Connection
        starts and of its `explain_settings()`: the `goodfetch.toml` in the
        working directory or the nearest folder above it when left out, the
        file it names, a relative one from the working directory, or none
        for `None`. Its `timeout.connect` bounds `hello` when `timeout` is
        left out, and `engine.project_file` names it. A named file that is
        not there or a file that does not read as a project file
        (`setting_invalid`), or one of a format version this Goodfetch
        cannot read (`format_version_unsupported`), raises here before any
        engine is reached.
        """
        serve_handlers = serve_async_handlers(sdk_handlers)
        return Connecting(
            functools.partial(
                open_engine,
                _COLLIE,
                env=env,
                engine=engine,
                limits=limits,
                connect_timeout=timeout,
                max_listener_queue=max_listener_queue,
                settings=settings,
                project=project,
                handlers=declared_handlers(sdk_handlers),
                serve_handlers=serve_handlers,
                resolve_secret=resolve_secret,
            )
        )

    @property
    def engine(self) -> EngineInfo:
        """The engine reached, read without a round trip.

        How it was reached, its Product, Product version and protocol
        version, its home, the executable started and a Daemon's address.
        """
        return self._connection.engine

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

        A start that resumed its Run is logged at info, and one that found it
        ended at warning, on the `goodfetch.client.run` logger. It tells the
        engine the effective level of `goodfetch.engine` first when that
        changed since the engine was last told.

        Args:
            run_id: Names the Run for good: a start with an existing Run ID
                resumes the Run if it was interrupted, or returns it as it
                ended (`started_as` says which); the engine generates one
                when it is left out. A Run another engine writes fails with
                `run_in_use`, one begun with other inputs with
                `run_conflict`, and an ID off its pattern with
                `run_id_invalid`.
            tags: Its tags: at most 16, each at most 64 characters
                (ADR 0036).
            limits: Caps the Run: a start that names it again lowers its
                Limits, never raises them (`limit_raise_refused`).
            settings: The Run's own settings, over the Connection's, which
                its Sessions and pages inherit (ADR 0083): a key left out
                inherits, `None` clears one that can be cleared, and a
                duration is a `timedelta`, sent in whole milliseconds.
            timeout: How long the Run may last, as `timeout.run` for this
                Run: its setting's value when left out, none for `None`; a
                `timedelta` of zero or less raises `SettingInvalidError`
                before anything is sent.
            plan: The Plan file the Run follows, an input of the Run: a
                start that names the Run again with another fails with
                `run_conflict`.
            recording: The Response recording the Run replays or records
                (ADR 0105), an input of the Run, never a setting.
            accept_plugin_change: Each Plugin whose change since the Run
                last ran a resume accepts (ADR 0033).
            group_member: Optional Group member pin in a Daemon group
                (ADR 0055).
            resend: When False, suppresses automatic transport resend on
                reconnect (ADR 0081).
            dispatch_timeout: Optional client-side wait/dispatch timeout for
                the start RPC call without rewriting `timeout.run`.
            on_dispatch: Invoked once the start request is written to the wire.

        A start whose task is cancelled once it is sent sends `$/cancel`
        naming it, and the cancellation propagates.
        """
        warn_entry("run.start", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
        warn_deprecated_settings(settings, DEPRECATED_SETTINGS)
        return await self._connection.start(
            run_id=run_id,
            tags=tags,
            limits=limits,
            settings=settings,
            timeout=timeout,
            plan=plan,
            recording=recording,
            accept_plugin_change=accept_plugin_change,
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
    ) -> AsyncRun:
        """Starts a Recipe's run and returns once it is started (ADR 0102).

        Starts a Recipe's run, a Run with no handler in the program, and answers once
        it is started. Its Run ID works as `run.start`'s. With `detached`, the Run
        outlives the program that started it: closing its value frees only the
        value, `run.finish` waits for its end and `run.stop` stops it.

        Experimental: outside semver until it is promoted (ADR 0030).

        Args:
            recipe: An installed Recipe's name, or the path to its manifest.
            run_id: Names the Run for good, as `start`'s.
            tags: Its tags, as `start`'s.
            limits: Caps the Run, as `start`'s.
            settings: The Run's own settings, as `start`'s.
            recording: The Response recording the Run replays or records
                (ADR 0105), an input of the Run, never a setting.
            timeout: How long the Run may last, as `timeout.run` for this
                Run: its setting's value when left out, none for `None`; a
                `timedelta` of zero or less raises `SettingInvalidError`
                before anything is sent.
            detached: Whether the Run outlives the program: closing its
                value, or the Connection, then sends no `run.abort`.
            group_member: Optional Group member pin in a Daemon group
                (ADR 0055).
            resend: When False, suppresses automatic transport resend on
                reconnect (ADR 0081).
            dispatch_timeout: Optional client-side wait/dispatch timeout for
                the start RPC call without rewriting `timeout.run`.
            on_dispatch: Invoked once the start request is written to the wire.
        """
        warn_entry("recipe.start", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
        warn_deprecated_settings(settings, DEPRECATED_SETTINGS)
        return await self._connection.start_recipe(
            recipe,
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

        Args:
            target: What the Run does: an `ExtractTarget`, an `AgentTarget`
                or a `PlanReplayTarget`.
            run_id: Names the Run for good, as `start`'s.
            tags: Its tags, as `start`'s.
            limits: Caps the Run, as `start`'s.
            settings: The Run's own settings, as `start`'s.
            recording: The Response recording, as `start_recipe`'s.
            timeout: How long the Run may last, as `start_recipe`'s.
            detached: Whether the Run outlives the program, as
                `start_recipe`'s.
            group_member: Optional Group member pin in a Daemon group,
                as `start_recipe`'s.
            resend: When False, suppresses automatic transport resend on
                reconnect (ADR 0081).
            dispatch_timeout: Optional client-side wait/dispatch timeout for
                the start RPC call.
            on_dispatch: Invoked once the start request is written to the wire.
        """
        warn_entry("catalog_run.start", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
        warn_deprecated_settings(settings, DEPRECATED_SETTINGS)
        return await self._connection.start_catalog_run(
            target,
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

    async def open_run(self, run_id: str) -> AsyncRunView:
        """Opens a view of the Run `run_id` names, with no round trip (ADR 0102).

        The Run is one another program started, such as a detached Run. The
        view takes no writer role, and closing it frees only the view.
        Raises `ClosedError` once the Connection is closed.
        """
        return await self._connection.open_run(run_id)

    async def call(
        self,
        operation: str,
        params: Mapping[str, JsonValue] | None = None,
        *,
        timeout: timedelta | NotGiven | None = not_given,
        form: Form | str | None = None,
    ) -> JsonValue:
        """Sends `operation`, one acting on no value, as the wire's JSON (ADR 0099).

        The way down to an operation the SDK does not generate, such as
        Foxhound's `run.list` on a Foxhound engine. `params` are sent and
        the result answered as on the wire, in snake_case. `timeout` is
        sent as the operation's own; cancelling the task cancels the call.
        `form` optionally overrides the naming form the engine renders error
        messages and `fix` hints in (e.g. `"tool"` for Framework adapters).
        It is never retried, and raises `closed` once the Connection is
        closed.
        """
        sent = raw_params(operation, params, timeout, form=form)
        return await self._connection.raw(operation, sent)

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
        it too. The Connection's own `settings` are what each Run it starts
        inherits. Raises `closed` once the Connection is closed.
        """
        return await self._connection.explain_settings(keys)

    async def convert(self, params: ConvertParams) -> ConvertResult:
        """Converts caller-supplied Base64 bytes (HTML or PDF) offline.

        Converts caller-supplied Base64 bytes (HTML or PDF) offline into text,
        Markdown, fields, or per-page/layout views with zero network, browser,
        Run, or persistence.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        return await self._connection.convert(params)

    async def close(self) -> None:
        """Closes the Connection; idempotent.

        Closes every Run it opened first, stopping one still running, cancels
        the calls in flight, then stops an Attached engine and waits for it;
        a Daemon is only disconnected. Any later call fails with `closed`.
        """
        await self._connection.close()


class Connecting:
    """An `AsyncCollie` being opened: await it, or open it with `async with`."""

    def __init__(self, opening: Callable[[], Awaitable[ClientConnection]]) -> None:
        """Takes what opens the Connection, run once it is awaited or entered."""

        async def connect() -> AsyncCollie:
            return AsyncCollie(await opening())

        self._opening = Opening(connect)

    def __await__(self) -> Generator[object, None, AsyncCollie]:
        """Opens the Connection."""
        return self._opening.__await__()

    async def __aenter__(self) -> AsyncCollie:
        """Opens the Connection for an `async with` block."""
        return await self._opening.enter()

    async def __aexit__(self, *_: object) -> None:
        """Closes the Connection the block opened."""
        await self._opening.close()


class Collie(Connection):
    """A Connection to an engine: the entry point of the sync API.

    The engine is Collie's or Foxhound's (ADR 0095).
    It runs on a private daemon thread of its own, never on the caller's
    event loop, so it works in a notebook cell, in Streamlit and in a sync
    tool's thread; called from `async def`, it blocks that loop, where
    `AsyncCollie` does not. Any number of threads may share it and its Runs
    (ADR 0081). Opened by `connect()`, never constructed directly; `with`
    closes it.
    """

    def __init__(self, loop: PrivateLoop, connection: ClientConnection) -> None:
        """Takes the private loop and the open Connection it drives there."""
        self._loop = loop
        self._connection = connection
        self._schedules = Schedules(loop, connection)
        self._identities = Identities(loop, connection)
        self._close_lock = threading.Lock()
        self._closed = False
        self._close_failure: Exception | None = None
        register_connection(self, connection)

    @property
    def schedules(self) -> Schedules:
        """The Schedules of the engine's major, as `AsyncCollie.schedules` are.

        Reached without a round trip.
        """
        return self._schedules

    @property
    def identities(self) -> Identities:
        """The Saved identities of the engine's major, as `AsyncCollie.identities` are.

        Reached without a round trip.
        """
        return self._identities

    @staticmethod
    def connect(
        *,
        env: Mapping[str, str] | None = None,
        engine: EngineChoice = "auto",
        limits: Limits | None = None,
        timeout: timedelta | NotGiven | None = not_given,
        max_listener_queue: int = MAX_LISTENER_QUEUE,
        settings: Settings | None = None,
        project: str | os.PathLike[str] | NotGiven | None = not_given,
        resolve_secret: SecretResolver | None = None,
        **sdk_handlers: Unpack[SdkHandlerOptions],
    ) -> Collie:
        """Reaches Collie's engine and finishes `hello`.

        Open it with `with`, which closes it. `engine` chooses the engine
        (ADR 0024): `auto`, the default, takes the remote Daemon
        `GOODFETCH_URL` names with `GOODFETCH_TOKEN`'s token, else the
        running Daemon of the Goodfetch home, else starts an Attached
        engine; `attached` always starts one; `daemon` reaches the Daemon,
        starting it when none runs; `RemoteDaemon(url, token)` reaches that
        remote Daemon, on a loopback `ws://` address. This machine's Daemon
        refusing Collie by Product or version is waited past when it hands
        over to its major's pick; otherwise `auto` starts an Attached engine
        in its place, `engine.fallback` saying why, with one warning on
        `goodfetch.client`, and `daemon` raises the refusal, its `fix`
        naming this executable's `daemon restart` (ADR 0098). The engine
        reached is logged at info on `goodfetch.client`. `env` is the
        environment map, read here and never at import: the process's own
        when left out.
        `limits` caps the Connection (ADR 0080); it only lowers what covers
        its work. `timeout` is how long `hello` waits for the engine's
        answer: `timeout.connect`'s 30 s when left out, none for `None`;
        past it, `DeadlineExceededError` naming `timeout.connect` raises
        (ADR 0083). `max_listener_queue` is how many events a Session's
        listener holds that it has not yet got (1,024 when left out): past
        it, the listener loses those that follow and, once it got the ones
        it held, is removed and ends with `listener_events_lost`, logged at
        error on `goodfetch.client`; the other listeners go on. Events come
        up to 16 at a time, so a bound below 16 can end even a listener that
        returns at once. An amount the SDK cannot turn exactly, a `timeout`
        of zero or less, a `max_listener_queue` that is no whole number of 1
        or more, a refused `engine` or `GOODFETCH_URL`, or a deployment
        variable set but empty, not Unicode or unparsable by the engine
        (`setting_invalid`), a
        `GOODFETCH_` variable off the closed list (`setting_unknown`, naming
        the closest), a missing executable (`engine_not_found`), a Daemon
        nothing reaches or that refuses its token (`daemon_unreachable`), a
        refused Product (`not_in_product`) or version, or a refused Limit
        raises here, with a `fix`, leaving neither Attached engine nor
        thread behind. The engine sends its logs from the effective level of
        `goodfetch.engine`, read here (ADR 0078).

        `settings` are the Connection's own, sent in `hello`, which every
        Run it starts inherits (ADR 0083): a key left out inherits
        configuration, `None` clears one that can be cleared, a duration is
        a `timedelta`, sent in whole milliseconds, and a Run's own
        `settings` win over them key by key. A key the Connection does not
        take fails the opening with the engine's error, such as
        `setting_not_applicable` or `setting_locked`. `project` is the
        project file to read, as `AsyncCollie.connect()` reads it.
        """
        serve_handlers = serve_sync_handlers(sdk_handlers)
        return open_sync(
            functools.partial(
                open_engine,
                _COLLIE,
                env=env,
                engine=engine,
                limits=limits,
                connect_timeout=timeout,
                max_listener_queue=max_listener_queue,
                settings=settings,
                project=project,
                handlers=declared_handlers(sdk_handlers),
                serve_handlers=serve_handlers,
                resolve_secret=(
                    None
                    if resolve_secret is None
                    else sync_secret_resolver(resolve_secret)
                ),
            ),
            Collie,
        )

    @property
    def engine(self) -> EngineInfo:
        """The engine reached, read without a round trip.

        How it was reached, its Product, Product version and protocol
        version, its home, the executable started and a Daemon's address.
        """
        return self._connection.engine

    def start(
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
    ) -> Run:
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

        A start that resumed its Run is logged at info, and one that found it
        ended at warning, on the `goodfetch.client.run` logger. It tells the
        engine the effective level of `goodfetch.engine` first when that
        changed since the engine was last told.

        Args:
            run_id: Names the Run for good: a start with an existing Run ID
                resumes the Run if it was interrupted, or returns it as it
                ended (`started_as` says which); the engine generates one
                when it is left out. A Run another engine writes fails with
                `run_in_use`, one begun with other inputs with
                `run_conflict`, and an ID off its pattern with
                `run_id_invalid`.
            tags: Its tags: at most 16, each at most 64 characters
                (ADR 0036).
            limits: Caps the Run: a start that names it again lowers its
                Limits, never raises them (`limit_raise_refused`).
            settings: The Run's own settings, over the Connection's, which
                its Sessions and pages inherit (ADR 0083): a key left out
                inherits, `None` clears one that can be cleared, and a
                duration is a `timedelta`, sent in whole milliseconds.
            timeout: How long the Run may last, as `AsyncCollie.start`'s.
            plan: The Plan file the Run follows, as `AsyncCollie.start`'s.
            recording: The Response recording the Run replays or records,
                as `AsyncCollie.start`'s.
            accept_plugin_change: Each Plugin whose change a resume
                accepts, as `AsyncCollie.start`'s.
            group_member: Optional Group member pin in a Daemon group,
                as `AsyncCollie.start`'s.
            resend: When False, suppresses automatic transport resend on
                reconnect, as `AsyncCollie.start`'s.
            dispatch_timeout: Optional client-side wait/dispatch timeout for
                the start RPC call, as `AsyncCollie.start`'s.
            on_dispatch: Invoked once the start request is written to the wire,
                as `AsyncCollie.start`'s.
        """
        warn_entry("run.start", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
        warn_deprecated_settings(settings, DEPRECATED_SETTINGS)
        starting = functools.partial(
            self._connection.start,
            run_id=run_id,
            tags=None if tags is None else list(tags),
            limits=limits,
            settings=settings,
            timeout=timeout,
            plan=plan,
            recording=recording,
            accept_plugin_change=(
                None if accept_plugin_change is None else list(accept_plugin_change)
            ),
            group_member=group_member,
            resend=resend,
            dispatch_timeout=dispatch_timeout,
            on_dispatch=on_dispatch,
        )
        try:
            run = self._loop.call(starting)
        except LoopStopped:
            raise closed_error("run.start") from None
        return Run(self._loop, run)

    def start_recipe(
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
    ) -> Run:
        """Starts a Recipe's run, as `AsyncCollie.start_recipe` says.

        Starts a Recipe's run, a Run with no handler in the program, and answers once
        it is started. Its Run ID works as `run.start`'s. With `detached`, the Run
        outlives the program that started it: closing its value frees only the
        value, `run.finish` waits for its end and `run.stop` stops it.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_entry("recipe.start", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
        warn_deprecated_settings(settings, DEPRECATED_SETTINGS)
        starting = functools.partial(
            self._connection.start_recipe,
            recipe,
            run_id=run_id,
            tags=None if tags is None else list(tags),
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
        try:
            run = self._loop.call(starting)
        except LoopStopped:
            raise closed_error("recipe.start") from None
        return Run(self._loop, run)

    def start_catalog_run(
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
    ) -> Run:
        """Starts a code-free catalog run, as `AsyncCollie.start_catalog_run` says.

        Starts a code-free catalog run, a Run with no handler in the program whose
        verbs come from the catalog (ADR 0036): an Extraction of a page by a schema,
        `extract`, an Agent task, `agent`, or a Plan replayed with no model call,
        `plan_replay`; and answers once it is started. Its Run ID works as
        `run.start`'s. With `detached`, the Run outlives the program that started
        it: closing its value frees only the value, `run.finish` waits for its end
        and `run.stop` stops it.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_entry("catalog_run.start", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
        warn_deprecated_settings(settings, DEPRECATED_SETTINGS)
        starting = functools.partial(
            self._connection.start_catalog_run,
            target,
            run_id=run_id,
            tags=None if tags is None else list(tags),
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
        try:
            run = self._loop.call(starting)
        except LoopStopped:
            raise closed_error("catalog_run.start") from None
        return Run(self._loop, run)

    def open_run(self, run_id: str) -> RunView:
        """Opens a view of a Run by its ID, as `AsyncCollie.open_run` says."""
        opening = functools.partial(self._connection.open_run, run_id)
        try:
            view = self._loop.call(opening)
        except LoopStopped:
            raise closed_error("open_run") from None
        return RunView(self._loop, view)

    def call(
        self,
        operation: str,
        params: Mapping[str, JsonValue] | None = None,
        *,
        timeout: timedelta | NotGiven | None = not_given,
        form: Form | str | None = None,
    ) -> JsonValue:
        """Sends `operation`, as `AsyncCollie.call` does, and waits for its result."""
        sent = raw_params(operation, params, timeout, form=form)
        try:
            return self._loop.call(
                functools.partial(self._connection.raw, operation, sent)
            )
        except LoopStopped:
            raise closed_error(operation) from None

    def explain_settings(
        self, keys: Iterable[str] | None = None
    ) -> SettingsExplanation:
        """What the Connection runs with, as `AsyncCollie.explain_settings` says.

        Shows each setting's effective value, the layer that set it and the
        layer that locked it, from the built-in defaults, the Operator policy,
        user configuration, the project configuration given and the run layer:
        the Connection's own settings with the run values given over them, a
        live Run's as it opened when `run_id` names one, or an open Session's
        over its Run's and Connection's when `session_id` names one; and lists
        the keys only the other Product honours as that Product's.
        """
        explaining = functools.partial(
            self._connection.explain_settings, None if keys is None else list(keys)
        )
        try:
            return self._loop.call(explaining)
        except LoopStopped:
            raise closed_error("config.explain") from None

    def convert(self, params: ConvertParams) -> ConvertResult:
        """Converts caller-supplied Base64 bytes (HTML or PDF) offline.

        Converts caller-supplied Base64 bytes (HTML or PDF) offline into text,
        Markdown, fields, or per-page/layout views with zero network, browser,
        Run, or persistence.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        try:
            return self._loop.call(functools.partial(self._connection.convert, params))
        except LoopStopped:
            raise closed_error("document.convert") from None

    def close(self) -> None:
        """Closes the Connection and joins its thread; idempotent, from any thread.

        Closes every Run it opened first, stopping one still running, cancels
        the calls in flight, then stops an Attached engine and waits for it;
        a Daemon is only disconnected. Any later call fails with `closed`; a
        later close raises the first one's failure.
        """
        with self._close_lock:
            if not self._closed:
                try:
                    self._loop.call(self._connection.close)
                except LoopStopped:
                    # An interrupted close stopped the loop after the close ended.
                    pass
                except Exception as failure:
                    self._close_failure = failure
                finally:
                    self._closed = True
                    self._loop.stop()
        if self._close_failure is not None:
            raise self._close_failure


def async_connect_over(
    transport: ByteStream,
    *,
    max_listener_queue: int = MAX_LISTENER_QUEUE,
    settings: Settings | None = None,
    resolve_secret: AsyncSecretResolver | None = None,
    **sdk_handlers: Unpack[AsyncSdkHandlerOptions],
) -> Connecting:
    """Opens an `AsyncCollie` over `transport`, with no process behind it.

    `max_listener_queue`, `settings`, `resolve_secret` and the Plugin-kind
    handler maps are `connect()`'s.
    """
    serve_handlers = serve_async_handlers(sdk_handlers)
    return Connecting(
        functools.partial(
            open_over,
            _COLLIE,
            transport,
            max_listener_queue=max_listener_queue,
            settings=settings,
            handlers=declared_handlers(sdk_handlers),
            serve_handlers=serve_handlers,
            resolve_secret=resolve_secret,
        )
    )


def connect_over(
    transport: ByteStream,
    *,
    max_listener_queue: int = MAX_LISTENER_QUEUE,
    settings: Settings | None = None,
    resolve_secret: SecretResolver | None = None,
    **sdk_handlers: Unpack[SdkHandlerOptions],
) -> Collie:
    """Opens a sync `Collie` over `transport`, with no process behind it.

    Its private loop drives `transport`, so a transport bound to another
    event loop does not fit. `max_listener_queue`, `settings`, `resolve_secret`
    and the Plugin-kind handler maps are `connect()`'s.
    """
    serve_handlers = serve_sync_handlers(sdk_handlers)
    return open_sync(
        functools.partial(
            open_over,
            _COLLIE,
            transport,
            max_listener_queue=max_listener_queue,
            settings=settings,
            handlers=declared_handlers(sdk_handlers),
            serve_handlers=serve_handlers,
            resolve_secret=(
                None if resolve_secret is None else sync_secret_resolver(resolve_secret)
            ),
        ),
        Collie,
    )

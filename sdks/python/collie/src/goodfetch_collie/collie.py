"""Collie's Connection types (ADRs 0078, 0081, 0090 and 0095).

`AsyncCollie.connect()` and the sync `Collie.connect()` find Collie's
executable, start it as an Attached engine with exactly the program's
environment map, finish `hello`, naming Collie, and set the Connection's
Limits before they return.
Everything else is the client package's common Connection (`AsyncConnection` /
`Connection`). The sync `Collie` runs it on a private thread of its own, which
`close()` joins. TypeScript's `collie.ts` is its twin.
"""

from __future__ import annotations

import functools
from pathlib import Path
from typing import TYPE_CHECKING, Unpack

from goodfetch_collie_client._lifecycle import Opening, open_sync
from goodfetch_collie_client._sdk_handlers import (
    declared_handlers,
    serve_async_handlers,
    serve_sync_handlers,
)
from goodfetch_collie_client.connection_type import AsyncConnection, Connection
from goodfetch_collie_client.generated.connection import (
    COLLIE_ENGINE_PATH_VARIABLE,
    COLLIE_EXECUTABLE,
)
from goodfetch_collie_client.generated.errors import ERROR_CLASSES
from goodfetch_collie_client.generated.operations import OPERATION_CLASSES
from goodfetch_collie_client.handle import NotGiven, not_given
from goodfetch_collie_client.listeners import MAX_LISTENER_QUEUE
from goodfetch_collie_client.product_connection import (
    ProductPackage,
    open_engine,
    open_over,
)
from goodfetch_collie_client.secrets import sync_secret_resolver

from goodfetch_collie._internal import register_connection

if TYPE_CHECKING:
    import os
    from collections.abc import Awaitable, Callable, Generator, Mapping
    from datetime import timedelta

    from anyio.abc import ByteStream
    from goodfetch_collie_client.connection import ClientConnection
    from goodfetch_collie_client.engine_choice import EngineChoice
    from goodfetch_collie_client.generated.plugins import (
        AsyncSdkHandlerOptions,
        SdkHandlerOptions,
    )
    from goodfetch_collie_client.generated.settings import Settings
    from goodfetch_collie_client.limits import Limits
    from goodfetch_collie_client.portal import PrivateLoop
    from goodfetch_collie_client.secrets import AsyncSecretResolver, SecretResolver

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
        super().__init__(connection)
        register_connection(self, connection)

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
        super().__init__(loop, connection)
        register_connection(self, connection)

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

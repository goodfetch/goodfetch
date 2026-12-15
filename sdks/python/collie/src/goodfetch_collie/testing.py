"""Collie's testing kit (ADRs 0069, 0090 and 0105).

`AsyncTestEngine` and `TestEngine` start a real Collie engine for a test, an
Attached engine, whose connection is an `AsyncCollie` or a `Collie`, with
the client package's `TestEngineOptions`. `async_connect_over` and
`connect_over` open Collie's Connection over a transport the test holds,
such as the Scripted engine's in-memory player, so a program's tests run its
code with no engine process: the same Connection as `connect()`'s. Importing
it reads, patches and logs nothing (ADR 0078). TypeScript's
`@goodfetch/collie/testing` is its twin.
"""

from __future__ import annotations

from typing import TYPE_CHECKING

from goodfetch_collie_client._lifecycle import Opening
from goodfetch_collie_client.generated.connection import COLLIE_ENGINE_PATH_VARIABLE
from goodfetch_collie_client.testing import (
    AsyncProductEngine,
    ProductEngine,
    ReconciliationAnswer,
    TestEngineOptions,
    fake_error,
    start_async_product,
    start_product,
)

from goodfetch_collie._internal import enable_empty_replay_by_default
from goodfetch_collie.collie import (
    AsyncCollie,
    Collie,
    async_connect_over,
    connect_over,
)

if TYPE_CHECKING:
    from collections.abc import Generator
    from typing import Unpack

    from goodfetch_collie_client.testing import TestEngineParts

__all__ = [
    "AsyncTestEngine",
    "ReconciliationAnswer",
    "StartingTestEngine",
    "TestEngine",
    "TestEngineOptions",
    "async_connect_over",
    "connect_over",
    "fake_error",
]


class AsyncTestEngine(AsyncProductEngine[AsyncCollie]):
    """A real Collie engine for a test, in the async API.

    An Attached engine in a temporary Goodfetch home, removed when it closes,
    with a cleared environment, `egress.offline` on, short durations and no
    project file unless the test names one. Browsers come from the caller's
    Browser cache, `GOODFETCH_BROWSERS_PATH`'s or the caller's Goodfetch
    home's, which a missing browser leaves as it was: `egress.offline` fails
    its launch with `artifact_unavailable_offline`, whose `fix` names
    `goodfetch-collie browser install`. Opened by `start()`; `async with`
    closes it.
    """

    def __init__(self, connection: AsyncCollie, home: str) -> None:
        """Takes the open connection and the temporary home it removes on close."""
        super().__init__(connection, home)

    @staticmethod
    def start(**options: Unpack[TestEngineOptions]) -> StartingTestEngine:
        """Starts a test engine with `options`: await it, or open it with `async with`.

        It raises what `AsyncCollie.connect()` raises, such as
        `setting_invalid` for a project file that is not there, leaving no
        temporary home behind.
        """
        return StartingTestEngine(options)

    @property
    def connection(self) -> AsyncCollie:
        """The connection to the engine, on which the code under test runs unchanged."""
        return self._connection


class StartingTestEngine:
    """An `AsyncTestEngine` being started: await it, or open it with `async with`."""

    def __init__(self, options: TestEngineOptions) -> None:
        """Takes the options it starts the engine with, once awaited or entered."""

        async def connect(parts: TestEngineParts) -> AsyncCollie:
            connection = await AsyncCollie.connect(
                env=parts.env,
                engine="attached",
                settings=parts.settings,
                project=parts.project,
            )
            enable_empty_replay_by_default(connection)
            return connection

        async def start() -> AsyncTestEngine:
            connection, home = await start_async_product(
                options, COLLIE_ENGINE_PATH_VARIABLE, connect
            )
            return AsyncTestEngine(connection, home)

        self._opening = Opening(start)

    def __await__(self) -> Generator[object, None, AsyncTestEngine]:
        """Starts the test engine."""
        return self._opening.__await__()

    async def __aenter__(self) -> AsyncTestEngine:
        """Starts the test engine for an `async with` block."""
        return await self._opening.enter()

    async def __aexit__(self, *_: object) -> None:
        """Closes the test engine the block started."""
        await self._opening.close()


class TestEngine(ProductEngine[Collie]):
    """A real Collie engine for a test, in the sync API, as `AsyncTestEngine` is.

    Opened by `start()`; `with` closes it.
    """

    def __init__(self, connection: Collie, home: str) -> None:
        """Takes the open connection and the temporary home it removes on close."""
        super().__init__(connection, home)

    @staticmethod
    def start(**options: Unpack[TestEngineOptions]) -> TestEngine:
        """Starts a test engine with `options`, as `AsyncTestEngine.start()` does."""

        def connect(parts: TestEngineParts) -> Collie:
            connection = Collie.connect(
                env=parts.env,
                engine="attached",
                settings=parts.settings,
                project=parts.project,
            )
            enable_empty_replay_by_default(connection)
            return connection

        connection, home = start_product(options, COLLIE_ENGINE_PATH_VARIABLE, connect)
        return TestEngine(connection, home)

    @property
    def connection(self) -> Collie:
        """The connection to the engine, on which the code under test runs unchanged."""
        return self._connection

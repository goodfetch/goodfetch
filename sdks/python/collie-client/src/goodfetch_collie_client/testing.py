"""The testing kit's shared part (ADRs 0069, 0095 and 0105).

Each Product's kit re-exports `TestEngineOptions`, what a test engine starts
with, and its test engines are an `AsyncTestEngine` and a `TestEngine`, the
async and sync shapes every Product's test engine has. A Product's kit
starts an Attached engine in a temporary Goodfetch home with a cleared
environment, `egress.offline` and `browser_cache.read_only` on, short
durations and no project file unless the test names one; every host its
`network.resolve` maps to loopback alone is the only one a Run's requests
reach, live. Importing it reads, patches and logs nothing (ADR 0078).
Rust's `testing` module of `goodfetch-collie-client` is its twin.
"""

from __future__ import annotations

import asyncio
import ipaddress
import os
import shutil
import sqlite3
import sys
import tempfile
import threading
from dataclasses import dataclass
from datetime import UTC, datetime, timedelta
from typing import TYPE_CHECKING, Any, Generic, Literal, Protocol, TypedDict, TypeVar

import anyio
import anyio.to_thread
from pydantic import BaseModel

from goodfetch_collie_client._installed_executables import BROWSERS_PATH_VARIABLE
from goodfetch_collie_client._lifecycle import Opening
from goodfetch_collie_client.engine_choice import HOME_VARIABLE, home_of, line_of
from goodfetch_collie_client.generated.errors import RunNotFoundError, ValueInvalidError
from goodfetch_collie_client.goodfetch_error import BaseGoodfetchError

if TYPE_CHECKING:
    from collections.abc import Awaitable, Callable, Generator, Mapping, Sequence
    from typing import Self, Unpack

    from goodfetch_collie_client.connection_type import AsyncConnection, Connection
    from goodfetch_collie_client.generated.models import ModelUsage, SettingLimit
    from goodfetch_collie_client.generated.settings import (
        ConnectionBrowserCacheSettings,
        ConnectionEgressSettings,
        ConnectionTimeoutSettings,
        Settings,
    )
    from goodfetch_collie_client.goodfetch_error import ErrorFields

__all__ = [
    "AsyncTestEngine",
    "ReconciliationAnswer",
    "TestEngine",
    "TestEngineOptions",
    "fake_error",
]

_Connection_co = TypeVar("_Connection_co", covariant=True)
_Error_co = TypeVar("_Error_co", bound=BaseGoodfetchError, covariant=True)


class _ErrorClass(Protocol[_Error_co]):
    """A generated GoodfetchError subclass constructor."""

    __name__: str

    def __call__(self, message: str, **fields: Unpack[ErrorFields]) -> _Error_co:
        """Builds an error instance from its message and optional fields."""
        ...


ReconciliationAnswer = Literal["happened", "did_not_happen"]
"""A person's answer about an uncertain Effect on a test engine (ADRs 0029 and 0106)."""

_SHORT = timedelta(seconds=5)
"""How long the test engine's calls wait where the catalog's defaults wait 30 s.

A page's actions, navigations, waits and first bytes, and a Run's close, so
a test that went wrong fails in seconds. A test's own settings take the
place of each.
"""


class TestEngineOptions(TypedDict, total=False):
    """What a test engine starts with, each left out for the kit's isolations alone.

    `settings` are the connection's, over the kit's: `network.resolve`'s
    hosts mapped to loopback alone are the hosts its Runs reach, live, and a
    key it gives, such as `timeout.navigation`, takes the place of the
    kit's. `env` is the environment map the kit reads `GOODFETCH_HOME`,
    `GOODFETCH_BROWSERS_PATH` and its Product's engine-path variable from,
    and no other variable, in place of the process's own; the engine's own
    environment stays cleared. `project` is the project file to read (ADR
    0083), a relative one from the working directory, in place of none.
    """

    settings: Settings
    env: Mapping[str, str]
    project: str | os.PathLike[str]


class AsyncTestEngine(Protocol[_Connection_co]):
    """A Product's test engine in the async API, whose connection is the Product's.

    Closing it closes the connection, then removes its temporary Goodfetch
    home; `async with` closes it.
    """

    @property
    def connection(self) -> _Connection_co:
        """The Product's connection, on which the code under test runs unchanged."""
        ...

    async def reconcile(
        self, run_id: str, key: str, answer: ReconciliationAnswer
    ) -> None:
        """Answers (`happened` or `did_not_happen`) an uncertain Effect.

        Exists in the testing kit only (ADRs 0029 and 0106).
        """
        ...

    async def close(self) -> None:
        """Closes the connection, then removes the temporary Goodfetch home.

        The home is removed even when closing the connection raises.
        """
        ...

    async def __aenter__(self) -> Self:
        """The test engine, for an `async with` block that closes it."""
        ...

    async def __aexit__(self, *_: object) -> None:
        """Closes the test engine."""
        ...


class TestEngine(Protocol[_Connection_co]):
    """A Product's test engine in the sync API, as `AsyncTestEngine` is in async.

    `with` closes it.
    """

    @property
    def connection(self) -> _Connection_co:
        """The Product's connection, on which the code under test runs unchanged."""
        ...

    def reconcile(self, run_id: str, key: str, answer: ReconciliationAnswer) -> None:
        """Answers (`happened` or `did_not_happen`) an uncertain Effect.

        Exists in the testing kit only (ADRs 0029 and 0106).
        """
        ...

    def close(self) -> None:
        """Closes the connection, then removes the temporary Goodfetch home.

        The home is removed even when closing the connection raises.
        """
        ...

    def __enter__(self) -> Self:
        """The test engine, for a `with` block that closes it."""
        ...

    def __exit__(self, *_: object) -> None:
        """Closes the test engine."""
        ...


@dataclass(frozen=True)
class TestEngineParts:
    """What a Product's kit connects its test engine with, which `parts_of` answers."""

    env: dict[str, str]
    """The engine's private home and runtime, plus the caller's browsers and engine."""
    settings: Settings
    """The connection's settings, the test's over the kit's."""
    project: str | os.PathLike[str] | None
    """The project file the test named, else `None`, which reads none."""


AsyncProductT = TypeVar("AsyncProductT", bound="AsyncConnection")
ProductT = TypeVar("ProductT", bound="Connection")
_EngineT = TypeVar("_EngineT", bound="AsyncProductEngine[Any]")


class EmptyReplayCapable(Protocol):
    """Underlying client connection supporting default empty replay in tests."""

    def enable_empty_replay_by_default(self) -> None:
        """Enables empty replay when no recording is configured."""
        ...


class StartingProductEngine(Generic[_EngineT]):
    """An async test engine being started: await it, or open it with `async with`."""

    __test__ = False

    def __init__(self, start: Callable[[], Awaitable[_EngineT]]) -> None:
        """Takes what starts the test engine, run once it is awaited or entered."""
        self._opening = Opening(start)

    def __await__(self) -> Generator[object, None, _EngineT]:
        """Starts the test engine."""
        return self._opening.__await__()

    async def __aenter__(self) -> _EngineT:
        """Starts the test engine for an `async with` block."""
        return await self._opening.enter()

    async def __aexit__(self, *_: object) -> None:
        """Closes the test engine the block started."""
        await self._opening.close()


def start_product(
    options: TestEngineOptions,
    engine_path_variable: str,
    connect: Callable[[TestEngineParts], ProductT],
) -> tuple[ProductT, str]:
    """Transfer the home to the caller only when the Connection is ready."""
    home = make_home()
    try:
        return connect(parts_of(options, home, engine_path_variable)), home
    except BaseException:
        remove_home(home)
        raise


async def start_async_product(
    options: TestEngineOptions,
    engine_path_variable: str,
    connect: Callable[[TestEngineParts], Awaitable[AsyncProductT]],
) -> tuple[AsyncProductT, str]:
    """Remove an unclaimed home even when opening is cancelled."""
    # asyncio shutdown can cancel both the caller and its child while the
    # worker is still in mkdtemp. Only the handoff needs to be atomic.
    handoff = threading.Lock()
    abandoned = False
    pending: str | None = None
    failure: BaseException | None = None

    def create_home() -> None:
        nonlocal pending
        path = make_home()
        with handoff:
            if not abandoned:
                pending = path
                return
        remove_home(path)

    async def run_worker() -> None:
        # Join the worker on caller cancellation, but keep admission cancellable.
        nonlocal failure
        try:
            await anyio.to_thread.run_sync(create_home)
        except BaseException as error:
            # Report the original error without wrapping it in an ExceptionGroup.
            failure = error

    try:
        async with anyio.create_task_group() as group:
            group.start_soon(run_worker)
        if failure is not None:
            raise failure
        home = pending
        assert home is not None
        return await connect(parts_of(options, home, engine_path_variable)), home
    except BaseException as error:
        with handoff:
            abandoned = True
            home = pending
        if home is not None:
            await _remove_home_async(
                home, already_cancelled=isinstance(error, asyncio.CancelledError)
            )
        raise


class AsyncProductEngine(Generic[AsyncProductT]):
    """Async testing kit ownership shared by the Products."""

    __test__ = False
    """Not a test class, though a test module imports it: pytest never collects it."""

    def __init__(self, connection: AsyncProductT, home: str) -> None:
        """Takes the open connection and the temporary home it removes on close."""
        self._connection = connection
        self._home = home

    async def reconcile(
        self, run_id: str, key: str, answer: ReconciliationAnswer
    ) -> None:
        """Answers (`happened` or `did_not_happen`) an uncertain Effect.

        Exists in the testing kit only (ADRs 0029 and 0106).
        """
        await anyio.to_thread.run_sync(
            reconcile_run_effect,
            self._home,
            self._connection.engine.version,
            run_id,
            key,
            answer,
        )

    async def close(self) -> None:
        """Closes the connection, then removes the temporary Goodfetch home.

        The home is removed even when closing the connection raises.
        """
        cancelled = False
        try:
            await self._connection.close()
        except asyncio.CancelledError:
            cancelled = True
            raise
        finally:
            await _remove_home_async(self._home, already_cancelled=cancelled)

    async def __aenter__(self) -> Self:
        """The test engine, for an `async with` block that closes it."""
        return self

    async def __aexit__(self, *_: object) -> None:
        """Closes the test engine."""
        await self.close()


class ProductEngine(Generic[ProductT]):
    """Sync testing kit ownership shared by the Products."""

    __test__ = False
    """Not a test class, though a test module imports it: pytest never collects it."""

    def __init__(self, connection: ProductT, home: str) -> None:
        """Takes the open connection and the temporary home it removes on close."""
        self._connection = connection
        self._home = home

    def reconcile(self, run_id: str, key: str, answer: ReconciliationAnswer) -> None:
        """Answers (`happened` or `did_not_happen`) an uncertain Effect.

        Exists in the testing kit only (ADRs 0029 and 0106).
        """
        reconcile_run_effect(
            self._home,
            self._connection.engine.version,
            run_id,
            key,
            answer,
        )

    def close(self) -> None:
        """Closes the connection, then removes the temporary Goodfetch home.

        The home is removed even when closing the connection raises.
        """
        try:
            self._connection.close()
        finally:
            remove_home(self._home)

    def __enter__(self) -> Self:
        """The test engine, for a `with` block that closes it."""
        return self

    def __exit__(self, *_: object) -> None:
        """Closes the test engine."""
        self.close()


def parts_of(
    options: TestEngineOptions, home: str, engine_path_variable: str
) -> TestEngineParts:
    """What a Product's kit connects with in the temporary Goodfetch home `home`.

    The caller's variables come from `options`' `env`, else the process's
    environment, read here; `engine_path_variable` is the Product's.
    """
    caller = options.get("env", os.environ)
    return TestEngineParts(
        env=engine_environment(caller, home, engine_path_variable),
        settings=isolated(options.get("settings", {})),
        project=options.get("project"),
    )


def make_home() -> str:
    """A new temporary Goodfetch home, which `remove_home` removes; it blocks."""
    return tempfile.mkdtemp(prefix="goodfetch-test-engine-")


def remove_home(home: str) -> None:
    """Removes the temporary Goodfetch home `home` and all it holds; it blocks."""
    shutil.rmtree(home, ignore_errors=True)


async def _remove_home_async(home: str, *, already_cancelled: bool) -> None:
    """Finish removing the home before propagating cancellation."""
    with anyio.CancelScope(shield=True):
        try:
            loop = asyncio.get_running_loop()
        except RuntimeError:
            loop = None

        if loop is None:
            await anyio.to_thread.run_sync(remove_home, home)
            return

        # Native Task.cancel() can interrupt AnyIO before it queues the work.
        # Submit before the first await and join the same job even at shutdown.
        removal = loop.run_in_executor(None, remove_home, home)
        cancellation = None
        while not removal.done():
            try:
                await asyncio.shield(removal)
            except asyncio.CancelledError as error:
                if cancellation is None:
                    cancellation = error
        removal.result()
        # Only a cancellation from this start or close takes precedence.
        # Raise outside the handler to preserve any other error as context.
        if cancellation is not None and not already_cancelled:
            raise cancellation


def engine_environment(
    caller: Mapping[str, str],
    home: str,
    engine_path_variable: str,
    *,
    platform: str = sys.platform,
) -> dict[str, str]:
    """The engine's environment map, every other variable of `caller` left out.

    `GOODFETCH_HOME` names `home`, `GOODFETCH_BROWSERS_PATH` the Browser cache
    of `caller`, its own variable's or its Goodfetch home's, and
    `engine_path_variable` is as `caller` sets it. OS runtime variables needed
    in a cleared child environment are included (`XDG_RUNTIME_DIR` on Linux,
    `SystemRoot` on Windows).
    """
    environment = {HOME_VARIABLE: home}
    # Without a runtime directory the Linux session bus falls back to the
    # user's socket in /run/user, exposing their keychain even with a cleared env.
    if platform == "linux":
        environment["XDG_RUNTIME_DIR"] = home
    # Windows Winsock needs SystemRoot in a cleared child environment to load
    # service providers; without it, sockets fail with WSAEPROVIDERFAILEDINIT (10106).
    if platform == "win32":
        system_root = next(
            (
                value
                for key, value in caller.items()
                if key.lower() == "systemroot" and value
            ),
            None,
        )
        if system_root is not None:
            environment["SystemRoot"] = system_root
    caller_home = home_of(caller)
    cache = caller.get(BROWSERS_PATH_VARIABLE) or (
        None if caller_home is None else os.path.join(caller_home, "browsers")
    )
    if cache is not None:
        environment[BROWSERS_PATH_VARIABLE] = cache
    engine = caller.get(engine_path_variable)
    if engine:
        environment[engine_path_variable] = engine
    return environment


def isolated(settings: Settings) -> Settings:
    """`settings` over the kit's isolations, `settings` itself left unchanged.

    `egress.offline` on, the hosts `network.resolve` maps to loopback alone
    as the only hosts allowed and the private hosts a page may reach,
    `browser_cache.read_only` on, so the caller's Browser cache is left as
    the test found it (issue 3458), and the short durations.
    """
    loopback = _loopback_hosts(settings.get("network", {}).get("resolve"))
    browser_cache: ConnectionBrowserCacheSettings = {
        "read_only": True,
        **settings.get("browser_cache", {}),
    }
    egress: ConnectionEgressSettings = {
        "offline": True,
        "allowed_domains": loopback,
        "private_ranges": list(loopback),
        **settings.get("egress", {}),
    }
    timeout: ConnectionTimeoutSettings = {
        "action": _SHORT,
        "navigation": _SHORT,
        "wait": _SHORT,
        "first_byte": _SHORT,
        "close": _SHORT,
        **settings.get("timeout", {}),
    }
    return {
        **settings,
        "browser_cache": browser_cache,
        "egress": egress,
        "timeout": timeout,
    }


def _loopback_hosts(resolve: Mapping[str, list[str]] | None) -> list[str]:
    """The hosts `resolve` maps to addresses that are all loopback, sorted."""
    if resolve is None:
        return []
    return sorted(
        host
        for host, addresses in resolve.items()
        if addresses and all(_is_loopback(address) for address in addresses)
    )


def _is_loopback(address: str) -> bool:
    """Whether `address` is a loopback IP address, an IPv4-mapped one included."""
    try:
        parsed = ipaddress.ip_address(address)
    except ValueError:
        return False
    if isinstance(parsed, ipaddress.IPv6Address) and parsed.ipv4_mapped is not None:
        return parsed.ipv4_mapped.is_loopback
    return parsed.is_loopback


def fake_error(
    error_class: _ErrorClass[_Error_co],
    *,
    message: str | None = None,
    details: BaseModel | Mapping[str, object] | None = None,
    operation: str | None = None,
    call_id: str | None = None,
    run_id: str | None = None,
    target: str | None = None,
    url: str | None = None,
    observed: str | None = None,
    limit: SettingLimit | None = None,
    fix: str | None = None,
    call_log: Sequence[str] | None = None,
    usage: ModelUsage | None = None,
    agent_task: Mapping[str, object] | None = None,
) -> _Error_co:
    """Builds an instance of `error_class` with group, retryable and typed details.

    For a program's own unit tests, with no engine (ADRs 0069 and 0105).
    `details` may be either the code's generated Pydantic details model or a
    wire-keyed mapping.
    """
    wire_details: Mapping[str, object] | None
    if isinstance(details, BaseModel):
        wire_details = details.model_dump(mode="json", by_alias=True, exclude_none=True)
    else:
        wire_details = details
    return error_class(
        message if message is not None else error_class.__name__,
        operation=operation,
        call_id=call_id,
        run_id=run_id,
        target=target,
        url=url,
        observed=observed,
        limit=limit,
        fix=fix,
        call_log=call_log,
        usage=usage,
        agent_task=agent_task,
        details=wire_details,
    )


def reconcile_run_effect(
    home: str,
    engine_version: str,
    run_id: str,
    key: str,
    answer: ReconciliationAnswer,
) -> None:
    """Reconciles an uncertain Effect in `run_id`'s SQLite Run file inside `home`.

    Stands for a person's answer in a Product's testing kit (ADRs 0029 and
    0106); no SDK or engine RPC operation offers it.
    """
    run_file = os.path.join(home, line_of(engine_version), "runs", run_id, "run.sqlite")
    if not os.path.exists(run_file):
        raise RunNotFoundError(
            f"TestEngine.reconcile: no Run file found for Run {run_id!r}"
        )
    conn = sqlite3.connect(run_file, timeout=5.0)
    try:
        cur = conn.execute(
            "SELECT entry, state, repeatable FROM effect_journal "
            "WHERE namespace = '' AND key = ? LIMIT 1",
            (key,),
        )
        row = cur.fetchone()
        if row is None:
            cur = conn.execute(
                "SELECT entry, state, repeatable FROM effect_journal "
                "WHERE key = ? "
                "AND (state = 'uncertain' OR (state = 'sent' AND repeatable = 0)) "
                "ORDER BY entry LIMIT 1",
                (key,),
            )
            row = cur.fetchone()
        if row is None:
            raise ValueInvalidError(
                f"TestEngine.reconcile: Effect {key!r} in Run {run_id!r} "
                "is not uncertain"
            )
        entry, state, repeatable = row
        if not (state == "uncertain" or (state == "sent" and repeatable == 0)):
            raise ValueInvalidError(
                f"TestEngine.reconcile: Effect {key!r} in Run {run_id!r} "
                "is not uncertain"
            )
        if answer == "happened":
            now = datetime.now(UTC).isoformat().replace("+00:00", "Z")
            conn.execute(
                "UPDATE effect_journal SET state = 'reconciled', "
                "reconciled_by = 'test-engine', reconciled_at = ? WHERE entry = ?",
                (now, entry),
            )
        else:
            conn.execute("DELETE FROM effect_journal WHERE entry = ?", (entry,))
        conn.commit()
    finally:
        conn.close()

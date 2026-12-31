"""The scope and thread ownership shared by both Products' bindings."""

from __future__ import annotations

from typing import TYPE_CHECKING, Generic, Protocol, TypeVar

from goodfetch_collie_client.portal import PrivateLoop

if TYPE_CHECKING:
    from collections.abc import Awaitable, Callable, Generator

    from goodfetch_collie_client.connection import ClientConnection

__all__ = ["Connecting", "Opening", "open_sync"]


class _Closeable(Protocol):
    async def close(self) -> None: ...


_Opened = TypeVar("_Opened", bound=_Closeable)
_Sync = TypeVar("_Sync")


class Opening(Generic[_Opened]):
    """Open on await or entry. Only the context manager owns its result."""

    def __init__(self, opening: Callable[[], Awaitable[_Opened]]) -> None:
        """Defer opening until the caller chooses how to take ownership."""
        self._opening = opening
        self._entered: _Opened | None = None

    def __await__(self) -> Generator[object, None, _Opened]:
        """Open once for this await."""
        return self._opening().__await__()

    async def enter(self) -> _Opened:
        """Keep the opened value until this scope exits."""
        self._entered = await self._opening()
        return self._entered

    async def close(self) -> None:
        """Close the value this scope opened."""
        if self._entered is not None:
            await self._entered.close()


class Connecting(Generic[_Opened]):
    """An async Connection being opened: await it, or open it with `async with`."""

    def __init__(self, opening: Callable[[], Awaitable[_Opened]]) -> None:
        """Takes what opens the Connection, run once it is awaited or entered."""
        self._opening = Opening(opening)

    def __await__(self) -> Generator[object, None, _Opened]:
        """Opens the Connection."""
        return self._opening.__await__()

    async def __aenter__(self) -> _Opened:
        """Opens the Connection for an `async with` block."""
        return await self._opening.enter()

    async def __aexit__(self, *_: object) -> None:
        """Closes the Connection the block opened."""
        await self._opening.close()


def open_sync(
    opening: Callable[[], Awaitable[ClientConnection]],
    wrap: Callable[[PrivateLoop, ClientConnection], _Sync],
) -> _Sync:
    """Open on a private loop and stop it if opening or wrapping fails."""
    loop = PrivateLoop()
    try:
        return wrap(loop, loop.call(opening))
    except BaseException:
        loop.stop()
        raise

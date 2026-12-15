"""Package-internal helpers for `goodfetch_collie` (never part of public API)."""

from __future__ import annotations

from typing import Protocol
from weakref import WeakKeyDictionary


class EmptyReplayCapable(Protocol):
    """Underlying client connection supporting default empty replay in tests."""

    def enable_empty_replay_by_default(self) -> None:
        """Enables empty replay when no recording is configured."""
        ...


_connections: WeakKeyDictionary[object, EmptyReplayCapable] = WeakKeyDictionary()


def register_connection(owner: object, connection: EmptyReplayCapable) -> None:
    """Associates a Collie wrapper instance with its underlying client connection."""
    _connections[owner] = connection


def enable_empty_replay_by_default(owner: object) -> None:
    """Enables empty replay by default on `owner`'s underlying client connection."""
    _connections[owner].enable_empty_replay_by_default()

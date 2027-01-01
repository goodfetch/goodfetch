"""A trial-scoped robots policy for the Proving ground's wildcard-agent rules."""

from __future__ import annotations

import asyncio
from typing import TYPE_CHECKING
from urllib.parse import urlsplit

import runtime as rt

if TYPE_CHECKING:
    from collections.abc import Awaitable, Callable


class OriginRobots:
    """Share one in-flight request, its parsed rules or its failure per origin."""

    def __init__(
        self,
        fetch: Callable[[str], Awaitable[tuple[int, str]]],
    ) -> None:
        """Bind the trial's own transport instead of opening a separate client."""
        self._fetch = fetch
        self._loads: dict[str, asyncio.Task[list[str]]] = {}

    async def _load(self, origin: str) -> list[str]:
        url = f"{origin}/robots.txt"
        status, body = await self._fetch(url)
        if 400 <= status < 500 and status != 429:
            return []
        if not 200 <= status < 300:
            msg = f"{url} returned HTTP {status}"
            raise RuntimeError(msg)
        return rt.parse_disallow_rules(body)

    async def allows(self, url: str) -> bool:
        """Check inside a crawler worker so rules consume the same request slots."""
        parsed = urlsplit(url)
        origin = f"{parsed.scheme}://{parsed.netloc}"
        if origin not in self._loads:
            self._loads[origin] = asyncio.create_task(self._load(origin))
        rules = await self._loads[origin]
        return not rt.is_disallowed(parsed.path or "/", rules)

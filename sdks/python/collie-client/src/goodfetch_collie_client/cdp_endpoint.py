"""Scoped WebSocket CDP endpoint for a Lent page (`page.lend()`, ADRs 0067, 0078, 0089).

Presents a browser holding only the lent page's Session, checked by `Host`,
`Origin` and a per-attach header token (never in `url`). `AsyncCDPEndpoint`
is the async API's (`async with`), `CDPEndpoint` its sync twin (`with`).
`__repr__` omits `headers` so the attach token never leaks.
TypeScript's `cdp-endpoint.ts` is its twin.
"""

from __future__ import annotations

from typing import TYPE_CHECKING, final

from goodfetch_collie_client.generated.operations import (
    DEPRECATED_OPERATIONS,
    EXPERIMENTAL_OPERATIONS,
)
from goodfetch_collie_client.markers import warn_entry

if TYPE_CHECKING:
    from typing import Self

    from goodfetch_collie_client.generated import models
    from goodfetch_collie_client.handle import AsyncHandleHost, HandleHost

__all__ = ["AsyncCDPEndpoint", "CDPEndpoint"]

_CLOSE = "cdp_endpoint.close"


class _CDPEndpointHead:
    """Shared read-only address and headers of a lent CDP endpoint."""

    def __init__(self, opened: models.CdpEndpointOpened) -> None:
        self._url = opened.url
        self._headers = dict(opened.headers)

    @property
    def url(self) -> str:
        """WebSocket CDP address for the library (never carries the attach token)."""
        return self._url

    @property
    def headers(self) -> dict[str, str]:
        """HTTP headers carrying the per-attach token for the WebSocket handshake."""
        return dict(self._headers)

    def __repr__(self) -> str:
        """Omits `headers` so the attach token never leaks into logs (ADR 0067)."""
        return f"<{type(self).__name__} url={self._url!r}>"


@final
class AsyncCDPEndpoint(_CDPEndpointHead):
    """Scoped WebSocket CDP endpoint opened by `page.lend()` in async API (ADR 0089).

    Experimental: outside semver until it is promoted (ADR 0030).
    """

    def __init__(
        self,
        host: AsyncHandleHost[models.CdpEndpointId],
        opened: models.CdpEndpointOpened,
    ) -> None:
        """Takes its endpoint host and opened answer; a program never builds one."""
        super().__init__(opened)
        self._host = host

    async def close(self) -> None:
        """Closes the lent page's CDP endpoint (ADR 0089).

        Ends a Lent page's attach, revokes its token, closes pages the library
        created, re-applies the Session's state, and returns the Session to
        `Open`; closing an already-closed endpoint succeeds (ADR 0089).

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_entry(_CLOSE, EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
        from goodfetch_collie_client.generated import models

        await self._host.close(
            _CLOSE, models.CdpEndpointCloseParams(cdp_endpoint_id=self._host.id)
        )

    async def __aenter__(self) -> Self:
        """Holds the lent endpoint for an `async with` block, which closes it."""
        return self

    async def __aexit__(self, *_: object) -> None:
        """Closes the lent endpoint."""
        await self.close()


@final
class CDPEndpoint(_CDPEndpointHead):
    """Scoped WebSocket CDP endpoint opened by `page.lend()` in sync API (ADR 0089).

    Experimental: outside semver until it is promoted (ADR 0030).
    """

    def __init__(
        self,
        host: HandleHost[models.CdpEndpointId],
        opened: models.CdpEndpointOpened,
    ) -> None:
        """Takes its endpoint host and opened answer; a program never builds one."""
        super().__init__(opened)
        self._host = host

    def close(self) -> None:
        """Closes the lent page's CDP endpoint (ADR 0089).

        Ends a Lent page's attach, revokes its token, closes pages the library
        created, re-applies the Session's state, and returns the Session to
        `Open`; closing an already-closed endpoint succeeds (ADR 0089).

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_entry(_CLOSE, EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
        from goodfetch_collie_client.generated import models

        self._host.close(
            _CLOSE, models.CdpEndpointCloseParams(cdp_endpoint_id=self._host.id)
        )

    def __enter__(self) -> Self:
        """Holds the lent endpoint for a `with` block, which closes it."""
        return self

    def __exit__(self, *_: object) -> None:
        """Closes the lent endpoint."""
        self.close()

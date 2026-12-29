"""Unit tests for `AsyncCDPEndpoint` and `CDPEndpoint` (ADRs 0067, 0089; #1323)."""

from __future__ import annotations

from typing import TYPE_CHECKING, cast

import pytest
from goodfetch_collie import (
    AsyncCDPEndpoint,
    AttachEndedDetails,
    AttachEndReason,
    CDPEndpoint,
    CdpEndpointId,
    SessionReservedDetails,
)
from goodfetch_collie_client.generated import models
from goodfetch_foxhound import (
    AsyncCDPEndpoint as FoxhoundAsyncCDPEndpoint,
)
from goodfetch_foxhound import (
    CDPEndpoint as FoxhoundCDPEndpoint,
)

if TYPE_CHECKING:
    from collections.abc import Mapping

    from goodfetch_collie_client.handle import AsyncHandleHost, HandleHost
    from pydantic import BaseModel

CANARY_TOKEN = "lend-token-canary-8e4c2a1b9d7f"
LEND_URL = "ws://127.0.0.1:49152/devtools/browser/page-1.lend-1"


class _FakeAsyncHost:
    def __init__(self, endpoint_id: models.CdpEndpointId) -> None:
        self.id = endpoint_id
        self.closed = False
        self.closes: list[tuple[str, BaseModel]] = []

    async def close(self, operation: str, params: BaseModel) -> None:
        if self.closed:
            return
        self.closed = True
        self.closes.append((operation, params))


class _FakeSyncHost:
    def __init__(self, endpoint_id: models.CdpEndpointId) -> None:
        self.id = endpoint_id
        self.closed = False
        self.closes: list[tuple[str, BaseModel]] = []

    def close(self, operation: str, params: BaseModel) -> None:
        if self.closed:
            return
        self.closed = True
        self.closes.append((operation, params))


def _opened(headers: Mapping[str, str] | None = None) -> models.CdpEndpointOpened:
    return models.CdpEndpointOpened(
        cdp_endpoint_id=models.CdpEndpointId("page-1.lend-1"),
        url=LEND_URL,
        headers=dict(headers or {"Authorization": f"Bearer {CANARY_TOKEN}"}),
    )


@pytest.mark.anyio
@pytest.mark.covers("story:11-141", "story:11-142", "story:11-146")
async def test_async_cdp_endpoint_properties_redaction_and_async_with() -> None:
    """AsyncCDPEndpoint exposes properties, redacts repr, and closes idempotently."""
    opened = _opened()
    host = _FakeAsyncHost(opened.cdp_endpoint_id)
    endpoint = AsyncCDPEndpoint(
        cast("AsyncHandleHost[models.CdpEndpointId]", host), opened
    )

    assert endpoint.url == LEND_URL
    assert CANARY_TOKEN not in endpoint.url
    headers = endpoint.headers
    assert headers == {"Authorization": f"Bearer {CANARY_TOKEN}"}
    headers["Authorization"] = "mutated"
    assert endpoint.headers["Authorization"] == f"Bearer {CANARY_TOKEN}"

    rendered = repr(endpoint)
    assert LEND_URL in rendered
    assert CANARY_TOKEN not in rendered

    async with endpoint as entered:
        assert entered is endpoint
        assert host.closes == []

    assert len(host.closes) == 1
    op, params = host.closes[0]
    assert op == "cdp_endpoint.close"
    assert isinstance(params, models.CdpEndpointCloseParams)
    assert params.cdp_endpoint_id == opened.cdp_endpoint_id

    await endpoint.close()
    assert len(host.closes) == 1


@pytest.mark.covers("story:11-141", "story:11-142", "story:11-146")
def test_sync_cdp_endpoint_properties_redaction_and_with() -> None:
    """CDPEndpoint exposes properties, redacts repr, and closes idempotently."""
    opened = _opened()
    host = _FakeSyncHost(opened.cdp_endpoint_id)
    endpoint = CDPEndpoint(cast("HandleHost[models.CdpEndpointId]", host), opened)

    assert endpoint.url == LEND_URL
    assert CANARY_TOKEN not in endpoint.url
    headers = endpoint.headers
    assert headers == {"Authorization": f"Bearer {CANARY_TOKEN}"}
    headers["Authorization"] = "mutated"
    assert endpoint.headers["Authorization"] == f"Bearer {CANARY_TOKEN}"

    rendered = repr(endpoint)
    assert LEND_URL in rendered
    assert CANARY_TOKEN not in rendered

    with endpoint as entered:
        assert entered is endpoint
        assert host.closes == []

    assert len(host.closes) == 1
    op, params = host.closes[0]
    assert op == "cdp_endpoint.close"
    assert isinstance(params, models.CdpEndpointCloseParams)
    assert params.cdp_endpoint_id == opened.cdp_endpoint_id

    endpoint.close()
    assert len(host.closes) == 1


def test_cdp_endpoint_and_lending_types_are_reexported_by_both_products() -> None:
    """Collie and Foxhound re-export both CDP endpoints and lending detail types."""
    assert FoxhoundAsyncCDPEndpoint is AsyncCDPEndpoint
    assert FoxhoundCDPEndpoint is CDPEndpoint
    assert CdpEndpointId is models.CdpEndpointId
    assert AttachEndedDetails is models.AttachEndedDetails
    assert SessionReservedDetails is models.SessionReservedDetails
    assert AttachEndReason is not None

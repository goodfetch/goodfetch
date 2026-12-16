"""Discovery map (`crawl.map`, spec #4753, #4822) unit tests for Foxhound."""

from __future__ import annotations

import json
from datetime import timedelta
from typing import TYPE_CHECKING

import anyio
import pytest
from anyio.abc import ByteStream
from goodfetch_collie_client.generated.errors import SettingInvalidError
from goodfetch_foxhound import (
    CrawlMapResult,
    MapLimits,
    MapPriority,
    MapPriorityRule,
    MapSources,
)
from goodfetch_foxhound.testing import async_connect_over, connect_over

if TYPE_CHECKING:
    from collections.abc import Callable


class _MapFakeEngine(ByteStream):
    """In-memory fake engine answering `hello`, `crawl.map`, and `bye`."""

    def __init__(
        self,
        on_map: Callable[[dict[str, object]], dict[str, object]],
    ) -> None:
        self._on_map = on_map
        self._send, self._recv = anyio.create_memory_object_stream[bytes](64)
        self._buf = bytearray()
        self.calls: list[dict[str, object]] = []

    async def _send_json(self, message: dict[str, object]) -> None:
        await self._send.send((json.dumps(message) + "\n").encode("utf-8"))

    async def receive(self, max_bytes: int = 65536) -> bytes:
        del max_bytes
        return await self._recv.receive()

    async def send(self, item: bytes) -> None:
        self._buf.extend(item)
        while b"\n" in self._buf:
            idx = self._buf.index(b"\n")
            raw = bytes(self._buf[:idx])
            del self._buf[: idx + 1]
            if not raw.strip():
                continue
            message = json.loads(raw.decode("utf-8"))
            method = message.get("method")
            req_id = message.get("id")
            if method == "hello":
                await self._send_json(
                    {
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": {
                            "protocol_version": "0.1",
                            "product": "foxhound",
                            "product_version": "0.0.0",
                            "engine_instance": "01J0000000000000000000000",
                            "resolved_settings": [],
                        },
                    }
                )
            elif method == "crawl.map":
                params = message.get("params", {})
                self.calls.append(params)
                reply = self._on_map(params)
                await self._send_json({"jsonrpc": "2.0", "id": req_id, **reply})
            elif method == "bye":
                await self._send_json({"jsonrpc": "2.0", "id": req_id, "result": {}})
                await self._send.aclose()

    async def send_eof(self) -> None:
        await self._send.aclose()

    async def aclose(self) -> None:
        await self._send.aclose()
        await self._recv.aclose()


def _sample_result() -> dict[str, object]:
    return {
        "result": {
            "status": "complete",
            "seed_url": "https://example.test/",
            "final_seed_url": "https://example.test/",
            "candidates": [
                {
                    "url": "https://example.test/docs/intro",
                    "canonical_url": "https://example.test/docs/intro",
                    "decision": "eligible",
                    "sources": [
                        {
                            "kind": "sitemap",
                            "source_url": "https://example.test/sitemap.xml",
                            "document_order": 0,
                        }
                    ],
                    "order": 0,
                    "priority_score": 10,
                }
            ],
            "sources_read": [
                {
                    "kind": "sitemap",
                    "url": "https://example.test/sitemap.xml",
                    "depth": 0,
                    "outcome": "read",
                    "candidates_found": 1,
                    "bytes_read": 128,
                }
            ],
            "omissions": [],
            "limits_applied": {
                "max_sitemap_depth": 2,
                "max_sitemap_requests": 10,
                "max_sitemap_bytes": 1048576,
                "max_candidates": 50,
            },
            "next": "m1:1",
        }
    }


def test_async_map_frames_options_and_decodes_result() -> None:
    """Frames map options on the wire and decodes CrawlMapResult."""

    async def run() -> None:
        engine = _MapFakeEngine(lambda _params: _sample_result())
        async with async_connect_over(engine) as foxhound:
            result = await foxhound.map(
                "https://example.test/",
                sources=MapSources.sitemaps_only,
                map_limits=MapLimits(
                    max_sitemap_depth=2,
                    max_sitemap_requests=10,
                    max_sitemap_bytes=1048576,
                    max_candidates=50,
                ),
                priority=MapPriority(
                    rules=[MapPriorityRule(pattern="*/docs/*", priority=10)]
                ),
                after="m1:0",
                limit=1,
                max_bytes=4096,
                timeout=timedelta(seconds=5),
            )
            assert isinstance(result, CrawlMapResult)
            assert result.status == "complete"
            assert len(result.candidates) == 1
            assert result.candidates[0].priority_score == 10
            assert result.next == "m1:1"
            assert len(engine.calls) == 1
            sent = engine.calls[0]
            assert sent["url"] == "https://example.test/"
            assert sent["sources"] == "sitemaps_only"
            assert sent["after"] == "m1:0"
            assert sent["limit"] == 1
            assert sent["max_bytes"] == 4096
            assert sent["timeout"] == 5000

    anyio.run(run)


def test_sync_map_and_zero_timeout_refusal() -> None:
    """Runs sync map and refuses zero timeout client-side."""
    engine = _MapFakeEngine(lambda _params: _sample_result())
    with connect_over(engine) as foxhound:
        result = foxhound.map("https://example.test/")
        assert result.status == "complete"
        assert len(engine.calls) == 1

        with pytest.raises(SettingInvalidError):
            foxhound.map("https://example.test/", timeout=timedelta(0))
        assert len(engine.calls) == 1

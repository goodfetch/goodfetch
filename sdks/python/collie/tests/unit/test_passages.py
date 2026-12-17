"""Passage citations, selection, refusal, and cancellation tests (#4864, #4866)."""

from __future__ import annotations

import json
from typing import TYPE_CHECKING

import anyio
import goodfetch_collie
import pytest
from anyio.abc import ByteStream
from goodfetch_collie import PassageInvalidError
from goodfetch_collie.testing import async_connect_over
from goodfetch_collie_client.generated.models import (
    Asked,
    FormatsRequest,
    MarkdownContent,
    MarkdownFormat,
    MarkdownOptions,
    PassageRankMode,
    PassageRef,
    PassageSelection,
    RangeUnit,
    TokenCountMode,
)

if TYPE_CHECKING:
    from collections.abc import Callable

SAMPLE_DIGEST = "a" * 64
SAMPLE_EXTRACTION = "dom_smoothie@0.18|main|retry|rules:1|clean:none"


class _PassagesFakeEngine(ByteStream):
    """In-memory fake engine answering hello, run/session/page, and page.formats."""

    def __init__(
        self,
        on_formats: Callable[[dict[str, object]], dict[str, object] | None],
    ) -> None:
        self._on_formats = on_formats
        self._send, self._recv = anyio.create_memory_object_stream[bytes](64)
        self._buf = bytearray()
        self.calls: list[dict[str, object]] = []
        self.cancels: list[dict[str, object]] = []
        self.formats_seen = anyio.Event()
        self.cancel_seen = anyio.Event()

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
                            "product": "collie",
                            "product_version": "0.0.0",
                            "engine_instance": "01J0000000000000000000000",
                            "resolved_settings": [],
                        },
                    }
                )
            elif method == "run.start":
                await self._send_json(
                    {
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": {
                            "run_id": "run-1",
                            "started_as": "new",
                            "lifecycle": "running",
                        },
                    }
                )
            elif method == "run.new_session":
                await self._send_json(
                    {"jsonrpc": "2.0", "id": req_id, "result": {"session_id": "sess-1"}}
                )
            elif method == "session.new_page":
                await self._send_json(
                    {"jsonrpc": "2.0", "id": req_id, "result": {"page_id": "page-1"}}
                )
            elif method == "page.formats":
                params = message.get("params", {})
                self.calls.append(params)
                self.formats_seen.set()
                reply = self._on_formats(params)
                if reply is not None:
                    await self._send_json({"jsonrpc": "2.0", "id": req_id, **reply})
            elif method == "$/cancel":
                self.cancels.append(message.get("params", {}))
                self.cancel_seen.set()
            elif method == "run.abort":
                await self._send_json({"jsonrpc": "2.0", "id": req_id, "result": {}})
            elif method == "bye":
                await self._send_json({"jsonrpc": "2.0", "id": req_id, "result": {}})
                await self._send.aclose()

    async def send_eof(self) -> None:
        await self._send.aclose()

    async def aclose(self) -> None:
        await self._send.aclose()
        await self._recv.aclose()


@pytest.mark.anyio
async def test_page_formats_passages_resolve_and_selection_round_trip() -> None:
    """`page.formats` frames passages/resolve/selection and decodes the result."""
    fake = _PassagesFakeEngine(
        lambda _params: {
            "result": {
                "url": "https://kites.test/article",
                "base_url": "https://kites.test/article",
                "main_content": "found",
                "markdown": "# Notes\n\nCafé resonance. [A][1]\n\n[1]: https://kites.test/a\n",
                "passages": {
                    "source_sha256": SAMPLE_DIGEST,
                    "extraction": {
                        "id": SAMPLE_EXTRACTION,
                        "extractor": "dom_smoothie",
                        "extractor_version": "0.18",
                        "content": "main",
                        "readability": "retry",
                        "rules_version": "1",
                        "main_content_source": "extractor",
                    },
                    "passages": [
                        {
                            "citation": {
                                "source_sha256": SAMPLE_DIGEST,
                                "extraction": SAMPLE_EXTRACTION,
                                "start": 10,
                                "end": 25,
                                "unit": "utf8_bytes",
                                "page": 2,
                                "excerpt": "Café resonance.",
                            },
                            "kind": "paragraph",
                            "heading_path": ["Notes"],
                            "page": 2,
                            "excerpt": "Café resonance.",
                            "score": 9100,
                        }
                    ],
                    "unavailable_ranges": [],
                    "chunks": [
                        {
                            "text": "# Notes\n\nCafé resonance.",
                            "citations": [
                                {
                                    "source_sha256": SAMPLE_DIGEST,
                                    "extraction": SAMPLE_EXTRACTION,
                                    "start": 10,
                                    "end": 25,
                                    "unit": "utf8_bytes",
                                    "page": 2,
                                    "excerpt": "Café resonance.",
                                }
                            ],
                            "token_count": {
                                "tokens": 8,
                                "mode": "exact",
                                "counter": "o200k_base",
                            },
                        }
                    ],
                    "budget": {
                        "max_tokens": 64,
                        "used": {
                            "tokens": 8,
                            "mode": "exact",
                            "counter": "o200k_base",
                        },
                        "truncated": False,
                        "omitted_passages": 0,
                        "oversized_units": [],
                    },
                },
                "resolved": {
                    "source_sha256": SAMPLE_DIGEST,
                    "extraction": {
                        "id": SAMPLE_EXTRACTION,
                        "extractor": "dom_smoothie",
                        "extractor_version": "0.18",
                        "content": "main",
                        "readability": "retry",
                        "rules_version": "1",
                        "main_content_source": "extractor",
                    },
                    "heading_path": ["Notes"],
                    "page": 2,
                    "unit": "utf8_bytes",
                    "start": 10,
                    "end": 25,
                    "excerpt": "Café resonance.",
                },
            }
        }
    )

    ref = PassageRef(
        source_sha256=SAMPLE_DIGEST,
        extraction=SAMPLE_EXTRACTION,
        start=10,
        end=25,
        unit=RangeUnit.utf8_bytes,
        page=2,
        excerpt="Café resonance.",
    )
    sel = PassageSelection(
        query="café",
        rank=PassageRankMode.similarity,
        max_tokens=64,
        token_count=TokenCountMode.exact,
        numbered_links=True,
    )
    async with async_connect_over(fake) as collie:
        run = await collie.start()
        session = await run.new_session()
        page = await session.new_page()
        result = await page.formats(
            FormatsRequest(
                markdown=MarkdownFormat(
                    MarkdownOptions(
                        content=MarkdownContent.main,
                        numbered_links=True,
                    )
                ),
                passages=Asked(True),
            ),
            resolve=ref,
            selection=sel,
        )

    assert len(fake.calls) == 1
    assert fake.calls[0]["formats"] == {
        "markdown": {"content": "main", "numbered_links": True},
        "passages": True,
    }
    assert fake.calls[0]["resolve"] == {
        "source_sha256": SAMPLE_DIGEST,
        "extraction": SAMPLE_EXTRACTION,
        "start": 10,
        "end": 25,
        "unit": "utf8_bytes",
        "page": 2,
        "excerpt": "Café resonance.",
    }
    assert fake.calls[0]["selection"] == {
        "query": "café",
        "rank": "similarity",
        "max_tokens": 64,
        "token_count": "exact",
        "numbered_links": True,
    }
    assert result.passages is not None
    assert result.passages.source_sha256 == SAMPLE_DIGEST
    assert result.passages.budget is not None
    assert result.passages.budget.max_tokens == 64
    assert result.resolved is not None
    assert result.resolved.excerpt == "Café resonance."


@pytest.mark.anyio
async def test_page_formats_maps_passage_invalid_and_re_exports_error() -> None:
    """`passage_invalid` maps to `PassageInvalidError` in `goodfetch_collie`."""
    assert "PassageInvalidError" in goodfetch_collie.__all__

    fake = _PassagesFakeEngine(
        lambda _params: {
            "error": {
                "code": -32001,
                "message": "source digest changed",
                "data": {
                    "code": "passage_invalid",
                    "retryable": False,
                    "reason": "source_changed",
                    "message": "source digest changed",
                },
            }
        }
    )
    ref = PassageRef(
        source_sha256=SAMPLE_DIGEST,
        extraction=SAMPLE_EXTRACTION,
        start=0,
        end=5,
        unit=RangeUnit.utf8_bytes,
    )
    async with async_connect_over(fake) as collie:
        run = await collie.start()
        session = await run.new_session()
        page = await session.new_page()
        with pytest.raises(PassageInvalidError) as exc_info:
            await page.formats(FormatsRequest(), resolve=ref)

    assert exc_info.value.code == "passage_invalid"
    assert exc_info.value.retryable is False


@pytest.mark.anyio
async def test_page_formats_cancellation_sends_rpc_cancel() -> None:
    """Cancelling an in-flight `page.formats` sends `$/cancel` to the engine."""
    fake = _PassagesFakeEngine(lambda _params: None)
    async with async_connect_over(fake) as collie:
        run = await collie.start()
        session = await run.new_session()
        page = await session.new_page()

        with anyio.CancelScope() as scope:

            async def trigger_cancel() -> None:
                await fake.formats_seen.wait()
                scope.cancel()

            async with anyio.create_task_group() as tg:
                tg.start_soon(trigger_cancel)
                await page.formats(
                    FormatsRequest(passages=Asked(True)),
                    selection=PassageSelection(max_tokens=32),
                )

        assert scope.cancelled_caught
        with anyio.fail_after(2):
            await fake.cancel_seen.wait()
        assert len(fake.cancels) == 1

"""Counted protocol scenarios for the Foxhound Python SDK (ADR 0071; issue 1531).

Snapshots of requests sent, answers and events received, and their UTF-8 byte
lengths after the shared redactions (`snapshot-filters.json`) on the Scripted
engine in the Quick suite. Declares no story of its own (ADR 0072).
"""

from __future__ import annotations

import json
from typing import TYPE_CHECKING, cast

import anyio
import pytest
from anyio.abc import ByteStream
from goodfetch_collie_client.generated.models import PageField
from goodfetch_foxhound import (
    AsyncBeforeRequestContext,
    AsyncCrawl,
    AsyncCrawlContext,
    RequestChange,
    seed,
)
from goodfetch_foxhound.generated.models import CrawlRequestOutcome1
from goodfetch_foxhound.testing import async_connect_over
from goodfetch_test_support import (
    Finished,
    PlayedMessage,
    play_script,
    protocol_counts,
)
from goodfetch_test_support.play_script import CORPUS as ENGINE_SCRIPT_CORPUS
from inline_snapshot import snapshot

if TYPE_CHECKING:
    from collections.abc import AsyncIterator
    from pathlib import Path

    from goodfetch_collie_client.generated.models import PageRead
    from goodfetch_collie_client.json_values import JSONObject
    from goodfetch_foxhound import Dataset, Label
    from goodfetch_foxhound.generated.models import DatasetRecord, RequestSeed
    from goodfetch_test_support import PlayedScript

WAIT_POLLS = 10_000
"""How many times, a millisecond apart, a test checks the Client's answers."""


def _field(field: object) -> PageField:
    return PageField.model_validate(field)


def _css(selector: str, attribute: str | None = None) -> PageField:
    field: dict[str, object] = {"locator": {"kind": "css", "selector": selector}}
    if attribute is not None:
        field["attribute"] = attribute
    return _field(field)


LISTING_FIELDS = {
    "products": _field(
        {
            "list": {
                "locator": {"kind": "css", "selector": "li.product a"},
                "attribute": "href",
            }
        }
    )
}
PRODUCT_FIELDS = {
    "id": _css("span.id"),
    "name": _css("h1.name"),
    "price": _css("span.price", attribute="data-price"),
}


def _text(read: PageRead, field: str) -> str:
    value = read.values[field]
    assert isinstance(value, str)
    return value


def _build_two_page_types_crawl() -> tuple[
    AsyncCrawl, Label[None], Dataset[JSONObject]
]:
    """Golden scenario 05: two-page-type crawl into a keyed Dataset."""
    crawl = AsyncCrawl()
    listing = crawl.label("listing")
    product = crawl.label("product")
    products = crawl.dataset("products", key=["id"])

    @crawl.handle(listing)
    async def _read_listing(context: AsyncCrawlContext[None]) -> None:
        read = await context.page.read(LISTING_FIELDS)
        for href in cast("list[str]", read.values["products"]):
            await context.enqueue(href, product)

    @crawl.handle(product)
    async def _read_product(context: AsyncCrawlContext[None]) -> None:
        read = await context.page.read(PRODUCT_FIELDS)
        record: JSONObject = {field: _text(read, field) for field in PRODUCT_FIELDS}
        await context.push(products, record)

    del _read_listing, _read_product
    return crawl, listing, products


async def _wait_replies(played: PlayedScript, count: int) -> None:
    for _ in range(WAIT_POLLS):
        if protocol_counts(played.messages)["replies"] >= count:
            return
        await anyio.sleep(0.001)
    msg = f"timed out waiting for {count} handler replies"
    raise TimeoutError(msg)


class _AddSeedsScriptedStream(ByteStream):
    """Minimal Scripted engine for the 100-seed `add_seeds` counted scenario."""

    def __init__(self) -> None:
        self._send, self._recv = anyio.create_memory_object_stream[bytes](64)
        self._buffer = ""
        self._total_added = 0
        self.messages: list[PlayedMessage] = []

    async def _emit(self, message: dict[str, object]) -> None:
        self.messages.append(PlayedMessage(from_="engine", message=message))
        await self._send.send(
            (json.dumps(message, separators=(",", ":")) + "\n").encode("utf-8")
        )

    async def receive(self, max_bytes: int = 65536) -> bytes:
        del max_bytes
        return await self._recv.receive()

    async def send(self, item: bytes) -> None:
        self._buffer += item.decode("utf-8")
        while "\n" in self._buffer:
            line, self._buffer = self._buffer.split("\n", 1)
            if not line.strip():
                continue
            await self._handle_line(line)

    async def _handle_line(self, line: str) -> None:
        parsed = cast("dict[str, object]", json.loads(line))
        self.messages.append(PlayedMessage(from_="client", message=parsed))
        method = parsed.get("method")
        msg_id = parsed.get("id")
        if method == "hello":
            await self._emit(
                {
                    "jsonrpc": "2.0",
                    "id": msg_id,
                    "result": {
                        "protocol_version": "0.1",
                        "product": "foxhound",
                        "product_version": "0.0.0",
                        "engine_instance": "0123456789abcdef",
                    },
                }
            )
            return
        if method == "crawl.start":
            await self._emit(
                {
                    "jsonrpc": "2.0",
                    "id": msg_id,
                    "result": {
                        "run_id": "01ke6p4ym0j8x3v5wq2rtbn7hc",
                        "lifecycle": "running",
                        "started_as": "new",
                        "needs": "foxhound",
                        "seeds": [
                            {
                                "kind": "added",
                                "id": "r-0",
                                "url": "https://shop.test/0",
                            }
                        ],
                    },
                }
            )
            return
        if method == "run.add_seeds" and isinstance(msg_id, int):
            self._total_added = 0
            await self._emit(
                {
                    "jsonrpc": "2.0",
                    "method": "$/credit",
                    "params": {"id": msg_id, "credits": 256},
                }
            )
            return
        if method == "$/seeds":
            raw_params = cast("dict[str, object]", parsed.get("params") or {})
            param_id = raw_params.get("id")
            raw_seeds = raw_params.get("seeds")
            if isinstance(param_id, int) and isinstance(raw_seeds, list):
                seeds_list = cast("list[dict[str, object]]", raw_seeds)
                if seeds_list:
                    answers: list[dict[str, object]] = []
                    for entry in seeds_list:
                        self._total_added += 1
                        url = entry.get("url")
                        answers.append(
                            {
                                "kind": "added",
                                "id": f"r-{self._total_added}",
                                "url": url if isinstance(url, str) else "",
                            }
                        )
                    await self._emit(
                        {
                            "jsonrpc": "2.0",
                            "method": "$/enqueued",
                            "params": {"id": param_id, "answers": answers},
                        }
                    )
                    await self._emit(
                        {
                            "jsonrpc": "2.0",
                            "method": "$/credit",
                            "params": {"id": param_id, "credits": len(seeds_list)},
                        }
                    )
                if raw_params.get("end") is True:
                    await self._emit(
                        {
                            "jsonrpc": "2.0",
                            "id": param_id,
                            "result": {"added": self._total_added, "not_added": 0},
                        }
                    )
            return
        if method == "run.abort":
            await self._emit(
                {
                    "jsonrpc": "2.0",
                    "id": msg_id,
                    "result": {
                        "run_id": "01ke6p4ym0j8x3v5wq2rtbn7hc",
                        "lifecycle": "stopped",
                        "stop_reason": {"kind": "abort", "by": "client"},
                        "started_at": "2026-01-01T00:00:00Z",
                        "ended_at": "2026-01-01T00:00:00Z",
                        "needs": "foxhound",
                        "completeness": "incomplete",
                    },
                }
            )

    async def send_eof(self) -> None:
        await self._send.aclose()

    async def aclose(self) -> None:
        await self._send.aclose()
        await self._recv.aclose()


@pytest.mark.anyio
async def test_connect_protocol_counts() -> None:
    """Connect and close on the Scripted engine."""
    played = play_script("sdk-python/connect/foxhound-accepted.json")
    foxhound = await async_connect_over(played.transport)
    await foxhound.close()

    assert played.done() == Finished()
    assert protocol_counts(played.messages) == snapshot(
        {
            "requests": ["hello"],
            "answers": 1,
            "events": 0,
            "served": [],
            "replies": 0,
            "bytes": {"sent": 180, "received": 144},
        }
    )


@pytest.mark.anyio
async def test_start_crawl_records_protocol_counts() -> None:
    """Golden scenario 05 crawl, finish(), and records() read."""
    crawl, listing, products = _build_two_page_types_crawl()
    played = play_script("sdk-python/crawl/two-page-types.json")
    foxhound = await async_connect_over(played.transport)
    run = await foxhound.start_crawl(
        crawl, seeds=[seed("https://shop.test/catalog/1", listing)]
    )
    await _wait_replies(played, 2)
    report = await run.finish()
    records: list[DatasetRecord] = []
    async with run.records(products) as read:
        records.extend([record async for record in read])
    await foxhound.close()

    assert report.lifecycle == "finished"
    assert len(records) == 1
    assert played.done() == Finished()
    assert protocol_counts(played.messages) == snapshot(
        {
            "requests": [
                "hello",
                "crawl.start",
                "page.read",
                "crawl_request.enqueue",
                "page.read",
                "crawl_request.push",
                "run.finish",
                "run.records",
                "$/credit",
            ],
            "answers": 8,
            "events": 1,
            "served": ["crawl_request.handle", "crawl_request.handle"],
            "replies": 2,
            "bytes": {"sent": 1550, "received": 1877},
        }
    )


@pytest.mark.anyio
async def test_start_crawl_outcomes_protocol_counts() -> None:
    """Golden scenario 05 crawl, finish(), records() read, and outcomes() open."""
    crawl, listing, products = _build_two_page_types_crawl()
    played = play_script("sdk-python/counted/foxhound-start-crawl-outcomes.json")
    foxhound = await async_connect_over(played.transport)
    run = await foxhound.start_crawl(
        crawl, seeds=[seed("https://shop.test/catalog/1", listing)]
    )
    await _wait_replies(played, 2)
    report = await run.finish()
    records: list[DatasetRecord] = []
    async with run.records(products) as read:
        records.extend([record async for record in read])
    outcomes: list[str] = []
    async with run.outcomes() as outcome_stream:
        async for outcome in outcome_stream:
            assert isinstance(outcome.root, CrawlRequestOutcome1)
            outcomes.append(outcome.root.kind)
    await foxhound.close()

    assert report.lifecycle == "finished"
    assert len(records) == 1
    assert outcomes == ["succeeded", "succeeded"]
    assert played.done() == Finished()
    assert protocol_counts(played.messages) == snapshot(
        {
            "requests": [
                "hello",
                "crawl.start",
                "page.read",
                "crawl_request.enqueue",
                "page.read",
                "crawl_request.push",
                "run.finish",
                "run.records",
                "$/credit",
                "run.outcomes",
            ],
            "answers": 9,
            "events": 1,
            "served": ["crawl_request.handle", "crawl_request.handle"],
            "replies": 2,
            "bytes": {"sent": 1680, "received": 2404},
        }
    )


@pytest.mark.anyio
async def test_retry_failed_protocol_counts() -> None:
    """retry_failed on the Scripted engine."""
    crawl = AsyncCrawl()
    page = crawl.label("page")

    @crawl.handle(page)
    async def _handle(ctx: AsyncCrawlContext[None]) -> None:
        del ctx

    del _handle
    played = play_script("sdk-python/counted/foxhound-retry-failed.json")
    foxhound = await async_connect_over(played.transport)
    run = await foxhound.start_crawl(crawl, seeds=[seed("https://shop.test/0", page)])
    readmitted = await run.retry_failed()
    await foxhound.close()

    assert readmitted == 1
    assert played.done() == Finished()
    assert protocol_counts(played.messages) == snapshot(
        {
            "requests": ["hello", "crawl.start", "run.retry_failed", "run.abort"],
            "answers": 4,
            "events": 0,
            "served": [],
            "replies": 0,
            "bytes": {"sent": 485, "received": 725},
        }
    )


@pytest.mark.anyio
async def test_before_request_hook_protocol_counts() -> None:
    """A request through a before_request Hook on the Scripted engine."""
    crawl = AsyncCrawl()
    page = crawl.label("page")

    @crawl.before_request(labels=[page], name="stamp")
    async def _stamp(ctx: AsyncBeforeRequestContext[None]) -> RequestChange:
        del ctx
        return {"headers": {"X-Hook": "1"}}

    @crawl.handle(page)
    async def _handle(ctx: AsyncCrawlContext[None]) -> None:
        del ctx

    del _stamp, _handle
    played = play_script("sdk-python/counted/foxhound-before-request-hook.json")
    foxhound = await async_connect_over(played.transport)
    run = await foxhound.start_crawl(crawl, seeds=[seed("https://shop.test/1", page)])
    await _wait_replies(played, 2)
    report = await run.finish()
    await foxhound.close()

    assert report.lifecycle == "finished"
    assert played.done() == Finished()
    assert protocol_counts(played.messages) == snapshot(
        {
            "requests": ["hello", "crawl.start", "run.finish"],
            "answers": 3,
            "events": 0,
            "served": ["crawl_hook.handle", "crawl_request.handle"],
            "replies": 2,
            "bytes": {"sent": 555, "received": 1163},
        }
    )


@pytest.mark.anyio
async def test_add_seeds_100_protocol_counts() -> None:
    """add_seeds of 100 seeds streaming under credits on the Scripted engine."""
    crawl = AsyncCrawl()
    page = crawl.label("page")

    @crawl.handle(page)
    async def _handle(ctx: AsyncCrawlContext[None]) -> None:
        del ctx

    del _handle

    async def _seeds_100() -> AsyncIterator[RequestSeed]:
        for index in range(1, 101):
            yield seed(f"https://shop.test/{index}", page)

    stream = _AddSeedsScriptedStream()
    foxhound = await async_connect_over(stream)
    run = await foxhound.start_crawl(crawl, seeds=[seed("https://shop.test/0", page)])
    added: list[str] = []
    async with run.add_seeds(_seeds_100()) as answers:
        added.extend(
            [answer.root.url async for answer in answers if answer.root.kind == "added"]
        )
    await foxhound.close()

    assert len(added) == 100
    assert protocol_counts(stream.messages) == snapshot(
        {
            "requests": [
                "hello",
                "crawl.start",
                "run.add_seeds",
                "$/seeds",
                "$/seeds",
                "run.abort",
            ],
            "answers": 4,
            "events": 5,
            "served": [],
            "replies": 0,
            "bytes": {"sent": 5197, "received": 6726},
        }
    )


@pytest.mark.anyio
async def test_export_save_as_protocol_counts(tmp_path: Path) -> None:
    """Export and save_as on the Scripted engine."""
    crawl = AsyncCrawl()
    page = crawl.label("page")
    items = crawl.dataset("items")

    @crawl.handle(page)
    async def _handle(ctx: AsyncCrawlContext[None]) -> None:
        del ctx

    del _handle
    save_path = (tmp_path / "export-snapshot.jsonl").resolve()
    source = ENGINE_SCRIPT_CORPUS / "sdk-python/counted/foxhound-export-save-as.json"
    rewritten = source.read_text("utf-8").replace(
        json.dumps("/work/out/export-snapshot.jsonl"),
        json.dumps(str(save_path)),
    )
    script_file = tmp_path / "foxhound-export-save-as.json"
    script_file.write_text(rewritten, encoding="utf-8")

    played = play_script(script_file)
    foxhound = await async_connect_over(played.transport)
    run = await foxhound.start_crawl(crawl, seeds=[seed("https://shop.test/0", page)])
    exported = await run.export(items, format="jsonl")
    saved = await exported.save_as(save_path)
    await foxhound.close()

    assert exported.id.root == "exp-1"
    assert saved.size == 12
    assert played.done() == Finished()
    assert protocol_counts(played.messages, folder=save_path) == snapshot(
        {
            "requests": [
                "hello",
                "crawl.start",
                "run.export",
                "export.save_as",
                "$/credit",
                "run.abort",
            ],
            "answers": 5,
            "events": 0,
            "served": [],
            "replies": 0,
            "bytes": {"sent": 695, "received": 1046},
        }
    )

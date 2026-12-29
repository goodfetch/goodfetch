"""Parity tests for sync/async crawl declarations, contexts, and attempt Runs."""

from __future__ import annotations

import json
import re
from datetime import timedelta
from typing import TYPE_CHECKING, cast

import anyio
import pytest
from anyio.abc import ByteStream
from goodfetch_collie_client._relink import Reconnect
from goodfetch_collie_client.connection import ClientConnection, Reached
from goodfetch_collie_client.generated.errors import PatternUnsupportedError
from goodfetch_collie_client.generated.models import Product, UrlMatcher
from goodfetch_foxhound import (
    AfterResponseContext,
    AsyncAfterResponseContext,
    AsyncBeforeRecordCommitContext,
    AsyncBeforeRequestContext,
    AsyncCrawl,
    AsyncCrawlContext,
    AsyncFoxhound,
    AsyncPageHookContext,
    BeforeRecordCommitContext,
    BeforeRequestContext,
    Crawl,
    CrawlContext,
    PageHookContext,
    RequestChange,
    ResponseChange,
    seed,
)
from goodfetch_foxhound.crawl import crawl_hooks, crawl_origin
from goodfetch_foxhound.foxhound import product_package
from goodfetch_foxhound.generated.errors import (
    DatasetGapError,
    LabelUnknownError,
    RecordInvalidError,
)
from goodfetch_foxhound.testing import async_connect_over, connect_over
from pydantic import BaseModel

if TYPE_CHECKING:
    from goodfetch_collie_client.json_values import JSONObject
    from goodfetch_foxhound.crawl import AsyncAttemptRun
    from goodfetch_foxhound.generated.models import MatchedLink


class _PagePayload(BaseModel):
    """Typed Payload for parity tests."""

    rank: int


class _ProductRecord(BaseModel):
    """Typed Record for push-reconciliation tests."""

    id: str
    price: int


# Module-level crawls verify `crawl_origin` preserves caller module and top-level flag.
_MODULE_ASYNC_CRAWL = AsyncCrawl()
_MODULE_SYNC_CRAWL = Crawl()


class _CoreParityEngine(ByteStream):
    """Fake engine exercising enqueue, enqueue_links, push, kept, and seeds."""

    def __init__(self, *, reject_sent_push_index: int | None = None) -> None:
        self._reject_sent_push_index = reject_sent_push_index
        self._tx, self._rx = anyio.create_memory_object_stream[bytes](128)
        self._buf = bytearray()
        self.calls: list[tuple[str, dict[str, object]]] = []
        self.handler_reply: dict[str, object] | None = None
        self._handler_done = False
        self._finish_req_id: object | None = None
        self._stream_seed_count = 0

    async def _emit(self, payload: dict[str, object]) -> None:
        await self._tx.send((json.dumps(payload) + "\n").encode("utf-8"))

    async def receive(self, max_bytes: int = 65536) -> bytes:
        del max_bytes
        return await self._rx.receive()

    async def send(self, item: bytes) -> None:
        self._buf.extend(item)
        while b"\n" in self._buf:
            idx = self._buf.index(b"\n")
            raw = bytes(self._buf[:idx])
            del self._buf[: idx + 1]
            if not raw.strip():
                continue
            frame = cast("dict[str, object]", json.loads(raw.decode("utf-8")))
            await self._dispatch(frame)

    async def _dispatch(self, frame: dict[str, object]) -> None:
        method = frame.get("method")
        req_id = frame.get("id")
        if method is None:
            # Reply to our `crawl_request.handle` request.
            self.handler_reply = frame
            self._handler_done = True
            if self._finish_req_id is not None:
                finish_id = self._finish_req_id
                self._finish_req_id = None
                await self._emit(
                    {
                        "jsonrpc": "2.0",
                        "id": finish_id,
                        "result": {
                            "run_id": "parity-run",
                            "lifecycle": "finished",
                            "started_at": "2026-12-28T00:00:00Z",
                            "ended_at": "2026-12-28T00:00:01Z",
                            "needs": "foxhound",
                            "completeness": "complete",
                        },
                    }
                )
            return
        params = cast("dict[str, object]", frame.get("params") or {})
        if method == "hello":
            await self._emit(
                {
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {
                        "protocol_version": "0.1",
                        "product": "foxhound",
                        "product_version": "0.0.0",
                        "engine_instance": "01J0000000000000000000051",
                        "resolved_settings": [],
                    },
                }
            )
            return
        if method == "bye":
            await self._emit({"jsonrpc": "2.0", "id": req_id, "result": {}})
            await self._tx.aclose()
            return
        if method == "crawl.start":
            self.calls.append((str(method), params))
            await self._emit(
                {
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {
                        "run_id": "parity-run",
                        "started_as": "new",
                        "lifecycle": "running",
                        "needs": "foxhound",
                        "seeds": [],
                    },
                }
            )
            await self._emit(
                {
                    "jsonrpc": "2.0",
                    "id": "srv-1",
                    "method": "crawl_request.handle",
                    "params": {
                        "run_id": "parity-run",
                        "crawl_request": {
                            "id": "req-1",
                            "url": "https://shop.test/start",
                            "label": "item",
                            "method": "GET",
                            "payload": {"rank": 1},
                            "depth": 0,
                        },
                        "attempt": 1,
                        "lease_epoch": 1,
                        "page_id": "page-1",
                        "session": {
                            "id": "session-1",
                            "proxy_tier": "none",
                            "revalidate": False,
                        },
                        "tier": "http",
                        "response": {
                            "request_id": "resp-main",
                            "url": "https://shop.test/start",
                            "status": 200,
                            "status_text": "OK",
                            "headers": {"content-type": "text/html"},
                            "from_service_worker": False,
                        },
                    },
                }
            )
            return
        if method == "run.finish":
            if self._handler_done:
                await self._emit(
                    {
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": {
                            "run_id": "parity-run",
                            "lifecycle": "finished",
                            "started_at": "2026-12-28T00:00:00Z",
                            "ended_at": "2026-12-28T00:00:01Z",
                            "needs": "foxhound",
                            "completeness": "complete",
                        },
                    }
                )
            else:
                self._finish_req_id = req_id
            return
        if method == "run.abort":
            await self._emit(
                {
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {
                        "run_id": "parity-run",
                        "lifecycle": "stopped",
                        "verdict": "stopped",
                    },
                }
            )
            return
        self.calls.append((str(method), params))
        if method == "crawl_request.enqueue":
            await self._emit(
                {
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {
                        "kind": "added",
                        "id": "req-child-1",
                        "url": str(params.get("url", "")),
                    },
                }
            )
            return
        if method == "crawl_request.links":
            await self._emit(
                {
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {
                        "links": [
                            {
                                "href": "https://shop.test/a",
                                "text": "keep",
                                "rel": [],
                            },
                            {
                                "href": "https://shop.test/b",
                                "text": "skip",
                                "rel": [],
                            },
                        ]
                    },
                }
            )
            return
        if method == "crawl_request.enqueue_links":
            await self._emit(
                {
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {
                        "links": [
                            {
                                "kind": "added",
                                "id": "req-link-1",
                                "url": "https://shop.test/a",
                            },
                            {
                                "kind": "skipped_by_payload",
                            },
                        ]
                    },
                }
            )
            return
        if method == "crawl_request.push":
            if self._reject_sent_push_index is not None:
                await self._emit(
                    {
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "error": {
                            "code": -32000,
                            "message": "engine rejected staged record",
                            "data": {
                                "code": "record_invalid",
                                "group": "program",
                                "retryable": False,
                                "dataset": "products",
                                "records": [
                                    {
                                        "position": self._reject_sent_push_index,
                                        "issues": [
                                            {
                                                "path": "/id",
                                                "message": "reserved id",
                                            }
                                        ],
                                    }
                                ],
                            },
                        },
                    }
                )
            else:
                await self._emit(
                    {
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": {
                            "staged": len(cast("list[object]", params["records"]))
                        },
                    }
                )
            return
        if method == "crawl_request.kept_response":
            await self._emit(
                {
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {
                        "request_id": "resp-kept-1",
                        "url": "https://shop.test/api/data",
                        "status": 200,
                        "status_text": "OK",
                        "headers": {"content-type": "application/json"},
                        "from_service_worker": False,
                    },
                }
            )
            return
        if method == "crawl_request.kept_responses":
            await self._emit(
                {
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {
                        "responses": [
                            {
                                "request_id": "resp-kept-1",
                                "url": "https://shop.test/api/data",
                                "status": 200,
                                "status_text": "OK",
                                "headers": {"content-type": "application/json"},
                                "from_service_worker": False,
                            }
                        ]
                    },
                }
            )
            return
        if method == "run.add_seed":
            seed_param = cast("dict[str, object]", params["seed"])
            await self._emit(
                {
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {
                        "kind": "added",
                        "id": "req-seed-1",
                        "url": str(seed_param.get("url", "")),
                    },
                }
            )
            return
        if method == "run.add_seeds":
            await self._emit(
                {
                    "jsonrpc": "2.0",
                    "method": "$/credit",
                    "params": {"id": req_id, "credits": 16},
                }
            )
            return
        if method == "$/seeds":
            stream_id = params["id"]
            seeds_batch = cast("list[dict[str, object]]", params.get("seeds") or [])
            answers: list[dict[str, object]] = []
            for entry in seeds_batch:
                self._stream_seed_count += 1
                answers.append(
                    {
                        "kind": "added",
                        "id": f"req-stream-{self._stream_seed_count}",
                        "url": str(entry.get("url", "")),
                    }
                )
            if answers:
                await self._emit(
                    {
                        "jsonrpc": "2.0",
                        "method": "$/enqueued",
                        "params": {"id": stream_id, "answers": answers},
                    }
                )
            if params.get("end"):
                await self._emit(
                    {
                        "jsonrpc": "2.0",
                        "id": stream_id,
                        "result": {"added": self._stream_seed_count, "not_added": 0},
                    }
                )
            return

    async def send_eof(self) -> None:
        await self._tx.aclose()

    async def aclose(self) -> None:
        await self._tx.aclose()
        await self._rx.aclose()


def _glob(pattern: str) -> UrlMatcher:
    return UrlMatcher.model_validate({"kind": "glob", "pattern": pattern})


@pytest.mark.anyio
async def test_async_and_sync_context_and_attempt_run_parity() -> None:
    """Async and sync contexts/AttemptRun share enqueue, links, push, kept, seeds."""
    async_engine = _CoreParityEngine(reject_sent_push_index=1)
    async_crawl = AsyncCrawl()
    async_item = async_crawl.label("item", payload=_PagePayload)
    async_products = async_crawl.dataset("products", schema=_ProductRecord, key=["id"])
    foreign_crawl = AsyncCrawl()
    foreign_label = foreign_crawl.label("item")
    async_observed: dict[str, object] = {}

    @async_crawl.handle(async_item)
    async def handle_async(ctx: AsyncCrawlContext[_PagePayload]) -> None:
        assert ctx.request.payload == _PagePayload(rank=1)
        assert ctx.run.id == "parity-run"
        enq = await ctx.enqueue(
            "https://shop.test/next",
            async_item,
            _PagePayload(rank=2),
            priority=5,
        )
        async_observed["enqueue_kind"] = enq.model_dump(mode="json")["kind"]

        static_links = await ctx.enqueue_links(
            ctx.page.locator("a.item"),
            async_item,
            _PagePayload(rank=3),
            include=["**/shop.test/**"],
            limit=5,
        )
        async_observed["static_links"] = len(static_links.links)

        async def pick_payload(link: MatchedLink) -> _PagePayload | None:
            return _PagePayload(rank=4) if link.text == "keep" else None

        dynamic_links = await ctx.enqueue_links(
            ctx.page.locator("a.item"),
            async_item,
            pick_payload,
            exclude=["**/skip"],
            priority=2,
        )
        async_observed["dynamic_links"] = len(dynamic_links.links)

        # Mixed client (pos 1, 3) and engine (sent index 1 -> original pos 2) refusal.
        mixed = cast(
            "list[_ProductRecord]",
            [
                _ProductRecord(id="ok-0", price=10),
                {"id": "bad-client-1", "price": "not-an-int"},
                _ProductRecord(id="bad-engine-2", price=20),
                {"id": "bad-client-3", "price": "also-bad"},
            ],
        )
        with pytest.raises(RecordInvalidError) as refused:
            await ctx.push(async_products, mixed)
        assert refused.value.typed_details is not None
        async_observed["refused_positions"] = [
            rec.position for rec in refused.value.typed_details.records
        ]

        # Empty list sends nothing and does not raise.
        await ctx.push(async_products, [])

        kept_one = await ctx.kept_response(
            _glob("**/api/*"), timeout=timedelta(seconds=1)
        )
        kept_all = await ctx.kept_responses(_glob("**/api/*"))
        async_observed["kept"] = (kept_one.url, [r.url for r in kept_all])

        added = await ctx.run.add_seed(
            "https://shop.test/seed-1", async_item, _PagePayload(rank=9)
        )
        async_observed["add_seed"] = added.model_dump(mode="json")["kind"]
        with pytest.raises(LabelUnknownError):
            await ctx.run.add_seed("https://shop.test/bad", foreign_label)

        streamed = [
            item.model_dump(mode="json")["kind"]
            async for item in ctx.run.add_seeds(
                [seed("https://shop.test/s1", async_item, _PagePayload(rank=10))]
            )
        ]
        async_observed["add_seeds"] = streamed

    async with async_connect_over(async_engine) as fh:
        run = await fh.start_crawl(
            async_crawl,
            seeds=[seed("https://shop.test/start", async_item, _PagePayload(rank=1))],
        )
        await run.finish()

    # Sync twin exercises the exact same operations through CrawlContext and AttemptRun.
    sync_engine = _CoreParityEngine(reject_sent_push_index=1)
    sync_crawl = Crawl()
    sync_item = sync_crawl.label("item", payload=_PagePayload)
    sync_products = sync_crawl.dataset("products", schema=_ProductRecord, key=["id"])
    foreign_sync = Crawl()
    foreign_sync_label = foreign_sync.label("item")
    sync_observed: dict[str, object] = {}

    @sync_crawl.handle(sync_item)
    def handle_sync(ctx: CrawlContext[_PagePayload]) -> None:
        assert ctx.request.payload == _PagePayload(rank=1)
        assert ctx.run.id == "parity-run"
        enq = ctx.enqueue(
            "https://shop.test/next",
            sync_item,
            _PagePayload(rank=2),
            priority=5,
        )
        sync_observed["enqueue_kind"] = enq.model_dump(mode="json")["kind"]

        static_links = ctx.enqueue_links(
            ctx.page.locator("a.item"),
            sync_item,
            _PagePayload(rank=3),
            include=["**/shop.test/**"],
            limit=5,
        )
        sync_observed["static_links"] = len(static_links.links)

        def pick_payload(link: MatchedLink) -> _PagePayload | None:
            return _PagePayload(rank=4) if link.text == "keep" else None

        dynamic_links = ctx.enqueue_links(
            ctx.page.locator("a.item"),
            sync_item,
            pick_payload,
            exclude=["**/skip"],
            priority=2,
        )
        sync_observed["dynamic_links"] = len(dynamic_links.links)

        mixed = cast(
            "list[_ProductRecord]",
            [
                _ProductRecord(id="ok-0", price=10),
                {"id": "bad-client-1", "price": "not-an-int"},
                _ProductRecord(id="bad-engine-2", price=20),
                {"id": "bad-client-3", "price": "also-bad"},
            ],
        )
        with pytest.raises(RecordInvalidError) as refused:
            ctx.push(sync_products, mixed)
        assert refused.value.typed_details is not None
        sync_observed["refused_positions"] = [
            rec.position for rec in refused.value.typed_details.records
        ]

        ctx.push(sync_products, [])

        kept_one = ctx.kept_response(_glob("**/api/*"), timeout=timedelta(seconds=1))
        kept_all = ctx.kept_responses(_glob("**/api/*"))
        sync_observed["kept"] = (kept_one.url, [r.url for r in kept_all])

        added = ctx.run.add_seed(
            "https://shop.test/seed-1", sync_item, _PagePayload(rank=9)
        )
        sync_observed["add_seed"] = added.model_dump(mode="json")["kind"]
        with pytest.raises(LabelUnknownError):
            ctx.run.add_seed("https://shop.test/bad", foreign_sync_label)

        streamed = [
            item.model_dump(mode="json")["kind"]
            for item in ctx.run.add_seeds(
                [seed("https://shop.test/s1", sync_item, _PagePayload(rank=10))]
            )
        ]
        sync_observed["add_seeds"] = streamed

    with connect_over(sync_engine) as sync_fh:
        sync_run = sync_fh.start_crawl(
            sync_crawl,
            seeds=[seed("https://shop.test/start", sync_item, _PagePayload(rank=1))],
        )
        sync_run.finish()

    assert async_engine.handler_reply is not None
    assert "error" not in async_engine.handler_reply, async_engine.handler_reply
    assert sync_engine.handler_reply is not None
    assert "error" not in sync_engine.handler_reply, sync_engine.handler_reply
    assert async_observed == sync_observed
    assert async_observed["refused_positions"] == [1, 2, 3]
    assert async_observed["enqueue_kind"] == "added"
    assert async_observed["add_seed"] == "added"
    assert async_observed["add_seeds"] == ["added"]

    # Both sent identical callable-payloads list: [{"rank": 4}, None].
    async_link_enqs = [
        p for m, p in async_engine.calls if m == "crawl_request.enqueue_links"
    ]
    sync_link_enqs = [
        p for m, p in sync_engine.calls if m == "crawl_request.enqueue_links"
    ]
    assert async_link_enqs[1]["payloads"] == [{"rank": 4}, None]
    assert sync_link_enqs[1]["payloads"] == [{"rank": 4}, None]


def test_hook_declarations_and_crawl_origin_parity() -> None:
    """All 6 Hook decorators (bare and parameterized) and crawl_origin match."""
    a = AsyncCrawl()
    a_lbl = a.label("page")
    a_ds = a.dataset("items")

    @a.before_request
    async def a_br(_ctx: AsyncBeforeRequestContext[object]) -> RequestChange | None:
        return None

    @a.before_request(labels=[a_lbl], name="br_scoped")
    async def a_br2(_ctx: AsyncBeforeRequestContext[None]) -> RequestChange | None:
        return None

    @a.after_response
    async def a_ar(_ctx: AsyncAfterResponseContext[object]) -> ResponseChange | None:
        return None

    @a.before_navigation(labels=[a_lbl], name="bn")
    async def a_bn(_ctx: AsyncPageHookContext[None]) -> None:
        return None

    @a.after_navigation(labels=[a_lbl], name="an")
    async def a_an(_ctx: AsyncPageHookContext[None]) -> None:
        return None

    @a.page_ready(labels=[a_lbl], name="pr")
    async def a_pr(_ctx: AsyncPageHookContext[None]) -> None:
        return None

    @a.before_record_commit(datasets=[a_ds], labels=[a_lbl], name="brc")
    async def a_brc(
        _ctx: AsyncBeforeRecordCommitContext[JSONObject],
    ) -> JSONObject | None:
        return None

    s = Crawl()
    s_lbl = s.label("page")
    s_ds = s.dataset("items")

    @s.before_request
    def s_br(_ctx: BeforeRequestContext[object]) -> RequestChange | None:
        return None

    @s.before_request(labels=[s_lbl], name="br_scoped")
    def s_br2(_ctx: BeforeRequestContext[None]) -> RequestChange | None:
        return None

    @s.after_response
    def s_ar(_ctx: AfterResponseContext[object]) -> ResponseChange | None:
        return None

    @s.before_navigation(labels=[s_lbl], name="bn")
    def s_bn(_ctx: PageHookContext[None]) -> None:
        return None

    @s.after_navigation(labels=[s_lbl], name="an")
    def s_an(_ctx: PageHookContext[None]) -> None:
        return None

    @s.page_ready(labels=[s_lbl], name="pr")
    def s_pr(_ctx: PageHookContext[None]) -> None:
        return None

    @s.before_record_commit(datasets=[s_ds], labels=[s_lbl], name="brc")
    def s_brc(_ctx: BeforeRecordCommitContext[JSONObject]) -> JSONObject | None:
        return None

    del a_br, a_br2, a_ar, a_bn, a_an, a_pr, a_brc
    del s_br, s_br2, s_ar, s_bn, s_an, s_pr, s_brc

    assert [h.stage for h in crawl_hooks(a)] == [h.stage for h in crawl_hooks(s)]
    assert [h.labels for h in crawl_hooks(a)] == [h.labels for h in crawl_hooks(s)]
    assert [h.datasets for h in crawl_hooks(a)] == [h.datasets for h in crawl_hooks(s)]

    # Verify crawl_origin captures module scope vs function scope accurately.
    mod_a, file_a, at_mod_a, _ = crawl_origin(_MODULE_ASYNC_CRAWL)
    mod_s, file_s, at_mod_s, _ = crawl_origin(_MODULE_SYNC_CRAWL)
    assert (mod_a, file_a, at_mod_a) == (__name__, __file__, True)
    assert (mod_s, file_s, at_mod_s) == (__name__, __file__, True)
    assert crawl_origin(a)[2] is False
    assert crawl_origin(s)[2] is False


@pytest.mark.anyio
async def test_enqueue_links_validates_patterns_before_reading_links() -> None:
    """Unsupported `include`/`exclude` regexes fail before `crawl_request.links`."""
    bad_pattern = re.compile(r"(a)\1")

    async_engine = _CoreParityEngine()
    async_crawl = AsyncCrawl()
    async_item = async_crawl.label("item", payload=_PagePayload)
    async_payload_calls: list[str] = []

    @async_crawl.handle(async_item)
    async def handle_async(ctx: AsyncCrawlContext[_PagePayload]) -> None:
        async def pick_payload(link: MatchedLink) -> _PagePayload | None:
            async_payload_calls.append(link.href or "")
            return _PagePayload(rank=4)

        with pytest.raises(PatternUnsupportedError):
            await ctx.enqueue_links(
                ctx.page.locator("a.item"),
                async_item,
                pick_payload,
                include=[bad_pattern],
            )
        with pytest.raises(PatternUnsupportedError):
            await ctx.enqueue_links(
                ctx.page.locator("a.item"),
                async_item,
                pick_payload,
                exclude=[bad_pattern],
            )

    async with async_connect_over(async_engine) as fh:
        run = await fh.start_crawl(
            async_crawl,
            seeds=[seed("https://shop.test/start", async_item, _PagePayload(rank=1))],
        )
        await run.finish()

    assert async_engine.handler_reply is not None
    assert "error" not in async_engine.handler_reply, async_engine.handler_reply
    assert [m for m, _ in async_engine.calls if m.startswith("crawl_request.")] == []
    assert async_payload_calls == []

    sync_engine = _CoreParityEngine()
    sync_crawl = Crawl()
    sync_item = sync_crawl.label("item", payload=_PagePayload)
    sync_payload_calls: list[str] = []

    @sync_crawl.handle(sync_item)
    def handle_sync(ctx: CrawlContext[_PagePayload]) -> None:
        def pick_payload(link: MatchedLink) -> _PagePayload | None:
            sync_payload_calls.append(link.href or "")
            return _PagePayload(rank=4)

        with pytest.raises(PatternUnsupportedError):
            ctx.enqueue_links(
                ctx.page.locator("a.item"),
                sync_item,
                pick_payload,
                include=[bad_pattern],
            )
        with pytest.raises(PatternUnsupportedError):
            ctx.enqueue_links(
                ctx.page.locator("a.item"),
                sync_item,
                pick_payload,
                exclude=[bad_pattern],
            )

    with connect_over(sync_engine) as sync_fh:
        sync_run = sync_fh.start_crawl(
            sync_crawl,
            seeds=[seed("https://shop.test/start", sync_item, _PagePayload(rank=1))],
        )
        sync_run.finish()

    assert sync_engine.handler_reply is not None
    assert "error" not in sync_engine.handler_reply, sync_engine.handler_reply
    assert [m for m, _ in sync_engine.calls if m.startswith("crawl_request.")] == []
    assert sync_payload_calls == []


class _CommittedRecordsEngine(_CoreParityEngine):
    """Fake engine scripting `dataset.page` snapshot + `run.records` streaming."""

    def __init__(
        self,
        *,
        through: int = 3,
        gap_unless_fresh: bool = False,
        invalid_second: bool = False,
        hold_after_first: bool = False,
    ) -> None:
        super().__init__()
        self._through = through
        self._gap_unless_fresh = gap_unless_fresh
        self._invalid_second = invalid_second
        self._hold_after_first = hold_after_first
        self._pending_stream: tuple[object, dict[str, object]] | None = None
        self.credits_granted: list[int] = []
        self.cancelled_ids: list[object] = []

    def _record(self, number: int, value: dict[str, object]) -> dict[str, object]:
        return {
            "number": number,
            "value": value,
            "request_id": f"req-{number}",
            "url": f"https://shop.test/item/{number}",
            "committed_at": "2026-12-28T00:00:00Z",
            "provenance": {"request_id": f"req-{number}"},
        }

    async def _dispatch(self, frame: dict[str, object]) -> None:
        method = frame.get("method")
        req_id = frame.get("id")
        params = cast("dict[str, object]", frame.get("params") or {})
        if method == "dataset.page":
            self.calls.append((str(method), params))
            await self._emit(
                {
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {"records": [], "through": self._through},
                }
            )
            return
        if method == "run.records":
            self.calls.append((str(method), params))
            self._pending_stream = (req_id, params)
            return
        if method == "$/credit" and self._pending_stream is not None:
            stream_id, stream_params = self._pending_stream
            if params.get("id") == stream_id:
                self.credits_granted.append(cast("int", params["credits"]))
                self._pending_stream = None
                if self._gap_unless_fresh and not stream_params.get("fresh"):
                    await self._emit(
                        {
                            "jsonrpc": "2.0",
                            "id": stream_id,
                            "error": {
                                "code": -32000,
                                "message": "record expired",
                                "data": {
                                    "code": "dataset_gap",
                                    "group": "state",
                                    "retryable": False,
                                    "dataset": "products",
                                    "after": 1,
                                    "next_retained": 3,
                                },
                            },
                        }
                    )
                    return
                await self._emit(
                    {
                        "jsonrpc": "2.0",
                        "method": "$/record",
                        "params": {
                            "id": stream_id,
                            "record": self._record(1, {"id": "p-1", "price": 10}),
                        },
                    }
                )
                if self._hold_after_first:
                    return
                second_value: dict[str, object] = (
                    {"id": "p-2", "price": "not-an-int"}
                    if self._invalid_second
                    else {"id": "p-3", "price": 30}
                )
                await self._emit(
                    {
                        "jsonrpc": "2.0",
                        "method": "$/record",
                        "params": {
                            "id": stream_id,
                            "record": self._record(
                                2 if self._invalid_second else 3, second_value
                            ),
                        },
                    }
                )
                await self._emit(
                    {"jsonrpc": "2.0", "id": stream_id, "result": {"count": 2}}
                )
                return
        if method == "$/cancel":
            cancel_id = params.get("id")
            self.cancelled_ids.append(cancel_id)
            await self._emit(
                {
                    "jsonrpc": "2.0",
                    "id": cancel_id,
                    "error": {
                        "code": -32000,
                        "message": "cancelled",
                        "data": {
                            "code": "call_cancelled",
                            "group": "caller",
                            "retryable": False,
                        },
                    },
                }
            )
            return
        await super()._dispatch(frame)


@pytest.mark.anyio
async def test_attempt_run_records_streams_committed_with_gap_and_fresh() -> None:
    """Async and sync `ctx.run.records` snap `dataset.page` and stream `run.records`."""
    async_engine = _CommittedRecordsEngine(through=3, gap_unless_fresh=True)
    async_crawl = AsyncCrawl()
    async_item = async_crawl.label("item", payload=_PagePayload)
    async_products = async_crawl.dataset("products", schema=_ProductRecord, key=["id"])
    async_seen: dict[str, object] = {}

    @async_crawl.handle(async_item)
    async def handle_async(ctx: AsyncCrawlContext[_PagePayload]) -> None:
        try:
            async with ctx.run.records(async_products) as stream:
                async_seen["gap_items"] = [rec.number async for rec in stream]
        except DatasetGapError as error:
            async_seen["gap_error"] = error.code
        async with ctx.run.records(async_products, fresh=True) as fresh_stream:
            async_seen["fresh"] = [
                (rec.number, rec.value.id, rec.value.price)
                async for rec in fresh_stream
            ]

    async with async_connect_over(async_engine) as fh:
        run = await fh.start_crawl(
            async_crawl,
            seeds=[seed("https://shop.test/start", async_item, _PagePayload(rank=1))],
        )
        await run.finish()

    assert async_engine.handler_reply is not None
    assert "error" not in async_engine.handler_reply, async_engine.handler_reply
    assert async_seen == {
        "gap_error": "dataset_gap",
        "fresh": [(1, "p-1", 10), (3, "p-3", 30)],
    }
    assert [m for m, _ in async_engine.calls[1:]] == [
        "dataset.page",
        "run.records",
        "dataset.page",
        "run.records",
    ]
    assert async_engine.calls[1][1] == {
        "run_id": "parity-run",
        "dataset": "products",
        "columns": [],
        "limit": 1,
    }
    assert async_engine.calls[2][1] == {
        "run_id": "parity-run",
        "dataset": "products",
        "through": 3,
    }
    assert async_engine.calls[4][1] == {
        "run_id": "parity-run",
        "dataset": "products",
        "fresh": True,
        "through": 3,
    }
    assert len(async_engine.credits_granted) == 2

    sync_engine = _CommittedRecordsEngine(through=3, gap_unless_fresh=True)
    sync_crawl = Crawl()
    sync_item = sync_crawl.label("item", payload=_PagePayload)
    sync_products = sync_crawl.dataset("products", schema=_ProductRecord, key=["id"])
    sync_seen: dict[str, object] = {}

    @sync_crawl.handle(sync_item)
    def handle_sync(ctx: CrawlContext[_PagePayload]) -> None:
        try:
            with ctx.run.records(sync_products) as stream:
                sync_seen["gap_items"] = [rec.number for rec in stream]
        except DatasetGapError as error:
            sync_seen["gap_error"] = error.code
        with ctx.run.records(sync_products, fresh=True) as fresh_stream:
            sync_seen["fresh"] = [
                (rec.number, rec.value.id, rec.value.price) for rec in fresh_stream
            ]

    with connect_over(sync_engine) as sync_fh:
        sync_run = sync_fh.start_crawl(
            sync_crawl,
            seeds=[seed("https://shop.test/start", sync_item, _PagePayload(rank=1))],
        )
        sync_run.finish()

    assert sync_engine.handler_reply is not None
    assert "error" not in sync_engine.handler_reply, sync_engine.handler_reply
    assert sync_seen == {
        "gap_error": "dataset_gap",
        "fresh": [(1, "p-1", 10), (3, "p-3", 30)],
    }
    assert [m for m, _ in sync_engine.calls[1:]] == [
        "dataset.page",
        "run.records",
        "dataset.page",
        "run.records",
    ]
    assert sync_engine.calls[4][1] == {
        "run_id": "parity-run",
        "dataset": "products",
        "fresh": True,
        "through": 3,
    }
    assert len(sync_engine.credits_granted) == 2


@pytest.mark.anyio
async def test_attempt_run_records_delivers_leading_records_before_record_invalid() -> (
    None
):
    """Valid leading Records are yielded before a schema-invalid Record raises."""
    invalid_engine = _CommittedRecordsEngine(through=2, invalid_second=True)
    crawl = AsyncCrawl()
    item = crawl.label("item", payload=_PagePayload)
    products = crawl.dataset("products", schema=_ProductRecord, key=["id"])
    leading: list[tuple[int, str]] = []
    caught: list[int | None] = []

    @crawl.handle(item)
    async def handle_invalid(ctx: AsyncCrawlContext[_PagePayload]) -> None:
        try:
            async with ctx.run.records(products) as stream:
                first = await anext(stream)
                leading.append((first.number, first.value.id))
                await anext(stream)
        except RecordInvalidError as error:
            details = error.typed_details
            caught.append(None if details is None else details.number)

    async with async_connect_over(invalid_engine) as fh:
        run = await fh.start_crawl(
            crawl,
            seeds=[seed("https://shop.test/start", item, _PagePayload(rank=1))],
        )
        await run.finish()

    assert invalid_engine.handler_reply is not None
    assert "error" not in invalid_engine.handler_reply, invalid_engine.handler_reply
    assert leading == [(1, "p-1")]
    assert caught == [2]


@pytest.mark.anyio
async def test_attempt_run_records_early_break_sends_cancel() -> None:
    """Breaking early from `ctx.run.records` immediately sends `$/cancel`."""
    cancel_engine = _CommittedRecordsEngine(through=5, hold_after_first=True)
    crawl = AsyncCrawl()
    item = crawl.label("item", payload=_PagePayload)
    products = crawl.dataset("products", schema=_ProductRecord, key=["id"])
    first_only: list[int] = []

    @crawl.handle(item)
    async def handle_cancel(ctx: AsyncCrawlContext[_PagePayload]) -> None:
        async with ctx.run.records(products) as stream:
            async for rec in stream:
                first_only.append(rec.number)
                break

    async with async_connect_over(cancel_engine) as fh:
        run = await fh.start_crawl(
            crawl,
            seeds=[seed("https://shop.test/start", item, _PagePayload(rank=1))],
        )
        await run.finish()

    assert cancel_engine.handler_reply is not None
    assert "error" not in cancel_engine.handler_reply, cancel_engine.handler_reply
    assert first_only == [1]
    assert len(cancel_engine.cancelled_ids) == 1


class _PlayedLink(ByteStream):
    """Minimal in-memory JSON-RPC transport for `ClientConnection` reconnect tests."""

    def __init__(self) -> None:
        self._to_client_send, self._to_client = anyio.create_memory_object_stream[
            bytes
        ](max_buffer_size=128)
        self._from_client_send, self._from_client = anyio.create_memory_object_stream[
            bytes
        ](max_buffer_size=128)
        self._pending = b""

    async def receive(self, max_bytes: int = 65536) -> bytes:
        del max_bytes
        return await self._to_client.receive()

    async def send(self, item: bytes) -> None:
        await self._from_client_send.send(item)

    async def send_eof(self) -> None:
        await self._from_client_send.aclose()
        await self._to_client_send.aclose()

    async def aclose(self) -> None:
        await self.send_eof()

    async def next(self) -> dict[str, object]:
        while b"\n" not in self._pending:
            self._pending += await self._from_client.receive()
        line, self._pending = self._pending.split(b"\n", 1)
        return cast("dict[str, object]", json.loads(line.decode("utf-8")))

    async def play(self, payload: dict[str, object]) -> None:
        await self._to_client_send.send(
            (json.dumps({"jsonrpc": "2.0", **payload}) + "\n").encode("utf-8")
        )


@pytest.mark.anyio
async def test_attempt_run_records_reconnect_preserves_clamped_through() -> None:
    """Reconnect keeps committed `through` with `fresh` then `after`."""
    first, second, third = _PlayedLink(), _PlayedLink(), _PlayedLink()
    pending_links = [second, third]
    foxhound_pkg = product_package()

    async def reopen() -> ByteStream:
        return pending_links.pop(0)

    async def answer_hello(link: _PlayedLink) -> None:
        hello = await link.next()
        assert hello.get("method") == "hello"
        await link.play(
            {
                "id": hello["id"],
                "result": {
                    "protocol_version": "0.1",
                    "product": "foxhound",
                    "product_version": "0.0.0",
                    "engine_instance": "01J0000000000000000000051",
                    "resolved_settings": [],
                },
            }
        )

    connection: ClientConnection | None = None

    async def open_client() -> None:
        nonlocal connection
        connection = await ClientConnection.open(
            first,
            needs=Product.foxhound,
            error_classes=foxhound_pkg.error_classes,
            reached=Reached("remote", None, "https://daemon.example/rpc"),
            reconnect=Reconnect(
                operation_classes=foxhound_pkg.operation_classes,
                reopen=reopen,
            ),
        )

    async with anyio.create_task_group() as group:
        group.start_soon(open_client)
        await answer_hello(first)
    assert connection is not None

    crawl = AsyncCrawl()
    item = crawl.label("item", payload=_PagePayload)
    products = crawl.dataset("products", schema=_ProductRecord, key=["id"])
    collected: list[tuple[int, str, int]] = []
    record1_seen = anyio.Event()
    attempt_run_ready = anyio.Event()
    attempt_run_box: list[object] = []

    @crawl.handle(item)
    async def handle_reconnect(ctx: AsyncCrawlContext[_PagePayload]) -> None:
        attempt_run_box.append(ctx.run)
        attempt_run_ready.set()

    fh = AsyncFoxhound(connection)
    second_params: dict[str, object] = {}
    third_params: dict[str, object] = {}
    handler_reply: dict[str, object] | None = None

    async def drive_engine() -> None:
        nonlocal second_params, third_params, handler_reply
        # Link 1: start crawl, handle request, answer dataset.page, then drop.
        start_msg = await first.next()
        assert start_msg.get("method") == "crawl.start"
        await first.play(
            {
                "id": start_msg["id"],
                "result": {
                    "run_id": "parity-run",
                    "started_as": "new",
                    "lifecycle": "running",
                    "needs": "foxhound",
                    "seeds": [],
                },
            }
        )
        await first.play(
            {
                "id": "srv-1",
                "method": "crawl_request.handle",
                "params": {
                    "run_id": "parity-run",
                    "crawl_request": {
                        "id": "req-1",
                        "url": "https://shop.test/start",
                        "label": "item",
                        "method": "GET",
                        "payload": {"rank": 1},
                        "depth": 0,
                    },
                    "attempt": 1,
                    "lease_epoch": 1,
                    "page_id": "page-1",
                    "session": {
                        "id": "session-1",
                        "proxy_tier": "none",
                        "revalidate": False,
                    },
                    "tier": "http",
                    "response": {
                        "request_id": "resp-main",
                        "url": "https://shop.test/start",
                        "status": 200,
                        "status_text": "OK",
                        "headers": {"content-type": "text/html"},
                        "from_service_worker": False,
                    },
                },
            }
        )
        while True:
            msg = await first.next()
            method = msg.get("method")
            if method is None and msg.get("id") == "srv-1":
                handler_reply = msg
                continue
            if method == "dataset.page":
                await first.play(
                    {"id": msg["id"], "result": {"records": [], "through": 4}}
                )
                continue
            if method == "run.records":
                assert msg.get("params") == {
                    "run_id": "parity-run",
                    "dataset": "products",
                    "fresh": True,
                    "through": 4,
                }
                credit = await first.next()
                assert credit.get("method") == "$/credit"
                await first.aclose()
                break

        # Link 2: reconnect resends `through: 4, fresh: True`; emit Record 1, drop.
        await answer_hello(second)
        rec2_id: object | None = None
        while rec2_id is None:
            msg = await second.next()
            if msg.get("method") == "run.records":
                second_params = cast("dict[str, object]", msg["params"])
                rec2_id = msg["id"]
        credit2 = await second.next()
        assert credit2.get("method") == "$/credit"
        await second.play(
            {
                "method": "$/record",
                "params": {
                    "id": rec2_id,
                    "record": {
                        "number": 1,
                        "value": {"id": "p-1", "price": 10},
                        "request_id": "req-1",
                        "url": "https://shop.test/item/1",
                        "committed_at": "2026-12-28T00:00:00Z",
                        "provenance": {"request_id": "req-1"},
                    },
                },
            }
        )
        await record1_seen.wait()
        await second.aclose()

        # Link 3: reconnect resends `through: 4, after: 1` (no `fresh`); complete.
        await answer_hello(third)
        rec3_id: object | None = None
        while rec3_id is None:
            msg = await third.next()
            if msg.get("method") == "run.records":
                third_params = cast("dict[str, object]", msg["params"])
                rec3_id = msg["id"]
        credit3 = await third.next()
        assert credit3.get("method") == "$/credit"
        await third.play({"id": rec3_id, "result": {"count": 1}})

        # Drain finish and optional bye until client closes the transport.
        try:
            while True:
                msg = await third.next()
                method = msg.get("method")
                if method == "run.finish":
                    await third.play(
                        {
                            "id": msg["id"],
                            "result": {
                                "run_id": "parity-run",
                                "lifecycle": "finished",
                                "started_at": "2026-12-28T00:00:00Z",
                                "ended_at": "2026-12-28T00:00:01Z",
                                "needs": "foxhound",
                                "completeness": "complete",
                            },
                        }
                    )
                    continue
                if method == "bye":
                    await third.play({"id": msg["id"], "result": {}})
                    await third.aclose()
                    break
        except anyio.EndOfStream:
            pass

    async with anyio.create_task_group() as group:
        group.start_soon(drive_engine)
        async with fh:
            run = await fh.start_crawl(
                crawl,
                seeds=[seed("https://shop.test/start", item, _PagePayload(rank=1))],
            )
            await attempt_run_ready.wait()
            attempt_run = cast("AsyncAttemptRun", attempt_run_box[0])
            async with attempt_run.records(products, fresh=True) as stream:
                async for rec in stream:
                    collected.append((rec.number, rec.value.id, rec.value.price))
                    if rec.number == 1:
                        record1_seen.set()
            await run.finish()

    assert handler_reply is not None
    assert "error" not in handler_reply, handler_reply
    assert collected == [(1, "p-1", 10)]
    assert second_params == {
        "run_id": "parity-run",
        "dataset": "products",
        "fresh": True,
        "through": 4,
    }
    assert third_params == {
        "run_id": "parity-run",
        "dataset": "products",
        "through": 4,
        "after": 1,
    }

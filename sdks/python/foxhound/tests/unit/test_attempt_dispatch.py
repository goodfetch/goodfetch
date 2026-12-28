"""Parity tests for unified Python Foxhound attempt and Hook dispatch (#5134).

Exercises `AsyncFoxhound` (on asyncio and Trio) and `Foxhound` (sync worker
threads), plus ephemeral `AsyncTestEngine` / `TestEngine` `run_handler` and
`run_hook`, across all handler endings, all five Hook stage groups and
unsupported stages, `AttemptEndedError` `BaseException` propagation, Run close
cancelling in-flight sync `CallGroup` calls, `Session.new_page` Lease
propagation, and zero GC reference cycles.
"""

from __future__ import annotations

import base64
import gc
import json
import threading
import weakref
from typing import TYPE_CHECKING, Any, cast

import anyio
import pytest
from anyio.abc import ByteStream
from goodfetch_collie_client.generated.errors import (
    CallCancelledError,
    ClosedError,
    NavigationFailedError,
    SettingInvalidError,
)
from goodfetch_collie_client.generated.models import (
    Lifecycle,
    Product,
    RunId,
    RunStarted,
    StartedAs,
)
from goodfetch_collie_client.portal import PrivateLoop
from goodfetch_foxhound import (
    AfterResponseContext,
    AsyncAfterResponseContext,
    AsyncBeforeRecordCommitContext,
    AsyncBeforeRequestContext,
    AsyncCrawl,
    AsyncCrawlContext,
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
from goodfetch_foxhound.crawl import HookEndedError
from goodfetch_foxhound.crawl_run import AsyncCrawlRun, CrawlRun, CrawlRuns
from goodfetch_foxhound.crawl_run import handler_failed as crawl_run_handler_failed
from goodfetch_foxhound.generated.errors import (
    AttemptEndedError,
    RetryRequestedError,
)
from goodfetch_foxhound.testing import (
    AsyncTestEngine,
    SavedResponse,
    TestEngine,
    async_connect_over,
    connect_over,
)
from pydantic import BaseModel

if TYPE_CHECKING:
    from pathlib import Path

    from goodfetch_collie_client.connection import ClientConnection


class _DispatchPayload(BaseModel):
    """Typed Payload verifying decoding across handlers and Hooks."""

    tag: str


class _DispatchRecord(BaseModel):
    """Typed Record for `before_record_commit` dispatch parity tests."""

    sku: str
    price: int


class _ScriptedAttemptEngine(ByteStream):
    """In-memory JSON-RPC engine scripting arbitrary handler and Hook requests."""

    def __init__(
        self,
        dispatches: list[dict[str, object]],
        *,
        on_client_call: dict[str, dict[str, object]] | None = None,
        stall_methods: set[str] | None = None,
    ) -> None:
        self._dispatches = dispatches
        self._on_client_call = on_client_call or {}
        self._stall_methods = stall_methods or set()
        self._tx, self._rx = anyio.create_memory_object_stream[bytes](256)
        self._buf = bytearray()
        self.replies: dict[str, dict[str, Any]] = {}
        self.client_calls: list[tuple[str, dict[str, Any]]] = []
        self.all_replied = anyio.Event()
        self.all_replied_thread_event = threading.Event()
        self.stalled_received = anyio.Event()
        self.stalled_thread_event = threading.Event()
        self._stalled_ids: dict[object, str] = {}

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
            frame = cast("dict[str, Any]", json.loads(raw.decode("utf-8")))
            await self._handle(frame)

    async def _handle(self, frame: dict[str, Any]) -> None:
        method = frame.get("method")
        req_id = frame.get("id")
        if method is None:
            if isinstance(req_id, str):
                self.replies[req_id] = frame
                if len(self.replies) >= len(self._dispatches):
                    self.all_replied.set()
                    self.all_replied_thread_event.set()
            return
        params = cast("dict[str, Any]", frame.get("params") or {})
        if method == "hello":
            await self._emit(
                {
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {
                        "protocol_version": "0.1",
                        "product": "foxhound",
                        "product_version": "0.0.0",
                        "engine_instance": "01J0000000000000000005134",
                        "resolved_settings": [],
                    },
                }
            )
            return
        if method == "bye":
            await self._emit({"jsonrpc": "2.0", "id": req_id, "result": {}})
            await self._tx.aclose()
            return
        if method == "$/cancel":
            cancelled_id = params.get("id")
            if cancelled_id in self._stalled_ids:
                self._stalled_ids.pop(cancelled_id)
                await self._emit(
                    {
                        "jsonrpc": "2.0",
                        "id": cancelled_id,
                        "error": {
                            "code": -32000,
                            "message": "call cancelled",
                            "data": {
                                "code": "call_cancelled",
                                "group": "caller",
                                "retryable": False,
                            },
                        },
                    }
                )
            return
        if method == "crawl.start":
            await self._emit(
                {
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {
                        "run_id": "run-5134",
                        "lifecycle": "running",
                        "started_as": "new",
                        "needs": "foxhound",
                        "seeds": [],
                    },
                }
            )
            for item in self._dispatches:
                await self._emit(item)
            return
        if method == "run.abort":
            await self._emit(
                {
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {
                        "run_id": "run-5134",
                        "lifecycle": "stopped",
                        "verdict": "stopped",
                    },
                }
            )
            return
        self.client_calls.append((str(method), params))
        if method in self._stall_methods:
            self._stalled_ids[req_id] = str(method)
            self.stalled_received.set()
            self.stalled_thread_event.set()
            return
        if method in self._on_client_call:
            reply = dict(self._on_client_call[method])
            reply["jsonrpc"] = "2.0"
            reply["id"] = req_id
            await self._emit(reply)
            return
        if method == "session.new_page":
            await self._emit(
                {
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {"page_id": "page-child-1"},
                }
            )
            return
        if method == "run.add_seed":
            seed_obj = cast("dict[str, Any]", params.get("seed") or {})
            await self._emit(
                {
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {
                        "kind": "added",
                        "id": "seed-from-attempt",
                        "url": str(seed_obj.get("url", "")),
                    },
                }
            )
            return
        if method == "crawl_request.enqueue":
            url = str(params.get("url", ""))
            if url.endswith("/ended-with-reason"):
                await self._emit(
                    {
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "error": {
                            "code": -32000,
                            "message": "attempt ended by lease",
                            "data": {
                                "code": "attempt_ended",
                                "group": "program",
                                "retryable": False,
                                "reason": "lease_expired",
                            },
                        },
                    }
                )
                return
            if url.endswith("/ended-no-reason"):
                await self._emit(
                    {
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "error": {
                            "code": -32000,
                            "message": "attempt ended without reason",
                            "data": {
                                "code": "attempt_ended",
                                "group": "program",
                                "retryable": False,
                            },
                        },
                    }
                )
                return
            await self._emit(
                {
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {"kind": "added", "id": "enq-1", "url": url},
                }
            )
            return

    async def send_eof(self) -> None:
        await self._tx.aclose()

    async def aclose(self) -> None:
        await self._tx.aclose()
        await self._rx.aclose()


def _handler_dispatch(
    call_id: str,
    *,
    label: str,
    tag: str = "t1",
    req_id: str | None = None,
    body_bytes: bytes | None = None,
    include_response: bool = True,
    lease_epoch: int = 1,
) -> dict[str, object]:
    crawl_req: dict[str, object] = {
        "id": req_id or f"req-{call_id}",
        "url": f"https://shop.test/{call_id}",
        "label": label,
        "method": "POST" if body_bytes is not None else "GET",
        "payload": {"tag": tag},
        "headers": {"x-trace": call_id},
        "depth": 2,
    }
    if body_bytes is not None:
        crawl_req["body"] = base64.b64encode(body_bytes).decode("ascii")
    params: dict[str, object] = {
        "run_id": "run-5134",
        "crawl_request": crawl_req,
        "attempt": 2,
        "lease_epoch": lease_epoch,
        "page_id": "page-1",
        "session": {
            "id": "session-1",
            "proxy_tier": "none",
            "revalidate": False,
        },
        "tier": "http",
    }
    if include_response:
        params["response"] = {
            "request_id": "resp-1",
            "url": f"https://shop.test/{call_id}",
            "status": 200,
            "status_text": "OK",
            "headers": {"content-type": "text/html"},
            "from_service_worker": False,
        }
    return {
        "jsonrpc": "2.0",
        "id": call_id,
        "method": "crawl_request.handle",
        "params": params,
    }


def _hook_dispatch(
    call_id: str,
    *,
    hook: str,
    stage: str,
    label: str = "item",
    tag: str = "t1",
    body_bytes: bytes | None = None,
    with_page: bool = False,
    with_response: bool = False,
    record: dict[str, object] | None = None,
    lease_epoch: int = 3,
) -> dict[str, object]:
    crawl_req: dict[str, object] = {
        "id": f"req-{call_id}",
        "url": f"https://shop.test/{call_id}",
        "label": label,
        "method": "POST" if body_bytes is not None else "GET",
        "payload": {"tag": tag},
        "headers": {"x-hook": call_id},
        "depth": 1,
    }
    if body_bytes is not None:
        crawl_req["body"] = base64.b64encode(body_bytes).decode("ascii")
    params: dict[str, object] = {
        "run_id": "run-5134",
        "hook": hook,
        "stage": stage,
        "crawl_request": crawl_req,
        "attempt": 1,
        "lease_epoch": lease_epoch,
        "tier": "browser",
    }
    if with_page:
        params["page"] = {"page_id": "page-1", "session_id": "session-9"}
    if with_response:
        params["response"] = {
            "request_id": "resp-h",
            "url": f"https://shop.test/{call_id}",
            "status": 201,
            "status_text": "Created",
            "headers": {"content-type": "text/plain"},
            "from_service_worker": False,
        }
    if record is not None:
        params["record"] = record
    return {
        "jsonrpc": "2.0",
        "id": call_id,
        "method": "crawl_hook.handle",
        "params": params,
    }


def _summarize_reply(frame: dict[str, Any]) -> dict[str, Any]:
    """Normalizes a JSON-RPC reply so async and sync outputs compare cleanly."""
    if "result" in frame:
        return {"result": frame["result"]}
    err = cast("dict[str, Any]", frame["error"])
    data = dict(cast("dict[str, Any]", err["data"]))
    if "exception_stack" in data:
        data["has_stack"] = bool(data.pop("exception_stack"))
    return {"error_data": data}


def _build_handler_ending_dispatches() -> list[dict[str, object]]:
    return [
        _handler_dispatch(
            "h-ok",
            label="item",
            tag="ok",
            body_bytes=b"hello-body",
            include_response=False,
        ),
        _handler_dispatch("h-skip", label="item", tag="skip"),
        _handler_dispatch("h-skip-ret", label="item", tag="skip-ret"),
        _handler_dispatch("h-skip-gf", label="item", tag="skip-gf"),
        _handler_dispatch("h-skip-exc", label="item", tag="skip-exc"),
        _handler_dispatch("h-retry", label="item", tag="retry"),
        _handler_dispatch("h-retry-ret", label="item", tag="retry-ret"),
        _handler_dispatch("h-retry-exc", label="item", tag="retry-exc"),
        _handler_dispatch("h-ended-reason", label="item", tag="ended-reason"),
        _handler_dispatch("h-ended-bare", label="item", tag="ended-bare"),
        _handler_dispatch("h-gf", label="item", tag="gf"),
        _handler_dispatch("h-exc", label="item", tag="exc"),
        _handler_dispatch("h-missing", label="undeclared_label", tag="none"),
    ]


@pytest.mark.anyio
async def test_handler_endings_and_decoding_parity_async_and_sync() -> None:
    """Async (asyncio + Trio) and sync worker-thread handler endings match 1:1."""
    dispatches = _build_handler_ending_dispatches()

    async_retained: dict[str, AsyncCrawlContext[_DispatchPayload]] = {}
    async_decoded: dict[str, object] = {}
    async_swallowed: list[str] = []

    async_crawl = AsyncCrawl()
    async_item = async_crawl.label("item", payload=_DispatchPayload)

    @async_crawl.handle(async_item)
    async def async_handler(ctx: AsyncCrawlContext[_DispatchPayload]) -> None:
        tag = ctx.request.payload.tag
        async_retained[tag] = ctx
        if tag == "ok":
            async_decoded["body"] = ctx.request.body
            async_decoded["fallback_status"] = ctx.response.status
            async_decoded["fallback_url"] = ctx.response.url
            return
        if tag == "skip":
            ctx.skip("done-skip")
        if tag == "skip-ret":
            try:
                ctx.skip("swallowed-skip")
            except BaseException:
                return
        if tag == "skip-gf":
            try:
                ctx.skip("skip-over-gf")
            except BaseException:
                raise NavigationFailedError("ignored after skip") from None
        if tag == "skip-exc":
            try:
                ctx.skip("skip-over-exc")
            except BaseException:
                msg = "ignored boom"
                raise RuntimeError(msg) from None
        if tag == "retry":
            ctx.retry("try-again")
        if tag == "retry-ret":
            try:
                ctx.retry("retry-swallowed")
            except RetryRequestedError:
                return
        if tag == "retry-exc":
            try:
                ctx.retry("retry-over-exc")
            except RetryRequestedError:
                msg = "ignored retry boom"
                raise ValueError(msg) from None
        if tag == "ended-reason":
            try:
                await ctx.enqueue(
                    "https://shop.test/ended-with-reason",
                    async_item,
                    _DispatchPayload(tag="next"),
                )
            except Exception as exc:
                async_swallowed.append(type(exc).__name__)
            return
        if tag == "ended-bare":
            try:
                await ctx.enqueue(
                    "https://shop.test/ended-no-reason",
                    async_item,
                    _DispatchPayload(tag="next"),
                )
            except Exception as exc:
                async_swallowed.append(type(exc).__name__)
            return
        if tag == "gf":
            raise NavigationFailedError("net down")
        if tag == "exc":
            msg = "bad html"
            raise ValueError(msg)

    del async_handler

    async_engine = _ScriptedAttemptEngine(dispatches)
    async with await async_connect_over(async_engine) as fh:
        run = await fh.start_crawl(
            async_crawl,
            seeds=[seed("https://shop.test/s", async_item, _DispatchPayload(tag="ok"))],
        )
        await async_engine.all_replied.wait()
        await run.close()

    sync_retained: dict[str, CrawlContext[_DispatchPayload]] = {}
    sync_decoded: dict[str, object] = {}
    sync_swallowed: list[str] = []

    sync_crawl = Crawl()
    sync_item = sync_crawl.label("item", payload=_DispatchPayload)

    @sync_crawl.handle(sync_item)
    def sync_handler(ctx: CrawlContext[_DispatchPayload]) -> None:
        tag = ctx.request.payload.tag
        sync_retained[tag] = ctx
        if tag == "ok":
            sync_decoded["body"] = ctx.request.body
            sync_decoded["fallback_status"] = ctx.response.status
            sync_decoded["fallback_url"] = ctx.response.url
            return
        if tag == "skip":
            ctx.skip("done-skip")
        if tag == "skip-ret":
            try:
                ctx.skip("swallowed-skip")
            except BaseException:
                return
        if tag == "skip-gf":
            try:
                ctx.skip("skip-over-gf")
            except BaseException:
                raise NavigationFailedError("ignored after skip") from None
        if tag == "skip-exc":
            try:
                ctx.skip("skip-over-exc")
            except BaseException:
                msg = "ignored boom"
                raise RuntimeError(msg) from None
        if tag == "retry":
            ctx.retry("try-again")
        if tag == "retry-ret":
            try:
                ctx.retry("retry-swallowed")
            except RetryRequestedError:
                return
        if tag == "retry-exc":
            try:
                ctx.retry("retry-over-exc")
            except RetryRequestedError:
                msg = "ignored retry boom"
                raise ValueError(msg) from None
        if tag == "ended-reason":
            try:
                ctx.enqueue(
                    "https://shop.test/ended-with-reason",
                    sync_item,
                    _DispatchPayload(tag="next"),
                )
            except Exception as exc:
                sync_swallowed.append(type(exc).__name__)
            return
        if tag == "ended-bare":
            try:
                ctx.enqueue(
                    "https://shop.test/ended-no-reason",
                    sync_item,
                    _DispatchPayload(tag="next"),
                )
            except Exception as exc:
                sync_swallowed.append(type(exc).__name__)
            return
        if tag == "gf":
            raise NavigationFailedError("net down")
        if tag == "exc":
            msg = "bad html"
            raise ValueError(msg)

    del sync_handler

    sync_engine = _ScriptedAttemptEngine(dispatches)
    with connect_over(sync_engine) as fh:
        sync_run = fh.start_crawl(
            sync_crawl,
            seeds=[seed("https://shop.test/s", sync_item, _DispatchPayload(tag="ok"))],
        )
        assert sync_engine.all_replied_thread_event.wait(timeout=5.0)
        sync_run.close()

    async_summary = {k: _summarize_reply(v) for k, v in async_engine.replies.items()}
    sync_summary = {k: _summarize_reply(v) for k, v in sync_engine.replies.items()}
    assert async_summary == sync_summary
    assert (
        async_decoded
        == sync_decoded
        == {
            "body": b"hello-body",
            "fallback_status": 0,
            "fallback_url": "https://shop.test/h-ok",
        }
    )
    assert async_swallowed == []
    assert sync_swallowed == []

    # Check exact wire outcomes across every branch.
    assert async_summary["h-ok"] == {"result": {}}
    assert async_summary["h-skip"] == {"result": {"skipped": {"message": "done-skip"}}}
    assert async_summary["h-skip-ret"] == {
        "result": {"skipped": {"message": "swallowed-skip"}}
    }
    assert async_summary["h-skip-gf"] == {
        "result": {"skipped": {"message": "skip-over-gf"}}
    }
    assert async_summary["h-skip-exc"] == {
        "result": {"skipped": {"message": "skip-over-exc"}}
    }
    assert async_summary["h-retry"]["error_data"]["code"] == "retry_requested"
    assert async_summary["h-retry"]["error_data"]["message"] == "try-again"
    assert async_summary["h-retry-ret"]["error_data"]["code"] == "retry_requested"
    assert async_summary["h-retry-ret"]["error_data"]["message"] == "retry-swallowed"
    assert async_summary["h-retry-exc"]["error_data"]["code"] == "retry_requested"
    assert async_summary["h-retry-exc"]["error_data"]["message"] == "retry-over-exc"
    assert async_summary["h-ended-reason"]["error_data"]["code"] == "attempt_ended"
    assert async_summary["h-ended-bare"]["error_data"]["code"] == "attempt_ended"
    assert async_summary["h-gf"]["error_data"]["code"] == "navigation_failed"
    assert async_summary["h-exc"]["error_data"]["code"] == "handler_failed"
    assert async_summary["h-exc"]["error_data"]["exception_type"] == "ValueError"
    assert async_summary["h-exc"]["error_data"]["exception_message"] == "bad html"
    assert async_summary["h-exc"]["error_data"]["has_stack"] is True
    assert async_summary["h-missing"]["error_data"]["code"] == "handler_failed"
    assert async_summary["h-missing"]["error_data"]["label"] == "undeclared_label"

    # Verify exact AttemptEnding finish reasons on retained contexts (async & sync).
    expected_reasons = {
        "ok": "returned",
        "skip": "skipped",
        "retry": "retry_requested",
        "ended-reason": "lease_expired",
        "ended-bare": "ended",
        "gf": "handler_failed",
        "exc": "handler_failed",
    }
    for tag, expected_reason in expected_reasons.items():
        with pytest.raises(AttemptEndedError) as a_err:
            async_retained[tag].skip("too late")
        assert a_err.value.details["reason"] == expected_reason
        with pytest.raises(AttemptEndedError) as s_err:
            sync_retained[tag].skip("too late")
        assert s_err.value.details["reason"] == expected_reason


def _build_hook_dispatches() -> list[dict[str, object]]:
    return [
        _hook_dispatch(
            "k-br-change",
            hook="br_change",
            stage="before_request",
            body_bytes=b"req-payload",
        ),
        _hook_dispatch("k-br-skip", hook="br_skip", stage="before_request"),
        _hook_dispatch(
            "k-br-skip-swallow", hook="br_skip_swallow", stage="before_request"
        ),
        _hook_dispatch("k-br-skip-raise", hook="br_skip_raise", stage="before_request"),
        _hook_dispatch("k-br-cancel", hook="br_cancel", stage="before_request"),
        _hook_dispatch("k-br-closed", hook="br_closed", stage="before_request"),
        _hook_dispatch("k-br-nav", hook="br_nav", stage="before_request"),
        _hook_dispatch("k-br-setting", hook="br_setting", stage="before_request"),
        _hook_dispatch("k-br-exc", hook="br_exc", stage="before_request"),
        _hook_dispatch(
            "k-ar-change",
            hook="ar_change",
            stage="after_response",
            with_page=True,
            with_response=False,
        ),
        _hook_dispatch(
            "k-ar-block",
            hook="ar_block",
            stage="after_response",
            with_page=True,
            with_response=True,
        ),
        _hook_dispatch(
            "k-ar-retry",
            hook="ar_retry",
            stage="after_response",
            with_page=True,
            with_response=True,
        ),
        _hook_dispatch(
            "k-ar-nopage",
            hook="ar_change",
            stage="after_response",
            with_page=False,
        ),
        _hook_dispatch(
            "k-bn", hook="bn", stage="before_navigation", with_page=True, lease_epoch=4
        ),
        _hook_dispatch(
            "k-an", hook="an", stage="after_navigation", with_page=True, lease_epoch=5
        ),
        _hook_dispatch(
            "k-pr", hook="pr", stage="page_ready", with_page=True, lease_epoch=6
        ),
        _hook_dispatch("k-pr-nopage", hook="pr", stage="page_ready", with_page=False),
        _hook_dispatch(
            "k-brc-mut",
            hook="brc_mut",
            stage="before_record_commit",
            record={"dataset": "items", "data": {"sku": "s1", "price": 10}},
        ),
        _hook_dispatch(
            "k-brc-drop",
            hook="brc_drop",
            stage="before_record_commit",
            record={"dataset": "items", "data": {"sku": "s2", "price": 20}},
        ),
        _hook_dispatch(
            "k-brc-reject",
            hook="brc_reject",
            stage="before_record_commit",
            record={"dataset": "items", "data": {"sku": "s3", "price": 30}},
        ),
        _hook_dispatch(
            "k-brc-none",
            hook="brc_none",
            stage="before_record_commit",
            record=None,
        ),
        _hook_dispatch("k-unsupported", hook="br_change", stage="future_unknown_stage"),
        _hook_dispatch("k-undeclared", hook="no_such_hook", stage="before_request"),
    ]


@pytest.mark.anyio
async def test_hook_five_stages_endings_and_new_page_lease_parity() -> None:
    """Async (asyncio + Trio) and sync Hooks match across stages, errors, & leases."""
    dispatches = _build_hook_dispatches()

    async_retained: list[AsyncBeforeRequestContext[_DispatchPayload]] = []
    async_meta: dict[str, object] = {}

    a_crawl = AsyncCrawl()
    a_lbl = a_crawl.label("item", payload=_DispatchPayload)
    a_ds = a_crawl.dataset("items", schema=_DispatchRecord)

    @a_crawl.before_request(labels=[a_lbl], name="br_change")
    async def a_br_change(
        ctx: AsyncBeforeRequestContext[_DispatchPayload],
    ) -> RequestChange:
        async_retained.append(ctx)
        async_meta["br_body"] = ctx.request.body
        async_meta["br_tag"] = ctx.request.payload.tag
        added = await ctx.run.add_seed(
            "https://shop.test/from-hook", a_lbl, _DispatchPayload(tag="hook")
        )
        async_meta["br_seed_kind"] = added.model_dump(mode="json")["kind"]
        return {"headers": {"X-Mode": "unified"}}

    @a_crawl.before_request(labels=[a_lbl], name="br_skip")
    async def a_br_skip(ctx: AsyncBeforeRequestContext[_DispatchPayload]) -> None:
        ctx.skip("hook-skip")

    @a_crawl.before_request(labels=[a_lbl], name="br_skip_swallow")
    async def a_br_skip_swallow(
        ctx: AsyncBeforeRequestContext[_DispatchPayload],
    ) -> None:
        try:
            ctx.skip("hook-skip-swallowed")
        except HookEndedError:
            return

    @a_crawl.before_request(labels=[a_lbl], name="br_skip_raise")
    async def a_br_skip_raise(
        ctx: AsyncBeforeRequestContext[_DispatchPayload],
    ) -> None:
        try:
            ctx.skip("hook-skip-over-err")
        except HookEndedError:
            msg = "should not override skip"
            raise RuntimeError(msg) from None

    @a_crawl.before_request(labels=[a_lbl], name="br_cancel")
    async def a_br_cancel(ctx: AsyncBeforeRequestContext[_DispatchPayload]) -> None:
        del ctx
        raise CallCancelledError("cancelled call")

    @a_crawl.before_request(labels=[a_lbl], name="br_closed")
    async def a_br_closed(ctx: AsyncBeforeRequestContext[_DispatchPayload]) -> None:
        del ctx
        raise ClosedError("connection closed")

    @a_crawl.before_request(labels=[a_lbl], name="br_nav")
    async def a_br_nav(ctx: AsyncBeforeRequestContext[_DispatchPayload]) -> None:
        del ctx
        raise NavigationFailedError("nav failed")

    @a_crawl.before_request(labels=[a_lbl], name="br_setting")
    async def a_br_setting(ctx: AsyncBeforeRequestContext[_DispatchPayload]) -> None:
        del ctx
        raise SettingInvalidError("bad setting")

    @a_crawl.before_request(labels=[a_lbl], name="br_exc")
    async def a_br_exc(ctx: AsyncBeforeRequestContext[_DispatchPayload]) -> None:
        del ctx
        msg = "unexpected hook crash"
        raise RuntimeError(msg)

    @a_crawl.after_response(labels=[a_lbl], name="ar_change")
    async def a_ar_change(
        ctx: AsyncAfterResponseContext[_DispatchPayload],
    ) -> ResponseChange:
        async_meta["ar_fallback_status"] = ctx.response.status
        return {"body": "patched"}

    @a_crawl.after_response(labels=[a_lbl], name="ar_block")
    async def a_ar_block(ctx: AsyncAfterResponseContext[_DispatchPayload]) -> None:
        ctx.block("captcha", "captcha hit")

    @a_crawl.after_response(labels=[a_lbl], name="ar_retry")
    async def a_ar_retry(ctx: AsyncAfterResponseContext[_DispatchPayload]) -> None:
        ctx.retry("retry-resp")

    @a_crawl.before_navigation(labels=[a_lbl], name="bn")
    async def a_bn(ctx: AsyncPageHookContext[_DispatchPayload]) -> None:
        async_meta["bn_stage"] = ctx.stage

    @a_crawl.after_navigation(labels=[a_lbl], name="an")
    async def a_an(ctx: AsyncPageHookContext[_DispatchPayload]) -> None:
        async_meta["an_stage"] = ctx.stage

    @a_crawl.page_ready(labels=[a_lbl], name="pr")
    async def a_pr(ctx: AsyncPageHookContext[_DispatchPayload]) -> None:
        async_meta["pr_stage"] = ctx.stage
        await ctx.page.session.new_page()

    @a_crawl.before_record_commit(datasets=[a_ds], name="brc_mut")
    async def a_brc_mut(
        ctx: AsyncBeforeRecordCommitContext[_DispatchRecord],
    ) -> _DispatchRecord:
        ctx.record.price = 99
        return ctx.record

    @a_crawl.before_record_commit(datasets=[a_ds], name="brc_drop")
    async def a_brc_drop(
        ctx: AsyncBeforeRecordCommitContext[_DispatchRecord],
    ) -> None:
        ctx.drop("dup")

    @a_crawl.before_record_commit(datasets=[a_ds], name="brc_reject")
    async def a_brc_reject(
        ctx: AsyncBeforeRecordCommitContext[_DispatchRecord],
    ) -> None:
        ctx.reject("invalid-price")

    @a_crawl.before_record_commit(datasets=[a_ds], name="brc_none")
    async def a_brc_none(
        ctx: AsyncBeforeRecordCommitContext[_DispatchRecord],
    ) -> None:
        async_meta["brc_none_record"] = ctx.record

    @a_crawl.handle(a_lbl)
    async def _a_noop(ctx: object) -> None:
        del ctx

    del (
        a_br_change,
        a_br_skip,
        a_br_skip_swallow,
        a_br_skip_raise,
        a_br_cancel,
        a_br_closed,
        a_br_nav,
        a_br_setting,
        a_br_exc,
        a_ar_change,
        a_ar_block,
        a_ar_retry,
        a_bn,
        a_an,
        a_pr,
        a_brc_mut,
        a_brc_drop,
        a_brc_reject,
        a_brc_none,
        _a_noop,
    )

    a_engine = _ScriptedAttemptEngine(dispatches)
    async with await async_connect_over(a_engine) as fh:
        a_run = await fh.start_crawl(
            a_crawl,
            seeds=[seed("https://shop.test/s", a_lbl, _DispatchPayload(tag="t1"))],
        )
        await a_engine.all_replied.wait()
        await a_run.close()

    sync_retained: list[BeforeRequestContext[_DispatchPayload]] = []
    sync_meta: dict[str, object] = {}

    s_crawl = Crawl()
    s_lbl = s_crawl.label("item", payload=_DispatchPayload)
    s_ds = s_crawl.dataset("items", schema=_DispatchRecord)

    @s_crawl.before_request(labels=[s_lbl], name="br_change")
    def s_br_change(ctx: BeforeRequestContext[_DispatchPayload]) -> RequestChange:
        sync_retained.append(ctx)
        sync_meta["br_body"] = ctx.request.body
        sync_meta["br_tag"] = ctx.request.payload.tag
        added = ctx.run.add_seed(
            "https://shop.test/from-hook", s_lbl, _DispatchPayload(tag="hook")
        )
        sync_meta["br_seed_kind"] = added.model_dump(mode="json")["kind"]
        return {"headers": {"X-Mode": "unified"}}

    @s_crawl.before_request(labels=[s_lbl], name="br_skip")
    def s_br_skip(ctx: BeforeRequestContext[_DispatchPayload]) -> None:
        ctx.skip("hook-skip")

    @s_crawl.before_request(labels=[s_lbl], name="br_skip_swallow")
    def s_br_skip_swallow(ctx: BeforeRequestContext[_DispatchPayload]) -> None:
        try:
            ctx.skip("hook-skip-swallowed")
        except HookEndedError:
            return

    @s_crawl.before_request(labels=[s_lbl], name="br_skip_raise")
    def s_br_skip_raise(ctx: BeforeRequestContext[_DispatchPayload]) -> None:
        try:
            ctx.skip("hook-skip-over-err")
        except HookEndedError:
            msg = "should not override skip"
            raise RuntimeError(msg) from None

    @s_crawl.before_request(labels=[s_lbl], name="br_cancel")
    def s_br_cancel(ctx: BeforeRequestContext[_DispatchPayload]) -> None:
        del ctx
        raise CallCancelledError("cancelled call")

    @s_crawl.before_request(labels=[s_lbl], name="br_closed")
    def s_br_closed(ctx: BeforeRequestContext[_DispatchPayload]) -> None:
        del ctx
        raise ClosedError("connection closed")

    @s_crawl.before_request(labels=[s_lbl], name="br_nav")
    def s_br_nav(ctx: BeforeRequestContext[_DispatchPayload]) -> None:
        del ctx
        raise NavigationFailedError("nav failed")

    @s_crawl.before_request(labels=[s_lbl], name="br_setting")
    def s_br_setting(ctx: BeforeRequestContext[_DispatchPayload]) -> None:
        del ctx
        raise SettingInvalidError("bad setting")

    @s_crawl.before_request(labels=[s_lbl], name="br_exc")
    def s_br_exc(ctx: BeforeRequestContext[_DispatchPayload]) -> None:
        del ctx
        msg = "unexpected hook crash"
        raise RuntimeError(msg)

    @s_crawl.after_response(labels=[s_lbl], name="ar_change")
    def s_ar_change(ctx: AfterResponseContext[_DispatchPayload]) -> ResponseChange:
        sync_meta["ar_fallback_status"] = ctx.response.status
        return {"body": "patched"}

    @s_crawl.after_response(labels=[s_lbl], name="ar_block")
    def s_ar_block(ctx: AfterResponseContext[_DispatchPayload]) -> None:
        ctx.block("captcha", "captcha hit")

    @s_crawl.after_response(labels=[s_lbl], name="ar_retry")
    def s_ar_retry(ctx: AfterResponseContext[_DispatchPayload]) -> None:
        ctx.retry("retry-resp")

    @s_crawl.before_navigation(labels=[s_lbl], name="bn")
    def s_bn(ctx: PageHookContext[_DispatchPayload]) -> None:
        sync_meta["bn_stage"] = ctx.stage

    @s_crawl.after_navigation(labels=[s_lbl], name="an")
    def s_an(ctx: PageHookContext[_DispatchPayload]) -> None:
        sync_meta["an_stage"] = ctx.stage

    @s_crawl.page_ready(labels=[s_lbl], name="pr")
    def s_pr(ctx: PageHookContext[_DispatchPayload]) -> None:
        sync_meta["pr_stage"] = ctx.stage
        ctx.page.session.new_page()

    @s_crawl.before_record_commit(datasets=[s_ds], name="brc_mut")
    def s_brc_mut(
        ctx: BeforeRecordCommitContext[_DispatchRecord],
    ) -> _DispatchRecord:
        ctx.record.price = 99
        return ctx.record

    @s_crawl.before_record_commit(datasets=[s_ds], name="brc_drop")
    def s_brc_drop(ctx: BeforeRecordCommitContext[_DispatchRecord]) -> None:
        ctx.drop("dup")

    @s_crawl.before_record_commit(datasets=[s_ds], name="brc_reject")
    def s_brc_reject(ctx: BeforeRecordCommitContext[_DispatchRecord]) -> None:
        ctx.reject("invalid-price")

    @s_crawl.before_record_commit(datasets=[s_ds], name="brc_none")
    def s_brc_none(ctx: BeforeRecordCommitContext[_DispatchRecord]) -> None:
        sync_meta["brc_none_record"] = ctx.record

    @s_crawl.handle(s_lbl)
    def _s_noop(ctx: object) -> None:
        del ctx

    del (
        s_br_change,
        s_br_skip,
        s_br_skip_swallow,
        s_br_skip_raise,
        s_br_cancel,
        s_br_closed,
        s_br_nav,
        s_br_setting,
        s_br_exc,
        s_ar_change,
        s_ar_block,
        s_ar_retry,
        s_bn,
        s_an,
        s_pr,
        s_brc_mut,
        s_brc_drop,
        s_brc_reject,
        s_brc_none,
        _s_noop,
    )

    s_engine = _ScriptedAttemptEngine(dispatches)
    with connect_over(s_engine) as fh:
        s_run = fh.start_crawl(
            s_crawl,
            seeds=[seed("https://shop.test/s", s_lbl, _DispatchPayload(tag="t1"))],
        )
        assert s_engine.all_replied_thread_event.wait(timeout=5.0)
        s_run.close()

    a_summary = {k: _summarize_reply(v) for k, v in a_engine.replies.items()}
    s_summary = {k: _summarize_reply(v) for k, v in s_engine.replies.items()}
    assert a_summary == s_summary
    assert (
        async_meta
        == sync_meta
        == {
            "br_body": b"req-payload",
            "br_tag": "t1",
            "br_seed_kind": "added",
            "ar_fallback_status": 0,
            "bn_stage": "before_navigation",
            "an_stage": "after_navigation",
            "pr_stage": "page_ready",
            "brc_none_record": None,
        }
    )

    # Verify pass-through vs HookFailedError wrapping & unsupported stage.
    assert a_summary["k-br-cancel"]["error_data"]["code"] == "call_cancelled"
    assert a_summary["k-br-closed"]["error_data"]["code"] == "closed"
    assert a_summary["k-br-nav"]["error_data"]["code"] == "hook_failed"
    assert a_summary["k-br-nav"]["error_data"]["retryable"] is True
    assert a_summary["k-br-nav"]["error_data"]["wrapped_code"] == "navigation_failed"
    assert a_summary["k-br-setting"]["error_data"]["code"] == "hook_failed"
    assert a_summary["k-br-setting"]["error_data"]["retryable"] is False
    assert a_summary["k-br-setting"]["error_data"]["wrapped_code"] == "setting_invalid"
    assert a_summary["k-br-exc"]["error_data"]["code"] == "hook_failed"
    assert a_summary["k-br-exc"]["error_data"]["wrapped_code"] is None
    assert a_summary["k-br-exc"]["error_data"]["has_stack"] is True
    assert a_summary["k-unsupported"]["error_data"]["code"] == "hook_failed"
    assert a_summary["k-unsupported"]["error_data"]["wrapped_code"] == "invalid_params"
    assert a_summary["k-unsupported"]["error_data"]["retryable"] is False
    assert a_summary["k-undeclared"]["error_data"]["exception_type"] == "LookupError"
    assert a_summary["k-ar-nopage"]["error_data"]["wrapped_code"] == "invalid_params"
    assert a_summary["k-pr-nopage"]["error_data"]["wrapped_code"] == "invalid_params"
    assert a_summary["k-br-skip"] == {
        "result": {"ending": {"kind": "skip", "message": "hook-skip"}}
    }
    assert a_summary["k-br-skip-swallow"] == {
        "result": {"ending": {"kind": "skip", "message": "hook-skip-swallowed"}}
    }
    assert a_summary["k-br-skip-raise"] == {
        "result": {"ending": {"kind": "skip", "message": "hook-skip-over-err"}}
    }
    assert a_summary["k-ar-block"] == {
        "result": {
            "ending": {"kind": "block", "cause": "captcha", "message": "captcha hit"}
        }
    }
    assert a_summary["k-ar-retry"] == {
        "result": {"ending": {"kind": "retry", "message": "retry-resp"}}
    }
    assert a_summary["k-brc-drop"] == {
        "result": {"ending": {"kind": "drop", "reason": "dup"}}
    }
    assert a_summary["k-brc-reject"] == {
        "result": {"ending": {"kind": "reject", "reason": "invalid-price"}}
    }
    assert a_summary["k-brc-mut"] == {"result": {"record": {"sku": "s1", "price": 99}}}

    # Verify Session.new_page Lease propagation inside `page_ready` Hook and
    # staged `run.add_seed` attempt lease inside `before_request` Hook.
    expected_new_page_params = {
        "session_id": "session-9",
        "attempt": {"crawl_request_id": "req-k-pr", "lease_epoch": 6},
    }
    a_new_page_calls = [p for m, p in a_engine.client_calls if m == "session.new_page"]
    s_new_page_calls = [p for m, p in s_engine.client_calls if m == "session.new_page"]
    assert a_new_page_calls == [expected_new_page_params]
    assert s_new_page_calls == [expected_new_page_params]
    a_seed_calls = [p for m, p in a_engine.client_calls if m == "run.add_seed"]
    s_seed_calls = [p for m, p in s_engine.client_calls if m == "run.add_seed"]
    assert len(a_seed_calls) == 1
    assert a_seed_calls == s_seed_calls
    assert a_seed_calls[0]["attempt"] == {
        "crawl_request_id": "req-k-br-change",
        "lease_epoch": 3,
    }

    # Verify HookEnding closed in `finally` raises AttemptEndedError (`BaseException`).
    with pytest.raises(AttemptEndedError) as a_closed_hook:
        async_retained[0].skip("after hook returned")
    assert not isinstance(a_closed_hook.value, Exception)
    with pytest.raises(AttemptEndedError) as s_closed_hook:
        sync_retained[0].skip("after hook returned")
    assert not isinstance(s_closed_hook.value, Exception)


@pytest.mark.anyio
async def test_handler_session_new_page_propagates_lease_async_and_sync() -> None:
    """`ctx.page.session.new_page()` binds attempt lease in async and sync modes."""
    dispatch = [
        _handler_dispatch("h-np", label="item", req_id="req-lease-42", lease_epoch=7)
    ]

    a_sessions: list[Any] = []
    a_crawl = AsyncCrawl()
    a_lbl = a_crawl.label("item", payload=_DispatchPayload)

    @a_crawl.handle(a_lbl)
    async def _a_handle(ctx: AsyncCrawlContext[_DispatchPayload]) -> None:
        a_sessions.append(ctx.page.session)
        await ctx.page.session.new_page()

    del _a_handle
    a_engine = _ScriptedAttemptEngine(dispatch)
    async with await async_connect_over(a_engine) as fh:
        a_run = await fh.start_crawl(
            a_crawl,
            seeds=[seed("https://shop.test/s", a_lbl, _DispatchPayload(tag="t1"))],
        )
        await a_engine.all_replied.wait()
        # Retained Session still propagates the bound attempt after handler return.
        await a_sessions[0].new_page()
        await a_run.close()

    s_sessions: list[Any] = []
    s_crawl = Crawl()
    s_lbl = s_crawl.label("item", payload=_DispatchPayload)

    @s_crawl.handle(s_lbl)
    def _s_handle(ctx: CrawlContext[_DispatchPayload]) -> None:
        s_sessions.append(ctx.page.session)
        ctx.page.session.new_page()

    del _s_handle
    s_engine = _ScriptedAttemptEngine(dispatch)
    with connect_over(s_engine) as fh:
        s_run = fh.start_crawl(
            s_crawl,
            seeds=[seed("https://shop.test/s", s_lbl, _DispatchPayload(tag="t1"))],
        )
        assert s_engine.all_replied_thread_event.wait(timeout=5.0)
        # Retained Session still propagates the bound attempt after handler return.
        s_sessions[0].new_page()
        s_run.close()

    expected_call = (
        "session.new_page",
        {
            "session_id": "session-1",
            "attempt": {"crawl_request_id": "req-lease-42", "lease_epoch": 7},
        },
    )
    assert a_engine.client_calls == [expected_call, expected_call]
    assert s_engine.client_calls == [expected_call, expected_call]


@pytest.mark.anyio
async def test_run_close_cancels_in_flight_async_and_sync_handler_and_hook() -> None:
    """Closing a Run cancels in-flight async attempts and sync CallGroup calls."""
    # 1. Async handler blocked on session.new_page()
    a_retained: list[AsyncCrawlContext[_DispatchPayload]] = []
    a_crawl = AsyncCrawl()
    a_lbl = a_crawl.label("item", payload=_DispatchPayload)

    @a_crawl.handle(a_lbl)
    async def _a_block(ctx: AsyncCrawlContext[_DispatchPayload]) -> None:
        a_retained.append(ctx)
        await ctx.page.session.new_page()

    del _a_block
    a_engine = _ScriptedAttemptEngine(
        [_handler_dispatch("h-stall", label="item")],
        stall_methods={"session.new_page"},
    )
    async with await async_connect_over(a_engine) as fh:
        a_run = await fh.start_crawl(
            a_crawl,
            seeds=[seed("https://shop.test/s", a_lbl, _DispatchPayload(tag="t1"))],
        )
        await a_engine.stalled_received.wait()
        await a_run.close()

    assert a_engine.replies["h-stall"]["error"]["data"]["code"] == "closed"
    with pytest.raises(AttemptEndedError) as a_ended:
        a_retained[0].skip("after close")
    assert a_ended.value.details["reason"] == "run_closed"

    # 2. Sync handler blocked on worker thread calling session.new_page()
    s_retained: list[CrawlContext[_DispatchPayload]] = []
    s_caught: list[str] = []
    s_crawl = Crawl()
    s_lbl = s_crawl.label("item", payload=_DispatchPayload)

    @s_crawl.handle(s_lbl)
    def _s_block(ctx: CrawlContext[_DispatchPayload]) -> None:
        s_retained.append(ctx)
        try:
            ctx.page.session.new_page()
        except ClosedError as exc:
            s_caught.append(exc.code)
            raise

    del _s_block
    s_engine = _ScriptedAttemptEngine(
        [_handler_dispatch("h-stall-sync", label="item")],
        stall_methods={"session.new_page"},
    )
    with connect_over(s_engine) as fh:
        s_run = fh.start_crawl(
            s_crawl,
            seeds=[seed("https://shop.test/s", s_lbl, _DispatchPayload(tag="t1"))],
        )
        assert s_engine.stalled_thread_event.wait(timeout=5.0)
        s_run.close()

    assert s_caught == ["closed"]
    assert s_engine.replies["h-stall-sync"]["error"]["data"]["code"] == "closed"
    with pytest.raises(AttemptEndedError) as s_ended:
        s_retained[0].skip("after close")
    assert s_ended.value.details["reason"] == "run_closed"

    # 3. Sync page Hook blocked on worker thread calling session.new_page()
    hook_caught: list[str] = []
    h_crawl = Crawl()
    h_lbl = h_crawl.label("item", payload=_DispatchPayload)

    @h_crawl.page_ready(labels=[h_lbl], name="pr_stall")
    def _s_hook_block(ctx: PageHookContext[_DispatchPayload]) -> None:
        try:
            ctx.page.session.new_page()
        except ClosedError as exc:
            hook_caught.append(exc.code)
            raise

    @h_crawl.handle(h_lbl)
    def _h_noop(ctx: object) -> None:
        del ctx

    del _s_hook_block, _h_noop
    h_engine = _ScriptedAttemptEngine(
        [
            _hook_dispatch(
                "k-stall-sync", hook="pr_stall", stage="page_ready", with_page=True
            )
        ],
        stall_methods={"session.new_page"},
    )
    with connect_over(h_engine) as fh:
        h_run = fh.start_crawl(
            h_crawl,
            seeds=[seed("https://shop.test/s", h_lbl, _DispatchPayload(tag="t1"))],
        )
        assert h_engine.stalled_thread_event.wait(timeout=5.0)
        h_run.close()

    assert hook_caught == ["closed"]
    assert h_engine.replies["k-stall-sync"]["error"]["data"]["code"] == "closed"


def test_run_close_prevents_sync_commit_on_swallowed_close_and_non_sdk_blocking() -> (
    None
):
    """Sync handlers and Hooks cancelled by `run.close()` reply `closed`."""
    # 1. Sync handler swallows ClosedError from CallGroup.cancel() and returns.
    swallow_retained: list[CrawlContext[_DispatchPayload]] = []
    swallow_crawl = Crawl()
    swallow_lbl = swallow_crawl.label("item", payload=_DispatchPayload)

    @swallow_crawl.handle(swallow_lbl)
    def _swallow_handler(ctx: CrawlContext[_DispatchPayload]) -> None:
        swallow_retained.append(ctx)
        try:
            ctx.page.session.new_page()
        except ClosedError:
            return

    del _swallow_handler
    swallow_engine = _ScriptedAttemptEngine(
        [_handler_dispatch("h-swallow-close", label="item")],
        stall_methods={"session.new_page"},
    )
    with connect_over(swallow_engine) as fh:
        run = fh.start_crawl(
            swallow_crawl,
            seeds=[
                seed("https://shop.test/s", swallow_lbl, _DispatchPayload(tag="t1"))
            ],
        )
        assert swallow_engine.stalled_thread_event.wait(timeout=5.0)
        run.close()

    assert "result" not in swallow_engine.replies["h-swallow-close"]
    assert (
        swallow_engine.replies["h-swallow-close"]["error"]["data"]["code"] == "closed"
    )
    with pytest.raises(AttemptEndedError) as swallow_ended:
        swallow_retained[0].skip("after close")
    assert swallow_ended.value.details["reason"] == "run_closed"

    # 2. Sync handler blocks on non-SDK work during run.close() and then returns.
    # A paired sentinel handler blocked on session.new_page() releases the event
    # only once run.close() has cancelled every in-flight attempt.
    blocking_entered = threading.Event()
    release_blocking = threading.Event()
    blocking_retained: list[CrawlContext[_DispatchPayload]] = []
    blocking_crawl = Crawl()
    blocking_lbl = blocking_crawl.label("item", payload=_DispatchPayload)

    @blocking_crawl.handle(blocking_lbl)
    def _blocking_handler(ctx: CrawlContext[_DispatchPayload]) -> None:
        if ctx.request.payload.tag == "sentinel":
            try:
                ctx.page.session.new_page()
            except ClosedError:
                release_blocking.set()
                raise
            return
        blocking_retained.append(ctx)
        blocking_entered.set()
        assert release_blocking.wait(timeout=5.0)

    del _blocking_handler
    blocking_engine = _ScriptedAttemptEngine(
        [
            _handler_dispatch("h-sentinel", label="item", tag="sentinel"),
            _handler_dispatch("h-non-sdk-block", label="item", tag="blocking"),
        ],
        stall_methods={"session.new_page"},
    )
    with connect_over(blocking_engine) as fh:
        run = fh.start_crawl(
            blocking_crawl,
            seeds=[
                seed(
                    "https://shop.test/s",
                    blocking_lbl,
                    _DispatchPayload(tag="sentinel"),
                )
            ],
        )
        assert blocking_engine.stalled_thread_event.wait(timeout=5.0)
        assert blocking_entered.wait(timeout=5.0)
        run.close()

    assert "result" not in blocking_engine.replies["h-non-sdk-block"]
    assert (
        blocking_engine.replies["h-non-sdk-block"]["error"]["data"]["code"] == "closed"
    )
    with pytest.raises(AttemptEndedError) as blocking_ended:
        blocking_retained[0].skip("after close")
    assert blocking_ended.value.details["reason"] == "run_closed"

    # 3. Sync Hook swallows ClosedError from CallGroup.cancel() and returns.
    hook_crawl = Crawl()
    hook_lbl = hook_crawl.label("item", payload=_DispatchPayload)

    @hook_crawl.page_ready(labels=[hook_lbl], name="pr_swallow")
    def _swallow_hook(ctx: PageHookContext[_DispatchPayload]) -> None:
        try:
            ctx.page.session.new_page()
        except ClosedError:
            return

    @hook_crawl.handle(hook_lbl)
    def _swallow_hook_noop(ctx: object) -> None:
        del ctx

    del _swallow_hook, _swallow_hook_noop
    hook_engine = _ScriptedAttemptEngine(
        [
            _hook_dispatch(
                "k-swallow-close",
                hook="pr_swallow",
                stage="page_ready",
                with_page=True,
            )
        ],
        stall_methods={"session.new_page"},
    )
    with connect_over(hook_engine) as fh:
        run = fh.start_crawl(
            hook_crawl,
            seeds=[seed("https://shop.test/s", hook_lbl, _DispatchPayload(tag="t1"))],
        )
        assert hook_engine.stalled_thread_event.wait(timeout=5.0)
        run.close()

    assert "result" not in hook_engine.replies["k-swallow-close"]
    assert hook_engine.replies["k-swallow-close"]["error"]["data"]["code"] == "closed"


class _EphemeralEngine(ByteStream):
    """In-memory engine simulating `crawl.run_handler` and `crawl.run_hook`."""

    def __init__(self) -> None:
        self._tx, self._rx = anyio.create_memory_object_stream[bytes](64)
        self._buf = bytearray()
        self._pending_rpc_id: object | None = None
        self._pending_kind: str | None = None
        self._pending_stage: str | None = None
        self.observed_replies: list[dict[str, Any]] = []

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
            frame = cast("dict[str, Any]", json.loads(raw.decode("utf-8")))
            await self._handle(frame)

    async def _handle(self, frame: dict[str, Any]) -> None:
        method = frame.get("method")
        req_id = frame.get("id")
        if method is None:
            self.observed_replies.append(frame)
            rpc_id = self._pending_rpc_id
            kind = self._pending_kind
            stage = self._pending_stage
            self._pending_rpc_id = None
            self._pending_kind = None
            self._pending_stage = None
            usage = {
                "requests": 1,
                "responses": 1,
                "bytes_in": 0,
                "bytes_out": 0,
            }
            if kind == "handler":
                if "result" in frame and "skipped" in frame["result"]:
                    ended: dict[str, object] = {
                        "kind": "skipped",
                        "reason": "handler",
                        "message": frame["result"]["skipped"]["message"],
                    }
                elif "error" in frame:
                    code = frame["error"]["data"]["code"]
                    if code == "retry_requested":
                        ended = {
                            "kind": "retry_requested",
                            "message": frame["error"]["data"]["message"],
                        }
                    else:
                        ended = {
                            "kind": "failed",
                            "error": {
                                "code": code,
                                "message": frame["error"]["message"],
                            },
                        }
                else:
                    ended = {"kind": "returned"}
                await self._emit(
                    {
                        "jsonrpc": "2.0",
                        "id": rpc_id,
                        "result": {"ended": ended, "tier": "http", "usage": usage},
                    }
                )
            elif kind == "hook":
                if "result" in frame and "ending" in frame["result"]:
                    hook_ending = frame["result"]["ending"]
                    if hook_ending["kind"] == "block":
                        h_ended: dict[str, object] = {
                            "kind": "blocked",
                            "cause": hook_ending["cause"],
                            "message": hook_ending.get("message"),
                        }
                    else:
                        h_ended = {"kind": "dropped", "reason": hook_ending["reason"]}
                else:
                    h_ended = {"kind": "answered"}
                await self._emit(
                    {
                        "jsonrpc": "2.0",
                        "id": rpc_id,
                        "result": {
                            "ended": h_ended,
                            "stage": stage or "before_request",
                            "tier": "http",
                            "usage": usage,
                        },
                    }
                )
            return
        params = cast("dict[str, Any]", frame.get("params") or {})
        if method == "hello":
            await self._emit(
                {
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {
                        "protocol_version": "0.1",
                        "product": "foxhound",
                        "product_version": "0.0.0",
                        "engine_instance": "01J0000000000000000005134",
                        "resolved_settings": [],
                    },
                }
            )
            return
        if method == "bye":
            await self._emit({"jsonrpc": "2.0", "id": req_id, "result": {}})
            await self._tx.aclose()
            return
        if method == "crawl.run_handler":
            self._pending_rpc_id = req_id
            self._pending_kind = "handler"
            ephemeral_id = str(params["request_id"])
            await self._emit(
                {
                    "jsonrpc": "2.0",
                    "id": f"srv-{ephemeral_id}",
                    "method": "crawl_request.handle",
                    "params": {
                        "run_id": f"eph-{ephemeral_id}",
                        "crawl_request": {
                            "id": ephemeral_id,
                            "url": params["url"],
                            "label": params["label"],
                            "method": "GET",
                            "payload": params.get("payload"),
                            "depth": 0,
                        },
                        "attempt": 1,
                        "lease_epoch": 1,
                        "page_id": "page-eph",
                        "session": {
                            "id": "session-eph",
                            "proxy_tier": "none",
                            "revalidate": False,
                        },
                        "tier": "http",
                    },
                }
            )
            return
        if method == "crawl.run_hook":
            self._pending_rpc_id = req_id
            self._pending_kind = "hook"
            ephemeral_id = str(params["request_id"])
            hook_name = str(params["hook"])
            stage = "before_request"
            raw_hooks = cast("list[dict[str, Any]]", params.get("hooks") or [])
            for declared in raw_hooks:
                if declared.get("name") == hook_name:
                    stage = str(declared["stage"])
                    break
            self._pending_stage = stage
            hook_params: dict[str, object] = {
                "run_id": f"eph-{ephemeral_id}",
                "hook": hook_name,
                "stage": stage,
                "crawl_request": {
                    "id": ephemeral_id,
                    "url": params["url"],
                    "label": params["label"],
                    "method": "GET",
                    "payload": params.get("payload"),
                    "depth": 0,
                },
                "attempt": 1,
                "lease_epoch": 1,
                "tier": "http",
            }
            if stage == "after_response":
                hook_params["page"] = {"page_id": "p-eph", "session_id": "s-eph"}
            if stage == "before_record_commit":
                hook_params["record"] = {
                    "dataset": params["dataset"],
                    "data": params["record"],
                }
            await self._emit(
                {
                    "jsonrpc": "2.0",
                    "id": f"srv-{ephemeral_id}",
                    "method": "crawl_hook.handle",
                    "params": hook_params,
                }
            )
            return

    async def send_eof(self) -> None:
        await self._tx.aclose()

    async def aclose(self) -> None:
        await self._tx.aclose()
        await self._rx.aclose()


@pytest.mark.anyio
async def test_ephemeral_run_handler_and_run_hook_parity(tmp_path: Path) -> None:
    """`AsyncTestEngine` (asyncio + Trio) and `TestEngine` ephemeral dispatch match."""
    a_crawl = AsyncCrawl()
    a_lbl = a_crawl.label("item", payload=_DispatchPayload)
    a_ds = a_crawl.dataset("items", schema=_DispatchRecord)

    @a_crawl.handle(a_lbl)
    async def _a_handler(ctx: AsyncCrawlContext[_DispatchPayload]) -> None:
        if ctx.request.payload.tag == "skip":
            ctx.skip("eph-skip")
        if ctx.request.payload.tag == "retry":
            ctx.retry("eph-retry")

    @a_crawl.before_request(labels=[a_lbl], name="br")
    async def _a_br(
        ctx: AsyncBeforeRequestContext[_DispatchPayload],
    ) -> RequestChange:
        del ctx
        return {"headers": {"X-Eph": "1"}}

    @a_crawl.after_response(labels=[a_lbl], name="ar")
    async def _a_ar(ctx: AsyncAfterResponseContext[_DispatchPayload]) -> None:
        ctx.block("captcha", "eph-block")

    @a_crawl.before_record_commit(datasets=[a_ds], name="brc")
    async def _a_brc(ctx: AsyncBeforeRecordCommitContext[_DispatchRecord]) -> None:
        ctx.drop("eph-drop")

    del _a_handler, _a_br, _a_ar, _a_brc

    a_stream = _EphemeralEngine()
    async with await async_connect_over(a_stream) as a_fh:
        a_te = AsyncTestEngine(a_fh, str(tmp_path))
        a_ok = await a_te.run_handler(
            a_crawl,
            a_lbl,
            url="https://shop.test/1",
            payload=_DispatchPayload(tag="ok"),
            response=SavedResponse(body="hi"),
        )
        a_skip = await a_te.run_handler(
            a_crawl,
            a_lbl,
            url="https://shop.test/2",
            payload=_DispatchPayload(tag="skip"),
            response=SavedResponse(body="hi"),
        )
        a_retry = await a_te.run_handler(
            a_crawl,
            a_lbl,
            url="https://shop.test/3",
            payload=_DispatchPayload(tag="retry"),
            response=SavedResponse(body="hi"),
        )
        a_h_br = await a_te.run_hook(
            a_crawl,
            "br",
            url="https://shop.test/4",
            label=a_lbl,
            payload=_DispatchPayload(tag="ok"),
        )
        a_h_ar = await a_te.run_hook(
            a_crawl,
            "ar",
            url="https://shop.test/5",
            label=a_lbl,
            payload=_DispatchPayload(tag="ok"),
        )
        a_h_brc = await a_te.run_hook(
            a_crawl,
            "brc",
            url="https://shop.test/6",
            label=a_lbl,
            payload=_DispatchPayload(tag="ok"),
            dataset=a_ds,
            record=_DispatchRecord(sku="s1", price=5),
        )

    s_crawl = Crawl()
    s_lbl = s_crawl.label("item", payload=_DispatchPayload)
    s_ds = s_crawl.dataset("items", schema=_DispatchRecord)

    @s_crawl.handle(s_lbl)
    def _s_handler(ctx: CrawlContext[_DispatchPayload]) -> None:
        if ctx.request.payload.tag == "skip":
            ctx.skip("eph-skip")
        if ctx.request.payload.tag == "retry":
            ctx.retry("eph-retry")

    @s_crawl.before_request(labels=[s_lbl], name="br")
    def _s_br(ctx: BeforeRequestContext[_DispatchPayload]) -> RequestChange:
        del ctx
        return {"headers": {"X-Eph": "1"}}

    @s_crawl.after_response(labels=[s_lbl], name="ar")
    def _s_ar(ctx: AfterResponseContext[_DispatchPayload]) -> None:
        ctx.block("captcha", "eph-block")

    @s_crawl.before_record_commit(datasets=[s_ds], name="brc")
    def _s_brc(ctx: BeforeRecordCommitContext[_DispatchRecord]) -> None:
        ctx.drop("eph-drop")

    del _s_handler, _s_br, _s_ar, _s_brc

    s_stream = _EphemeralEngine()
    with connect_over(s_stream) as s_fh:
        s_te = TestEngine(s_fh, str(tmp_path))
        s_ok = s_te.run_handler(
            s_crawl,
            s_lbl,
            url="https://shop.test/1",
            payload=_DispatchPayload(tag="ok"),
            response=SavedResponse(body="hi"),
        )
        s_skip = s_te.run_handler(
            s_crawl,
            s_lbl,
            url="https://shop.test/2",
            payload=_DispatchPayload(tag="skip"),
            response=SavedResponse(body="hi"),
        )
        s_retry = s_te.run_handler(
            s_crawl,
            s_lbl,
            url="https://shop.test/3",
            payload=_DispatchPayload(tag="retry"),
            response=SavedResponse(body="hi"),
        )
        s_h_br = s_te.run_hook(
            s_crawl,
            "br",
            url="https://shop.test/4",
            label=s_lbl,
            payload=_DispatchPayload(tag="ok"),
        )
        s_h_ar = s_te.run_hook(
            s_crawl,
            "ar",
            url="https://shop.test/5",
            label=s_lbl,
            payload=_DispatchPayload(tag="ok"),
        )
        s_h_brc = s_te.run_hook(
            s_crawl,
            "brc",
            url="https://shop.test/6",
            label=s_lbl,
            payload=_DispatchPayload(tag="ok"),
            dataset=s_ds,
            record=_DispatchRecord(sku="s1", price=5),
        )

    assert (
        [
            a_ok.ended.kind,
            a_skip.ended.kind,
            a_retry.ended.kind,
            a_h_br.ended.kind,
            a_h_ar.ended.kind,
            a_h_brc.ended.kind,
        ]
        == [
            s_ok.ended.kind,
            s_skip.ended.kind,
            s_retry.ended.kind,
            s_h_br.ended.kind,
            s_h_ar.ended.kind,
            s_h_brc.ended.kind,
        ]
        == [
            "returned",
            "skipped",
            "retry_requested",
            "answered",
            "blocked",
            "dropped",
        ]
    )


def test_sync_crawl_run_and_async_crawl_run_gc_without_registry_cycle() -> None:
    """Registering threaded attempt host in WeakKeyDictionary leaks zero Runs."""

    class _StubConnection:
        def serve(self, _method: str, _handler: object) -> None:
            pass

    crawl = Crawl()
    connection = cast("ClientConnection", _StubConnection())
    crawls = CrawlRuns(connection)
    started = RunStarted(
        run_id=RunId("run-gc-sync-check"),
        started_as=StartedAs.new,
        lifecycle=Lifecycle.running,
        needs=Product.foxhound,
    )
    loop = PrivateLoop()
    try:

        def _make_refs() -> tuple[weakref.ref[AsyncCrawlRun], weakref.ref[CrawlRun]]:
            async_run = AsyncCrawlRun(
                connection,
                started,
                crawl,
                crawls,
                seeds=[],
                detached=True,
                hold=False,
            )
            sync_run = CrawlRun(loop, async_run)
            return weakref.ref(async_run), weakref.ref(sync_run)

        async_ref, sync_ref = _make_refs()
        gc.collect()
        gc.collect()
        assert sync_ref() is None, "CrawlRun leaked after frame exit + gc.collect()"
        assert async_ref() is None, (
            "AsyncCrawlRun leaked via threaded registry after frame exit + gc.collect()"
        )
    finally:
        loop.stop()


def test_crawl_run_reexports_handler_failed_contract() -> None:
    """`goodfetch_foxhound.crawl_run.handler_failed` stays accessible with details."""
    try:
        msg = "boom-detail"
        raise KeyError(msg)
    except KeyError as exc:
        err = crawl_run_handler_failed("product", exc)

    assert err.code == "handler_failed"
    assert "KeyError" in str(err)
    assert err.details["exception_type"] == "KeyError"
    assert "boom-detail" in str(err.details["exception_message"])
    assert err.details["exception_stack"]

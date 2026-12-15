"""Unit tests for Python Crawl Hooks in code (ADR 0104; stories 11-1041..1045)."""

from __future__ import annotations

import json
import time
from typing import Any, cast

import anyio
import pytest
from anyio.abc import ByteStream
from goodfetch_collie.testing import async_connect_over as collie_async_connect_over
from goodfetch_collie_client.generated.errors import (
    HookDuplicateError,
    HookFailedError,
    NavigationFailedError,
    SettingInvalidError,
)
from goodfetch_collie_client.generated.models import SessionId
from goodfetch_collie_client.raw_call import carried_id
from goodfetch_foxhound import (
    AfterResponseContext,
    AsyncAfterResponseContext,
    AsyncBeforeRecordCommitContext,
    AsyncBeforeRequestContext,
    AsyncCrawl,
    AsyncPageHookContext,
    BeforeRecordCommitContext,
    BeforeRequestContext,
    Crawl,
    PageHookContext,
    RequestChange,
    seed,
)
from goodfetch_foxhound.crawl import crawl_hooks
from goodfetch_foxhound.generated.errors import (
    DatasetUnknownError,
    HookIneffectiveError,
    LabelUnknownError,
)
from goodfetch_foxhound.testing import async_connect_over, connect_over
from goodfetch_test_support import PlayedMessage, protocol_counts
from pydantic import BaseModel


class BookPayload(BaseModel):
    """Typed Payload for book pages."""

    shelf: int


class BookRecord(BaseModel):
    """Typed Record for titles Dataset."""

    title: str


class _ScriptedHookStream(ByteStream):
    """In-memory ByteStream delivering 6 stage Hook calls on crawl.start."""

    def __init__(self) -> None:
        self._incoming_send, self._incoming_recv = anyio.create_memory_object_stream[
            bytes
        ](64)
        self._buffer = ""
        self.replies: dict[str, object] = {}
        self.all_replied = anyio.Event()
        self.sent_hooks: list[dict[str, object]] = []

    async def send(self, item: bytes) -> None:
        self._buffer += item.decode("utf-8")
        while "\n" in self._buffer:
            line, self._buffer = self._buffer.split("\n", 1)
            if not line.strip():
                continue
            await self._handle_line(line)

    async def _handle_line(self, line: str) -> None:
        msg = cast("dict[str, object]", json.loads(line))
        method = msg.get("method")
        msg_id = msg.get("id")
        if method == "hello":
            await self._emit(
                {
                    "jsonrpc": "2.0",
                    "id": msg_id,
                    "result": {
                        "protocol_version": "0.1",
                        "product": "foxhound",
                        "product_version": "0.0.0",
                        "engine_instance": "01J0000000000000000000000",
                        "resolved_settings": [],
                    },
                }
            )
        elif method == "crawl.start":
            params = cast("dict[str, object]", msg.get("params") or {})
            raw_hooks = params.get("hooks")
            if isinstance(raw_hooks, list):
                hooks_list = cast("list[object]", raw_hooks)
                self.sent_hooks = [cast("dict[str, object]", h) for h in hooks_list]
            await self._emit(
                {
                    "jsonrpc": "2.0",
                    "id": msg_id,
                    "result": {
                        "run_id": "run-py-hooks",
                        "lifecycle": "running",
                        "started_as": "new",
                        "needs": "foxhound",
                        "seeds": [],
                    },
                }
            )
            base: dict[str, object] = {
                "run_id": "run-py-hooks",
                "crawl_request": {
                    "id": "req-1",
                    "url": "https://shop.test/book/1",
                    "label": "book",
                    "method": "GET",
                    "payload": {"shelf": 5},
                    "depth": 0,
                },
                "attempt": 1,
                "lease_epoch": 1,
                "tier": "browser",
            }
            calls: list[dict[str, object]] = [
                {"id": "h1", "hook": "br", "stage": "before_request"},
                {
                    "id": "h2",
                    "hook": "bn",
                    "stage": "before_navigation",
                    "page": {"page_id": "p1", "session_id": "s1"},
                },
                {
                    "id": "h3",
                    "hook": "an",
                    "stage": "after_navigation",
                    "page": {"page_id": "p1", "session_id": "s1"},
                },
                {
                    "id": "h4",
                    "hook": "ar",
                    "stage": "after_response",
                    "page": {"page_id": "p1", "session_id": "s1"},
                    "response": {
                        "url": "https://shop.test/book/1",
                        "status": 200,
                        "status_text": "OK",
                        "headers": {},
                        "request_id": "r1",
                        "from_service_worker": False,
                    },
                },
                {
                    "id": "h5",
                    "hook": "pr",
                    "stage": "page_ready",
                    "page": {"page_id": "p1", "session_id": "s1"},
                },
                {
                    "id": "h6",
                    "hook": "brc",
                    "stage": "before_record_commit",
                    "record": {"dataset": "titles", "data": {"title": "Neuromancer"}},
                },
            ]
            for call in calls:
                cid = call["id"]
                extra = {k: v for k, v in call.items() if k != "id"}
                await self._emit(
                    {
                        "jsonrpc": "2.0",
                        "id": cid,
                        "method": "crawl_hook.handle",
                        "params": {**base, **extra},
                    }
                )
        elif method == "run.abort":
            await self._emit(
                {
                    "jsonrpc": "2.0",
                    "id": msg_id,
                    "result": {"run_id": "run-py-hooks", "lifecycle": "stopped"},
                }
            )
        elif method == "shutdown":
            await self._emit({"jsonrpc": "2.0", "id": msg_id, "result": {}})
            await self._incoming_send.aclose()
        elif isinstance(msg_id, str) and msg_id.startswith("h"):
            self.replies[msg_id] = msg.get("result")
            if len(self.replies) == 6:
                self.all_replied.set()

    async def receive(self, max_bytes: int = 65536) -> bytes:
        del max_bytes
        return await self._incoming_recv.receive()

    async def send_eof(self) -> None:
        await self._incoming_send.aclose()

    async def aclose(self) -> None:
        await self._incoming_send.aclose()
        await self._incoming_recv.aclose()

    async def _emit(self, payload: dict[str, object]) -> None:
        await self._incoming_send.send((json.dumps(payload) + "\n").encode("utf-8"))


@pytest.mark.covers("story:11-1041", "story:11-1045")
def test_immediate_hook_declaration_checks_and_decorator_identity() -> None:
    """Decorators return fn unchanged; empty/foreign/duplicate fail with no I/O."""
    crawl = Crawl()
    other = Crawl()
    book = crawl.label("book", payload=BookPayload)
    foreign_label = other.label("foreign")
    titles = crawl.dataset("titles", schema=BookRecord)
    foreign_ds = other.dataset("other_titles")

    # Empty labels -> HookIneffectiveError immediately
    with pytest.raises(HookIneffectiveError) as empty_lbl:

        @crawl.before_request(labels=[])
        def _empty_labels(ctx: BeforeRequestContext[object]) -> None:
            del ctx

    assert empty_lbl.value.details["stage"] == "before_request"

    # Empty datasets -> HookIneffectiveError immediately
    with pytest.raises(HookIneffectiveError) as empty_ds:

        @crawl.before_record_commit(datasets=[])
        def _empty_datasets(ctx: BeforeRecordCommitContext[object]) -> None:
            del ctx

    assert empty_ds.value.details["stage"] == "before_record_commit"

    # Foreign Label -> LabelUnknownError immediately
    with pytest.raises(LabelUnknownError):

        @crawl.before_request(labels=[foreign_label])
        def _foreign_lbl(ctx: BeforeRequestContext[None]) -> None:
            del ctx

    # Foreign Dataset -> DatasetUnknownError immediately
    with pytest.raises(DatasetUnknownError):

        @crawl.before_record_commit(datasets=[foreign_ds])
        def _foreign_ds(ctx: BeforeRecordCommitContext[Any]) -> None:
            del ctx

    # Decorator returns the function unchanged and defaults name to __qualname__
    def add_token(ctx: BeforeRequestContext[BookPayload]) -> None:
        del ctx

    returned = crawl.before_request(labels=[book])(add_token)
    assert returned is add_token

    # Duplicate name across stages -> HookDuplicateError immediately
    with pytest.raises(HookDuplicateError) as dup:
        crawl.after_response(name=add_token.__qualname__)(lambda _ctx: None)
    assert dup.value.details == {
        "hook": add_token.__qualname__,
        "stage": "after_response",
    }

    # Lambda gets `stage#position` (position 2 at before_request)
    def _ignore(_ctx: object) -> None:
        return None

    lam = crawl.before_request(labels=[book])(lambda ctx: _ignore(ctx))
    assert lam.__name__ == "<lambda>"
    with pytest.raises(HookDuplicateError):
        crawl.after_response(name="before_request#2")(lambda ctx: _ignore(ctx))

    # All six stages appear in declaration order
    crawl.after_response(name="ar")(lambda ctx: _ignore(ctx))
    crawl.before_navigation(labels=[book], name="bn")(lambda ctx: _ignore(ctx))
    crawl.after_navigation(labels=[book], name="an")(lambda ctx: _ignore(ctx))
    crawl.page_ready(name="pr")(lambda ctx: _ignore(ctx))
    crawl.before_record_commit(datasets=[titles], labels=[book], name="brc")(
        lambda ctx: _ignore(ctx)
    )

    hooks = [(h.name, h.stage, h.labels, h.datasets) for h in crawl_hooks(crawl)]
    assert hooks == [
        (add_token.__qualname__, "before_request", ["book"], None),
        ("before_request#2", "before_request", ["book"], None),
        ("ar", "after_response", None, None),
        ("bn", "before_navigation", ["book"], None),
        ("an", "after_navigation", ["book"], None),
        ("pr", "page_ready", None, None),
        ("brc", "before_record_commit", ["book"], ["titles"]),
    ]


@pytest.mark.covers("story:11-1041", "story:11-1042")
@pytest.mark.anyio
async def test_async_crawl_dispatches_all_six_hook_stages() -> None:
    """AsyncCrawl serves crawl_hook.handle for all six stages with typed contexts."""
    seen: list[str] = []
    crawl = AsyncCrawl()
    book = crawl.label("book", payload=BookPayload)
    titles = crawl.dataset("titles", schema=BookRecord)

    @crawl.before_request(labels=[book], name="br")
    async def br(ctx: AsyncBeforeRequestContext[BookPayload]) -> None:
        seen.append(
            f"before_request:{ctx.request.payload.shelf}:{ctx.tier()}:{ctx.previous_error}"
        )

    @crawl.before_navigation(labels=[book], name="bn")
    async def bn(ctx: AsyncPageHookContext[BookPayload]) -> None:
        sid = carried_id(ctx.page.session)
        assert isinstance(sid, SessionId)
        seen.append(
            f"before_navigation:{ctx.stage}:{ctx.request.payload.shelf}:{sid.root}"
        )

    @crawl.after_navigation(labels=[book], name="an")
    async def an(ctx: AsyncPageHookContext[BookPayload]) -> None:
        sid = carried_id(ctx.page.session)
        assert isinstance(sid, SessionId)
        seen.append(f"after_navigation:{ctx.stage}:{sid.root}")

    @crawl.after_response(labels=[book], name="ar")
    async def ar(ctx: AsyncAfterResponseContext[BookPayload]) -> None:
        seen.append(f"after_response:{ctx.response.status}")

    @crawl.page_ready(labels=[book], name="pr")
    async def pr(ctx: AsyncPageHookContext[BookPayload]) -> None:
        sid = carried_id(ctx.page.session)
        assert isinstance(sid, SessionId)
        seen.append(f"page_ready:{ctx.stage}:{sid.root}")

    @crawl.before_record_commit(datasets=[titles], labels=[book], name="brc")
    async def brc(ctx: AsyncBeforeRecordCommitContext[BookRecord]) -> None:
        seen.append(f"before_record_commit:{ctx.dataset}:{ctx.record.title}")

    @crawl.handle(book)
    async def _handle(ctx: object) -> None:
        del ctx

    del br, bn, an, ar, pr, brc, _handle

    stream = _ScriptedHookStream()
    async with await async_connect_over(stream) as foxhound:
        run = await foxhound.start_crawl(
            crawl, seeds=[seed("https://shop.test/book/1", book, BookPayload(shelf=5))]
        )
        await stream.all_replied.wait()
        await run.close()

    assert len(stream.sent_hooks) == 6
    assert len(stream.replies) == 6
    assert seen == [
        "before_request:5:browser:None",
        "before_navigation:before_navigation:5:s1",
        "after_navigation:after_navigation:s1",
        "after_response:200",
        "page_ready:page_ready:s1",
        "before_record_commit:titles:Neuromancer",
    ]


@pytest.mark.covers("story:11-1041", "story:11-1042")
def test_sync_crawl_dispatches_all_six_hook_stages() -> None:
    """Sync Crawl serves crawl_hook.handle on worker threads across all six stages."""
    seen: list[str] = []
    crawl = Crawl()
    book = crawl.label("book", payload=BookPayload)
    titles = crawl.dataset("titles", schema=BookRecord)

    @crawl.before_request(labels=[book], name="br")
    def br(ctx: BeforeRequestContext[BookPayload]) -> None:
        seen.append(f"before_request:{ctx.request.payload.shelf}:{ctx.tier()}")

    @crawl.before_navigation(labels=[book], name="bn")
    def bn(ctx: PageHookContext[BookPayload]) -> None:
        sid = carried_id(ctx.page.session)
        assert isinstance(sid, SessionId)
        seen.append(f"before_navigation:{ctx.stage}:{sid.root}")

    @crawl.after_navigation(labels=[book], name="an")
    def an(ctx: PageHookContext[BookPayload]) -> None:
        sid = carried_id(ctx.page.session)
        assert isinstance(sid, SessionId)
        seen.append(f"after_navigation:{ctx.stage}:{sid.root}")

    @crawl.after_response(labels=[book], name="ar")
    def ar(ctx: AfterResponseContext[BookPayload]) -> None:
        seen.append(f"after_response:{ctx.response.status}")

    @crawl.page_ready(labels=[book], name="pr")
    def pr(ctx: PageHookContext[BookPayload]) -> None:
        sid = carried_id(ctx.page.session)
        assert isinstance(sid, SessionId)
        seen.append(f"page_ready:{ctx.stage}:{sid.root}")

    @crawl.before_record_commit(datasets=[titles], labels=[book], name="brc")
    def brc(ctx: BeforeRecordCommitContext[BookRecord]) -> None:
        seen.append(f"before_record_commit:{ctx.dataset}:{ctx.record.title}")

    @crawl.handle(book)
    def _handle(ctx: object) -> None:
        del ctx

    del br, bn, an, ar, pr, brc, _handle

    stream = _ScriptedHookStream()
    with connect_over(stream) as foxhound:
        run = foxhound.start_crawl(
            crawl, seeds=[seed("https://shop.test/book/1", book, BookPayload(shelf=5))]
        )
        deadline = time.monotonic() + 5.0
        while len(stream.replies) < 6 and time.monotonic() < deadline:
            time.sleep(0.01)
        run.close()

    assert len(stream.replies) == 6
    assert set(seen) == {
        "before_request:5:browser",
        "before_navigation:before_navigation:s1",
        "after_navigation:after_navigation:s1",
        "after_response:200",
        "page_ready:page_ready:s1",
        "before_record_commit:titles:Neuromancer",
    }


class _LifecycleHookFailedStream(ByteStream):
    """Scripted stream that fails `run.start` with `hook_failed` (`label: null`)."""

    def __init__(self) -> None:
        self._buf = bytearray()
        self._send, self._recv = anyio.create_memory_object_stream[bytes](64)

    async def receive(self, max_bytes: int = 65536) -> bytes:
        del max_bytes
        try:
            return await self._recv.receive()
        except anyio.EndOfStream as exc:
            raise anyio.EndOfStream from exc

    async def send(self, item: bytes | bytearray | memoryview) -> None:
        self._buf.extend(item)
        while b"\n" in self._buf:
            idx = self._buf.index(b"\n")
            raw = bytes(self._buf[:idx])
            del self._buf[: idx + 1]
            if not raw.strip():
                continue
            msg = cast("dict[str, Any]", json.loads(raw.decode("utf-8")))
            method = msg.get("method")
            msg_id = msg.get("id")
            if method == "hello":
                await self._write(
                    {
                        "jsonrpc": "2.0",
                        "id": msg_id,
                        "result": {
                            "protocol_version": "0.1",
                            "product": "foxhound",
                            "product_version": "0.0.0",
                            "engine_instance": "01J0000000000000000000000",
                            "resolved_settings": [],
                        },
                    }
                )
            elif method == "run.start":
                await self._write(
                    {
                        "jsonrpc": "2.0",
                        "id": msg_id,
                        "error": {
                            "code": -32004,
                            "message": (
                                "The `run_started` Hook `audit` failed with "
                                "RuntimeError: lifecycle boom"
                            ),
                            "data": {
                                "code": "hook_failed",
                                "retryable": True,
                                "stage": "run_started",
                                "hook": "audit",
                                "label": None,
                                "exception_type": "RuntimeError",
                                "exception_message": "lifecycle boom",
                                "exception_stack": "at audit",
                                "wrapped_code": None,
                            },
                        },
                    }
                )
                await self._send.aclose()

    async def _write(self, obj: dict[str, Any]) -> None:
        await self._send.send((json.dumps(obj) + "\n").encode("utf-8"))

    async def send_eof(self) -> None:
        await self._send.aclose()

    async def aclose(self) -> None:
        await self._send.aclose()
        await self._recv.aclose()


class _HookFailureProbeStream(ByteStream):
    """Scripted stream recording wire `error.data` for three failing Hooks."""

    def __init__(self) -> None:
        self._buf = bytearray()
        self._send, self._recv = anyio.create_memory_object_stream[bytes](64)
        self.error_data: dict[str, dict[str, Any]] = {}
        self.all_done = anyio.Event()

    async def receive(self, max_bytes: int = 65536) -> bytes:
        del max_bytes
        try:
            return await self._recv.receive()
        except anyio.EndOfStream as exc:
            raise anyio.EndOfStream from exc

    async def send(self, item: bytes | bytearray | memoryview) -> None:
        self._buf.extend(item)
        while b"\n" in self._buf:
            idx = self._buf.index(b"\n")
            raw = bytes(self._buf[:idx])
            del self._buf[: idx + 1]
            if not raw.strip():
                continue
            msg = cast("dict[str, Any]", json.loads(raw.decode("utf-8")))
            method = msg.get("method")
            msg_id = msg.get("id")
            if method == "hello":
                await self._write(
                    {
                        "jsonrpc": "2.0",
                        "id": msg_id,
                        "result": {
                            "protocol_version": "0.1",
                            "product": "foxhound",
                            "product_version": "0.0.0",
                            "engine_instance": "01J0000000000000000000000",
                            "resolved_settings": [],
                        },
                    }
                )
            elif method == "crawl.start":
                await self._write(
                    {
                        "jsonrpc": "2.0",
                        "id": msg_id,
                        "result": {
                            "run_id": "run-err",
                            "lifecycle": "running",
                            "started_as": "new",
                            "needs": "foxhound",
                            "seeds": [],
                        },
                    }
                )
                base = {
                    "run_id": "run-err",
                    "stage": "before_request",
                    "crawl_request": {
                        "id": "r1",
                        "url": "https://shop.test/1",
                        "label": "page",
                        "method": "GET",
                    },
                    "attempt": 1,
                    "lease_epoch": 1,
                }
                for call_id, hook in [
                    ("e1", "prog"),
                    ("e2", "retryable_gf"),
                    ("e3", "nonretryable_gf"),
                ]:
                    await self._write(
                        {
                            "jsonrpc": "2.0",
                            "id": call_id,
                            "method": "crawl_hook.handle",
                            "params": {**base, "hook": hook},
                        }
                    )
            elif method == "run.abort":
                await self._write(
                    {
                        "jsonrpc": "2.0",
                        "id": msg_id,
                        "result": {"run_id": "run-err", "lifecycle": "stopped"},
                    }
                )
                await self._send.aclose()
            elif isinstance(msg_id, str) and msg_id.startswith("e"):
                err = cast("dict[str, Any]", msg["error"])
                self.error_data[msg_id] = cast("dict[str, Any]", err["data"])
                if len(self.error_data) == 3:
                    self.all_done.set()

    async def _write(self, obj: dict[str, Any]) -> None:
        await self._send.send((json.dumps(obj) + "\n").encode("utf-8"))

    async def send_eof(self) -> None:
        await self._send.aclose()

    async def aclose(self) -> None:
        await self._send.aclose()
        await self._recv.aclose()


class _BeforeRequestCountStream(ByteStream):
    """Scripted stream recording frames for a request through `before_request`."""

    def __init__(self) -> None:
        self._buf = bytearray()
        self._send, self._recv = anyio.create_memory_object_stream[bytes](64)
        self.messages: list[PlayedMessage] = []
        self.handled = anyio.Event()

    async def receive(self, max_bytes: int = 65536) -> bytes:
        del max_bytes
        try:
            return await self._recv.receive()
        except anyio.EndOfStream as exc:
            raise anyio.EndOfStream from exc

    async def send(self, item: bytes | bytearray | memoryview) -> None:
        self._buf.extend(item)
        while b"\n" in self._buf:
            idx = self._buf.index(b"\n")
            raw = bytes(self._buf[:idx])
            del self._buf[: idx + 1]
            if not raw.strip():
                continue
            msg = cast("dict[str, Any]", json.loads(raw.decode("utf-8")))
            self.messages.append(PlayedMessage(from_="client", message=msg))
            method = msg.get("method")
            msg_id = msg.get("id")
            if method == "hello":
                await self._write(
                    {
                        "jsonrpc": "2.0",
                        "id": msg_id,
                        "result": {
                            "protocol_version": "0.1",
                            "product": "foxhound",
                            "product_version": "0.0.0",
                            "engine_instance": "01J0000000000000000000000",
                            "resolved_settings": [],
                        },
                    }
                )
            elif method == "crawl.start":
                await self._write(
                    {
                        "jsonrpc": "2.0",
                        "id": msg_id,
                        "result": {
                            "run_id": "run-cnt",
                            "lifecycle": "running",
                            "started_as": "new",
                            "needs": "foxhound",
                            "seeds": [],
                        },
                    }
                )
                await self._write(
                    {
                        "jsonrpc": "2.0",
                        "id": "h1",
                        "method": "crawl_hook.handle",
                        "params": {
                            "run_id": "run-cnt",
                            "hook": "stamp",
                            "stage": "before_request",
                            "crawl_request": {
                                "id": "r1",
                                "url": "https://shop.test/1",
                                "label": "page",
                                "method": "GET",
                            },
                            "attempt": 1,
                            "lease_epoch": 1,
                        },
                    }
                )
            elif msg_id == "h1":
                await self._write(
                    {
                        "jsonrpc": "2.0",
                        "id": "req1",
                        "method": "crawl_request.handle",
                        "params": {
                            "run_id": "run-cnt",
                            "crawl_request": {
                                "id": "r1",
                                "url": "https://shop.test/1",
                                "label": "page",
                                "method": "GET",
                            },
                            "attempt": 1,
                            "lease_epoch": 1,
                            "tier": "http",
                            "response": {
                                "url": "https://shop.test/1",
                                "status": 200,
                                "status_text": "OK",
                                "headers": {},
                                "request_id": "net1",
                                "from_service_worker": False,
                            },
                        },
                    }
                )
            elif msg_id == "req1":
                self.handled.set()
            elif method == "run.abort":
                await self._write(
                    {
                        "jsonrpc": "2.0",
                        "id": msg_id,
                        "result": {"run_id": "run-cnt", "lifecycle": "stopped"},
                    }
                )
                await self._send.aclose()

    async def _write(self, obj: dict[str, Any]) -> None:
        self.messages.append(PlayedMessage(from_="engine", message=obj))
        await self._send.send((json.dumps(obj) + "\n").encode("utf-8"))

    async def send_eof(self) -> None:
        await self._send.aclose()

    async def aclose(self) -> None:
        await self._send.aclose()
        await self._recv.aclose()


@pytest.mark.covers("story:11-1046")
@pytest.mark.anyio
async def test_hook_failed_from_collie_client_and_wrapped_retryable_flags() -> None:
    """HookFailedError catches from both connections and keeps wrapped retryable."""
    async with collie_async_connect_over(_LifecycleHookFailedStream()) as collie:
        with pytest.raises(HookFailedError) as exc_info:
            await collie.start()
        details = exc_info.value.typed_details
        assert details is not None
        assert details.stage == "run_started"
        assert details.hook == "audit"
        assert details.label is None
        assert details.exception_type == "RuntimeError"
        assert details.exception_message == "lifecycle boom"
        assert details.wrapped_code is None

    async with async_connect_over(_LifecycleHookFailedStream()) as foxhound:
        with pytest.raises(HookFailedError):
            await foxhound.start()

    crawl = AsyncCrawl()
    page = crawl.label("page")

    @crawl.before_request(labels=[page], name="prog")
    async def prog(ctx: AsyncBeforeRequestContext[None]) -> None:
        del ctx
        msg = "py bad input"
        raise ValueError(msg)

    @crawl.before_request(labels=[page], name="retryable_gf")
    async def retryable_gf(ctx: AsyncBeforeRequestContext[None]) -> None:
        del ctx
        raise NavigationFailedError("py net hiccup")

    @crawl.before_request(labels=[page], name="nonretryable_gf")
    async def nonretryable_gf(ctx: AsyncBeforeRequestContext[None]) -> None:
        del ctx
        raise SettingInvalidError("py bad key")

    @crawl.handle(page)
    async def _handle(ctx: object) -> None:
        del ctx

    del prog, retryable_gf, nonretryable_gf, _handle

    stream = _HookFailureProbeStream()
    async with async_connect_over(stream) as fh:
        run = await fh.start_crawl(crawl, seeds=[seed("https://shop.test/1", page)])
        await stream.all_done.wait()
        await run.close()

    assert stream.error_data["e1"]["code"] == "hook_failed"
    assert stream.error_data["e1"]["exception_type"] == "ValueError"
    assert stream.error_data["e1"]["exception_message"] == "py bad input"
    assert stream.error_data["e1"]["wrapped_code"] is None
    assert stream.error_data["e2"]["code"] == "hook_failed"
    assert stream.error_data["e2"]["retryable"] is True
    assert stream.error_data["e2"]["wrapped_code"] == "navigation_failed"
    assert stream.error_data["e3"]["code"] == "hook_failed"
    assert stream.error_data["e3"]["retryable"] is False
    assert stream.error_data["e3"]["wrapped_code"] == "setting_invalid"


@pytest.mark.covers("story:11-1048")
@pytest.mark.anyio
async def test_before_request_hook_protocol_counts() -> None:
    """Counted figure (ADR 0071): protocol counts through a `before_request` Hook."""
    crawl = AsyncCrawl()
    page = crawl.label("page")

    @crawl.before_request(labels=[page], name="stamp")
    async def stamp(ctx: AsyncBeforeRequestContext[None]) -> RequestChange:
        del ctx
        return {"headers": {"X-Hook": "1"}}

    @crawl.handle(page)
    async def _handle(ctx: object) -> None:
        del ctx

    del stamp, _handle

    stream = _BeforeRequestCountStream()
    async with async_connect_over(stream) as fh:
        run = await fh.start_crawl(crawl, seeds=[seed("https://shop.test/1", page)])
        await stream.handled.wait()
        await run.close()

    counts = protocol_counts(stream.messages)
    assert counts["requests"] == ["hello", "crawl.start", "run.abort"]
    assert counts["served"] == ["crawl_hook.handle", "crawl_request.handle"]
    assert counts["answers"] == 3
    assert counts["events"] == 0
    assert counts["replies"] == 2


class _MutableProduct(BaseModel):
    """Non-frozen Pydantic model for in-place mutation tests."""

    sku: str
    price: int


class _HookRegressionProbeStream(ByteStream):
    """Tests in-place record edits, nested HookFailedError, and unknown stages."""

    def __init__(self) -> None:
        self._send, self._recv = anyio.create_memory_object_stream[bytes](64)
        self._buf = ""
        self.results: dict[str, dict[str, Any]] = {}
        self.all_done = anyio.Event()

    async def _push(self, msg: dict[str, object]) -> None:
        await self._send.send((json.dumps(msg) + "\n").encode("utf-8"))

    async def receive(self, max_bytes: int = 65536) -> bytes:
        del max_bytes
        return await self._recv.receive()

    async def send(self, item: bytes) -> None:
        self._buf += item.decode("utf-8")
        while "\n" in self._buf:
            line, self._buf = self._buf.split("\n", 1)
            if not line.strip():
                continue
            msg = json.loads(line)
            method = msg.get("method")
            req_id = msg.get("id")
            if method == "hello":
                await self._push(
                    {
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": {
                            "product": "foxhound",
                            "version": "0.1.0",
                            "protocol_version": "0.1",
                        },
                    }
                )
            elif method == "crawl.start":
                await self._push(
                    {
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": {
                            "run_id": "run-reg",
                            "lifecycle": "running",
                            "started_as": "new",
                            "needs": "foxhound",
                            "seeds": [],
                        },
                    }
                )
                base_req = {
                    "id": "r1",
                    "url": "https://shop.test/1",
                    "label": "page",
                    "method": "GET",
                }
                for cid, hook_name, stage, rec in [
                    (
                        "m-dict",
                        "mutate_dict",
                        "before_record_commit",
                        {"dataset": "raw_items", "data": {"sku": "d1", "price": 10}},
                    ),
                    (
                        "s-dict",
                        "mutate_dict",
                        "before_record_commit",
                        {"dataset": "raw_items", "data": {"sku": "keep", "price": 10}},
                    ),
                    (
                        "m-model",
                        "mutate_model",
                        "before_record_commit",
                        {"dataset": "typed_items", "data": {"sku": "m1", "price": 10}},
                    ),
                    ("h-nest", "rethrow_nested", "before_request", None),
                    ("h-plain", "rethrow_plain", "before_request", None),
                    ("h-unk", "rethrow_plain", "future_stage", None),
                    ("h-nopage-ar", "ar_nopage", "after_response", None),
                    ("h-nopage-pr", "pr_nopage", "page_ready", None),
                ]:
                    params: dict[str, object] = {
                        "run_id": "run-reg",
                        "hook": hook_name,
                        "stage": stage,
                        "crawl_request": base_req,
                        "attempt": 1,
                        "lease_epoch": 1,
                    }
                    if rec is not None:
                        params["record"] = rec
                    await self._push(
                        {
                            "jsonrpc": "2.0",
                            "id": cid,
                            "method": "crawl_hook.handle",
                            "params": params,
                        }
                    )
            elif isinstance(req_id, str) and req_id in {
                "m-dict",
                "s-dict",
                "m-model",
                "h-nest",
                "h-plain",
                "h-unk",
                "h-nopage-ar",
                "h-nopage-pr",
            }:
                self.results[req_id] = msg
                if len(self.results) == 8:
                    self.all_done.set()
            elif method == "run.abort":
                await self._push(
                    {
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": {"run_id": "run-reg", "lifecycle": "stopped"},
                    }
                )
                await self._send.aclose()

    async def send_eof(self) -> None:
        await self._send.aclose()

    async def aclose(self) -> None:
        await self._send.aclose()
        await self._recv.aclose()


@pytest.mark.anyio
async def test_hook_inplace_mutation_nested_hook_failed_and_unknown_stage() -> None:
    """In-place edits survive, HookFailedError keeps wrapped_code, bad stage fails."""
    crawl = AsyncCrawl()
    page = crawl.label("page")
    raw_items = crawl.dataset("raw_items")
    typed_items = crawl.dataset("typed_items", schema=_MutableProduct)

    @crawl.before_record_commit(datasets=[raw_items], name="mutate_dict")
    async def mutate_dict(
        ctx: AsyncBeforeRecordCommitContext[dict[str, Any]],
    ) -> dict[str, Any]:
        if ctx.record["sku"] == "d1":
            ctx.record["price"] = 77
        return ctx.record

    @crawl.before_record_commit(datasets=[typed_items], name="mutate_model")
    async def mutate_model(
        ctx: AsyncBeforeRecordCommitContext[_MutableProduct],
    ) -> _MutableProduct:
        ctx.record.price = 88
        return ctx.record

    @crawl.before_request(labels=[page], name="rethrow_nested")
    async def rethrow_nested(ctx: AsyncBeforeRequestContext[None]) -> None:
        del ctx
        err = HookFailedError(
            "nested boom",
            details={
                "stage": "before_navigation",
                "hook": "inner",
                "label": "page",
                "exception_type": "NavigationFailedError",
                "exception_message": "inner nav",
                "exception_stack": "",
                "wrapped_code": "navigation_failed",
            },
        )
        err.retryable = True
        raise err

    @crawl.before_request(labels=[page], name="rethrow_plain")
    async def rethrow_plain(ctx: AsyncBeforeRequestContext[None]) -> None:
        del ctx
        err = HookFailedError(
            "plain nested",
            details={
                "stage": "before_navigation",
                "hook": "inner_plain",
                "label": "page",
                "exception_type": "ValueError",
                "exception_message": "boom",
                "exception_stack": "",
                "wrapped_code": None,
            },
        )
        err.retryable = True
        raise err

    @crawl.after_response(labels=[page], name="ar_nopage")
    async def ar_nopage(ctx: AsyncAfterResponseContext[None]) -> None:
        del ctx

    @crawl.page_ready(labels=[page], name="pr_nopage")
    async def pr_nopage(ctx: AsyncPageHookContext[None]) -> None:
        del ctx

    @crawl.handle(page)
    async def _handle(ctx: object) -> None:
        del ctx

    del (
        mutate_dict,
        mutate_model,
        rethrow_nested,
        rethrow_plain,
        ar_nopage,
        pr_nopage,
        _handle,
    )

    stream = _HookRegressionProbeStream()
    async with async_connect_over(stream) as fh:
        run = await fh.start_crawl(crawl, seeds=[seed("https://shop.test/1", page)])
        await stream.all_done.wait()
        await run.close()

    assert stream.results["m-dict"]["result"] == {"record": {"sku": "d1", "price": 77}}
    assert stream.results["s-dict"]["result"] == {}
    assert stream.results["m-model"]["result"] == {"record": {"sku": "m1", "price": 88}}
    nest_data = stream.results["h-nest"]["error"]["data"]
    assert nest_data["code"] == "hook_failed"
    assert nest_data["wrapped_code"] == "navigation_failed"
    assert nest_data["retryable"] is True
    plain_data = stream.results["h-plain"]["error"]["data"]
    assert plain_data["code"] == "hook_failed"
    assert plain_data["wrapped_code"] is None
    unk_data = stream.results["h-unk"]["error"]["data"]
    assert unk_data["code"] == "hook_failed"
    assert unk_data["wrapped_code"] == "invalid_params"
    assert unk_data["retryable"] is False
    for nopage_id in ("h-nopage-ar", "h-nopage-pr"):
        nopage_data = stream.results[nopage_id]["error"]["data"]
        assert nopage_data["code"] == "hook_failed"
        assert nopage_data["wrapped_code"] == "invalid_params"
        assert nopage_data["retryable"] is False

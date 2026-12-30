"""An `AsyncCrawl` and a sync `Crawl` on the Scripted engine (ADR 0069).

The program declares its Labels, handlers and Dataset on an `AsyncCrawl`,
starts it on a Connection, and serves the engine's `crawl_request.handle`
requests beside the Connection's tasks, on asyncio and on Trio; a sync
`Crawl`'s handlers run on the Connection's thread pool. The script fails
the test on a message it does not expect and on a step left unused.
TypeScript's `crawl.test.ts` is its twin.
"""

from __future__ import annotations

import contextlib
import json
import math
import threading
from datetime import timedelta
from typing import TYPE_CHECKING, cast

import anyio
import anyio.from_thread
import pytest
from anyio.abc import ByteStream
from goodfetch_collie_client.generated.errors import (
    ClosedError,
    DeadlineExceededError,
    SettingInvalidError,
)
from goodfetch_collie_client.generated.models import (
    PageField,
    UrlMatcher,
)
from goodfetch_collie_client.portal import THREAD_NAME
from goodfetch_foxhound import (
    AbortedDiscoveryRequest,
    AsyncCrawl,
    AsyncCrawlContext,
    Crawl,
    CrawlContext,
    DiscoveryClickRefusal,
    EnqueuedLinksByClickingElements,
    seed,
)
from goodfetch_foxhound.crawl_run import handler_failed
from goodfetch_foxhound.generated.errors import (
    BrowserRequiredError,
    LabelUnknownError,
    PayloadInvalidError,
)
from goodfetch_foxhound.testing import async_connect_over, connect_over
from goodfetch_test_support import Finished, play_script, protocol_counts

if TYPE_CHECKING:
    from collections.abc import Sequence
    from pathlib import Path

    from anyio.lowlevel import EventLoopToken
    from goodfetch_collie_client.connection import ClientConnection
    from goodfetch_collie_client.generated.handles import AsyncSession, Session
    from goodfetch_collie_client.generated.models import PageRead
    from goodfetch_collie_client.json_values import JSONObject
    from goodfetch_collie_client.schema import JSONSchema
    from goodfetch_foxhound.generated.models import DatasetRecord, EnqueuedLinks

WAIT_SECONDS = 10.0
"""How long a test waits for its handler to start reading."""


def _field(field: object) -> PageField:
    return PageField.model_validate(field)


def _css(selector: str, attribute: str | None = None) -> PageField:
    """The field reading the first element `selector` matches, or its `attribute`."""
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
"""What the listing's handler reads: the link of each product."""
PRODUCT_FIELDS = {
    "id": _css("span.id"),
    "name": _css("h1.name"),
    "price": _css("span.price", "data-price"),
}
"""What the product's handler reads, the fields of its Record."""
EXPECTED_RECORDS = [{"id": "P-0001", "name": "Blue kettle", "price": "12.34"}]
"""The Records `two-page-types.json`'s crawl commits."""


def _text(read: PageRead, field: str) -> str:
    value = read.values[field]
    if not isinstance(value, str):
        message = f"the page gave no {field}"
        raise TypeError(message)
    return value


@pytest.mark.covers("story:11-1013", "story:11-1014", "story:11-1015")
@pytest.mark.anyio
async def test_crawls_two_page_types_into_a_dataset() -> None:
    """Each handler call is answered, then `finish()` and a `records()` read."""
    crawl = AsyncCrawl()
    listing = crawl.label("listing")
    product = crawl.label("product")
    products = crawl.dataset("products", key=["id"])
    sessions: list[object] = []

    @crawl.handle(listing)
    async def read_listing(context: AsyncCrawlContext[None]) -> None:
        sessions.append(context.page.session)
        read = await context.page.read(LISTING_FIELDS)
        for href in cast("list[str]", read.values["products"]):
            await context.enqueue(href, product)

    @crawl.handle(product)
    async def read_product(context: AsyncCrawlContext[None]) -> None:
        sessions.append(context.page.session)
        read = await context.page.read(PRODUCT_FIELDS)
        record: JSONObject = {field: _text(read, field) for field in PRODUCT_FIELDS}
        await context.push(products, record)

    played = play_script("sdk-python/crawl/two-page-types.json")
    foxhound = await async_connect_over(played.transport)

    run = await foxhound.start_crawl(
        crawl, seeds=[seed("https://shop.test/catalog/1", listing)]
    )
    # The Scripted engine plays its steps in order, so the program finishes
    # once both handler calls were answered, as a crawl's Run finishes once
    # every work item is done.
    await played.until(lambda messages: protocol_counts(messages)["replies"] >= 2)
    report = await run.finish()
    records: list[DatasetRecord] = []
    async with run.records(products) as read:
        records.extend([record async for record in read])
    await foxhound.close()

    assert (report.lifecycle, report.verdict) == ("finished", "verified")
    assert [record.value for record in records] == EXPECTED_RECORDS
    # Each attempt binds its own Session handle for `session-1` to its attempt pair.
    assert len(sessions) == 2
    assert sessions[0] is not sessions[1]
    assert played.done() == Finished()


@pytest.mark.covers("story:11-1013", "story:11-1015", "story:11-1025", "story:11-1104")
def test_runs_a_sync_crawls_handlers_on_the_connections_thread_pool() -> None:
    """The same crawl with plain-function handlers, each on a worker thread."""
    crawl = Crawl()
    listing = crawl.label("listing")
    product = crawl.label("product")
    products = crawl.dataset("products", key=["id"])
    threads: set[str] = set()
    sessions: list[object] = []

    @crawl.handle(listing)
    def read_listing(context: CrawlContext[None]) -> None:
        threads.add(threading.current_thread().name)
        sessions.append(context.page.session)
        read = context.page.read(LISTING_FIELDS)
        for href in cast("list[str]", read.values["products"]):
            context.enqueue(href, product)

    @crawl.handle(product)
    def read_product(context: CrawlContext[None]) -> None:
        threads.add(threading.current_thread().name)
        sessions.append(context.page.session)
        read = context.page.read(PRODUCT_FIELDS)
        record: JSONObject = {field: _text(read, field) for field in PRODUCT_FIELDS}
        context.push(products, record)

    played = play_script("sdk-python/crawl/two-page-types.json")
    with connect_over(played.transport) as foxhound:
        run = foxhound.start_crawl(
            crawl, seeds=[seed("https://shop.test/catalog/1", listing)]
        )
        played.until_sync(lambda messages: protocol_counts(messages)["replies"] >= 2)
        report = run.finish()
        with run.records(products) as read:
            records = list(read)

    assert (report.lifecycle, report.verdict) == ("finished", "verified")
    assert [record.value for record in records] == EXPECTED_RECORDS
    # Neither the program's thread nor the loop's, which reads every answer.
    assert threads
    assert threads.isdisjoint({threading.current_thread().name, THREAD_NAME})
    # Each attempt binds its own Session handle for `session-1` to its attempt pair.
    assert len(sessions) == 2
    assert sessions[0] is not sessions[1]
    assert played.done() == Finished()


@pytest.mark.covers("story:11-1013", "story:11-1104")
def test_closing_a_sync_run_cancels_its_handlers_call_and_waits_for_it() -> None:
    """The handler's read in flight is cancelled and raises `closed`, then the abort."""
    crawl = Crawl()
    page = crawl.label("page")
    raised: list[str] = []

    @crawl.handle(page)
    def read_title(context: CrawlContext[None]) -> None:
        try:
            context.page.read({"title": _css("h1")})
        except ClosedError as error:
            raised.append(str(error))
            raise

    played = play_script("sdk-python/crawl/closed-mid-attempt.json")
    with connect_over(played.transport) as foxhound:
        run = foxhound.start_crawl(
            crawl, seeds=[seed("https://shop.test/a", page)], run_id="nightly"
        )
        played.until_sync(
            lambda messages: "page.read" in protocol_counts(messages)["requests"]
        )
        run.close()

    assert raised == ["the Run nightly is closed, which stopped the handler's attempt"]
    assert played.done() == Finished()


FROM_SCHEMA: JSONSchema = {
    "type": "object",
    "properties": {"from": {"type": "string"}},
    "required": ["from"],
}
"""The Payload schema of `enqueue-links.json`'s Label, written by hand."""
FROM_START: JSONObject = {"from": "start"}
"""The seed's Payload."""
FROM_LISTING: JSONObject = {"from": "listing"}
"""The one Payload of every link the handler enqueues."""
ENQUEUED_LINKS = [
    {"kind": "added", "id": "2", "url": "https://shop.test/b"},
    {"kind": "not_added", "reason": "duplicate", "url": "https://shop.test/a"},
    {"kind": "no_link"},
]
"""What `enqueue-links.json`'s engine answers of each element the locator matches."""


@pytest.mark.covers("operation:crawl_request.enqueue_links", "story:11-1018")
@pytest.mark.anyio
async def test_enqueues_the_links_a_locator_matches_with_one_payload() -> None:
    """After a read and a push, one call enqueues the links: four exchanges a page."""
    crawl = AsyncCrawl()
    page = crawl.label("page", payload=FROM_SCHEMA)
    titles = crawl.dataset("pages")
    enqueued: list[EnqueuedLinks] = []

    @crawl.handle(page)
    async def read_page(context: AsyncCrawlContext[JSONObject]) -> None:
        read = await context.page.read({"title": _css("h1")})
        record: JSONObject = {"title": _text(read, "title")}
        await context.push(titles, record)
        links = await context.enqueue_links(
            context.page.locator("ul.pages a"),
            page,
            FROM_LISTING,
            exclude=["*/logout"],
            limit=2,
        )
        enqueued.append(links)

    played = play_script("sdk-python/crawl/enqueue-links.json")
    foxhound = await async_connect_over(played.transport)

    await foxhound.start_crawl(
        crawl,
        seeds=[seed("https://shop.test/a", page, FROM_START)],
        run_id="nightly",
    )
    await played.until(lambda messages: protocol_counts(messages)["replies"] >= 1)
    await foxhound.close()

    assert [
        link.model_dump(mode="json", exclude_none=True)
        for answered in enqueued
        for link in answered.links
    ] == ENQUEUED_LINKS
    assert played.done() == Finished()


@pytest.mark.covers("story:11-1018", "error:payload_invalid")
@pytest.mark.anyio
async def test_refuses_a_payload_that_is_not_json_at_enqueue_sending_nothing() -> None:
    """`enqueue` and `enqueue_links` fail with `payload_invalid`; nothing is sent."""
    crawl = AsyncCrawl()
    page = crawl.label("page", payload=FROM_SCHEMA)
    titles = crawl.dataset("pages")
    refused: list[tuple[object, list[object]]] = []

    @crawl.handle(page)
    async def read_page(context: AsyncCrawlContext[JSONObject]) -> None:
        not_json: JSONObject = {"from": float("nan")}
        links = context.page.locator("ul.pages a")
        for enqueued in (
            lambda: context.enqueue("/nan", page, not_json),
            lambda: context.enqueue_links(links, page, not_json),
        ):
            try:
                await enqueued()
            except PayloadInvalidError as error:
                issues = cast("list[dict[str, object]]", error.details["issues"])
                refused.append((error.details["label"], [i["path"] for i in issues]))
        read = await context.page.read({"title": _css("h1")})
        record: JSONObject = {"title": _text(read, "title")}
        await context.push(titles, record)
        await context.enqueue_links(
            links, page, FROM_LISTING, exclude=["*/logout"], limit=2
        )

    played = play_script("sdk-python/crawl/enqueue-links.json")
    foxhound = await async_connect_over(played.transport)

    await foxhound.start_crawl(
        crawl,
        seeds=[seed("https://shop.test/a", page, FROM_START)],
        run_id="nightly",
    )
    await played.until(lambda messages: protocol_counts(messages)["replies"] >= 1)
    await foxhound.close()

    assert refused == [("page", ["/from"]), ("page", ["/from"])]
    assert played.done() == Finished()


@pytest.mark.covers("operation:crawl_request.enqueue_links", "story:11-1018")
def test_enqueues_the_links_a_locator_matches_from_a_sync_handler() -> None:
    """The same handler as a plain function, on the Connection's thread pool."""
    crawl = Crawl()
    page = crawl.label("page", payload=FROM_SCHEMA)
    titles = crawl.dataset("pages")
    enqueued: list[EnqueuedLinks] = []

    @crawl.handle(page)
    def read_page(context: CrawlContext[JSONObject]) -> None:
        read = context.page.read({"title": _css("h1")})
        record: JSONObject = {"title": _text(read, "title")}
        context.push(titles, record)
        links = context.enqueue_links(
            context.page.locator("ul.pages a"),
            page,
            FROM_LISTING,
            exclude=["*/logout"],
            limit=2,
        )
        enqueued.append(links)

    played = play_script("sdk-python/crawl/enqueue-links.json")
    with connect_over(played.transport) as foxhound:
        foxhound.start_crawl(
            crawl,
            seeds=[seed("https://shop.test/a", page, FROM_START)],
            run_id="nightly",
        )
        played.until_sync(lambda messages: protocol_counts(messages)["replies"] >= 1)

    assert [
        link.model_dump(mode="json", exclude_none=True)
        for answered in enqueued
        for link in answered.links
    ] == ENQUEUED_LINKS
    assert played.done() == Finished()


@pytest.mark.covers("story:11-1013")
@pytest.mark.anyio
async def test_closing_the_run_cancels_each_attempt_and_waits_for_its_answer() -> None:
    """The read in flight is cancelled, the attempt answers `closed`, then the abort."""
    crawl = AsyncCrawl()
    page = crawl.label("page")
    reading = anyio.Event()
    stopped: list[str] = []

    @crawl.handle(page)
    async def read_title(context: AsyncCrawlContext[None]) -> None:
        reading.set()
        try:
            await context.page.read(
                {"title": _field({"locator": {"kind": "css", "selector": "h1"}})}
            )
        finally:
            stopped.append(context.request.id)

    played = play_script("sdk-python/crawl/closed-mid-attempt.json")
    foxhound = await async_connect_over(played.transport)

    run = await foxhound.start_crawl(
        crawl, seeds=[seed("https://shop.test/a", page)], run_id="nightly"
    )
    with anyio.fail_after(WAIT_SECONDS):
        await reading.wait()
    await anyio.wait_all_tasks_blocked()
    await run.close()
    await foxhound.close()

    assert stopped == ["1"]
    assert played.done() == Finished()


@pytest.mark.covers("story:11-1013")
@pytest.mark.anyio
async def test_answers_an_unknown_run_and_a_handlers_goodfetch_error() -> None:
    """A Run no crawl here runs is `run_not_found`; a handler's own error passes."""
    crawl = AsyncCrawl()
    page = crawl.label("page")

    @crawl.handle(page)
    async def read_page(context: AsyncCrawlContext[None]) -> None:
        await context.page.read(
            {"title": _field({"locator": {"kind": "css", "selector": "h1"}})}
        )

    played = play_script("sdk-python/crawl/handler-errors.json")
    foxhound = await async_connect_over(played.transport)

    await foxhound.start_crawl(
        crawl,
        seeds=[seed("https://shop.test/report.pdf", page)],
        run_id="nightly",
        tags=["reports"],
    )
    await played.until(lambda messages: protocol_counts(messages)["replies"] >= 2)
    await foxhound.close()

    assert played.done() == Finished()


def test_names_a_handlers_own_exception_with_its_type_message_and_frames() -> None:
    """`handler_failed` carries what the handler raised, retryable (ADR 0109)."""

    def handler() -> None:
        message = "no price on the page"
        raise ValueError(message)

    try:
        handler()
    except ValueError as error:
        failed = handler_failed("product", error)
    else:
        pytest.fail("the handler raised nothing")

    stack = failed.details["exception_stack"]
    assert {
        "message": str(failed),
        "code": failed.code,
        "retryable": failed.retryable,
        "type": failed.details["exception_type"],
        "exception_message": failed.details["exception_message"],
        "names_the_handler": isinstance(stack, str) and "in handler" in stack,
    } == {
        "message": "the handler of the Label product failed with ValueError: "
        "no price on the page",
        "code": "handler_failed",
        "retryable": True,
        "type": "ValueError",
        "exception_message": "no price on the page",
        "names_the_handler": True,
    }


class _AttemptFakeEngine(ByteStream):
    """In-memory fake engine serving scripted `crawl_request.handle` attempts."""

    def __init__(
        self,
        run_id: str,
        requests: Sequence[tuple[str, int]],
        *,
        dispatch_on_start: bool = True,
    ) -> None:
        self._run_id = run_id
        self._requests = list(requests)
        self._dispatch_on_start = dispatch_on_start
        self._to_client_send, self._to_client_recv = anyio.create_memory_object_stream[
            bytes
        ](64)
        self._buf = bytearray()
        self.new_page_params: list[dict[str, object]] = []
        self.run_new_page_params: list[dict[str, object]] = []
        self.handled = anyio.Event()
        self.done = threading.Event()
        self._answers = 0

    async def _send_json(self, message: dict[str, object]) -> None:
        await self._to_client_send.send((json.dumps(message) + "\n").encode("utf-8"))

    async def send_attempt(self, req_id: str, epoch: int) -> None:
        """Sends one `crawl_request.handle` request in `session-1`."""
        await self._send_json(
            {
                "jsonrpc": "2.0",
                "id": f"handle-{req_id}",
                "method": "crawl_request.handle",
                "params": {
                    "run_id": self._run_id,
                    "crawl_request": {
                        "id": req_id,
                        "url": f"https://shop.test/{req_id}",
                        "label": "page",
                        "method": "GET",
                    },
                    "attempt": 1,
                    "lease_epoch": epoch,
                    "page_id": f"page-{req_id}",
                    "session": {"id": "session-1"},
                    "tier": "browser",
                },
            }
        )

    async def receive(self, max_bytes: int = 65536) -> bytes:
        del max_bytes
        return await self._to_client_recv.receive()

    async def send(self, item: bytes) -> None:
        self._buf.extend(item)
        while b"\n" in self._buf:
            line, _, rest = self._buf.partition(b"\n")
            self._buf = bytearray(rest)
            message = cast("dict[str, object]", json.loads(line.decode("utf-8")))
            method = message.get("method")
            msg_id = message.get("id")
            if method == "hello":
                await self._send_json(
                    {
                        "jsonrpc": "2.0",
                        "id": msg_id,
                        "result": {
                            "protocol_version": "0.1",
                            "engine_version": "0.1.0",
                            "product": "foxhound",
                            "resolved_settings": [],
                        },
                    }
                )
            elif method == "crawl.start":
                await self._send_json(
                    {
                        "jsonrpc": "2.0",
                        "id": msg_id,
                        "result": {
                            "run_id": self._run_id,
                            "lifecycle": "running",
                            "needs": "foxhound",
                            "started_as": "new",
                            "seeds": [],
                        },
                    }
                )
                if self._dispatch_on_start:
                    for req_id, epoch in self._requests:
                        await self.send_attempt(req_id, epoch)
            elif method == "run.new_page":
                params = cast("dict[str, object]", message["params"])
                self.run_new_page_params.append(params)
                await self._send_json(
                    {
                        "jsonrpc": "2.0",
                        "id": msg_id,
                        "result": {
                            "page_id": f"program-{len(self.run_new_page_params)}",
                            "session_id": "session-1",
                        },
                    }
                )
                if not self._dispatch_on_start:
                    for req_id, epoch in self._requests:
                        await self.send_attempt(req_id, epoch)
            elif method == "session.new_page":
                params = cast("dict[str, object]", message["params"])
                self.new_page_params.append(params)
                await self._send_json(
                    {
                        "jsonrpc": "2.0",
                        "id": msg_id,
                        "result": {
                            "page_id": f"opened-{len(self.new_page_params)}",
                            "session_id": params["session_id"],
                        },
                    }
                )
            elif method == "run.abort":
                await self._send_json({"jsonrpc": "2.0", "id": msg_id, "result": {}})
            elif method is None and isinstance(msg_id, str):
                self._answers += 1
                if self._answers >= len(self._requests):
                    self.handled.set()
                    self.done.set()

    async def send_eof(self) -> None:
        await self._to_client_send.aclose()

    async def aclose(self) -> None:
        await self._to_client_send.aclose()
        await self._to_client_recv.aclose()


def _attempt_pair(params: dict[str, object]) -> tuple[object, object]:
    attempt = cast("dict[str, object]", params["attempt"])
    return (attempt["crawl_request_id"], attempt["lease_epoch"])


@pytest.mark.anyio
async def test_async_handler_session_new_page_attaches_attempt_pair() -> None:
    """Async handlers attach their bound attempt pair on `session.new_page`."""
    engine = _AttemptFakeEngine("run-attempt", (("req-a", 1), ("req-b", 2)))
    crawl = AsyncCrawl()
    page = crawl.label("page")
    retained: dict[str, AsyncSession] = {}
    same_attempt_identity: list[bool] = []
    first_stored = anyio.Event()

    @crawl.handle(page)
    async def open_extra(context: AsyncCrawlContext[None]) -> None:
        opened = await context.page.session.new_page()
        same_attempt_identity.append(opened.session is context.page.session)
        if context.request.id == "req-a":
            retained["req-a"] = context.page.session
            first_stored.set()
        else:
            await first_stored.wait()
            # Calling attempt A's Session inside attempt B must still send A's attempt.
            await retained["req-a"].new_page()

    foxhound = await async_connect_over(engine)
    run = await foxhound.start_crawl(
        crawl, seeds=[seed("https://shop.test/req-a", page)], run_id="run-attempt"
    )
    with anyio.fail_after(WAIT_SECONDS):
        await engine.handled.wait()
    # Calling a retained Session after handler return still sends its bound attempt.
    await retained["req-a"].new_page()
    await run.close()
    await foxhound.close()

    assert same_attempt_identity == [True, True]
    assert [_attempt_pair(p) for p in engine.new_page_params].count(("req-a", 1)) == 3
    assert [_attempt_pair(p) for p in engine.new_page_params].count(("req-b", 2)) == 1


def test_sync_handler_session_new_page_attaches_attempt_pair() -> None:
    """Sync handlers bind their attempt pair on `session.new_page`."""
    engine = _AttemptFakeEngine(
        "run-sync-attempt", (("req-1", 3), ("req-2", 4)), dispatch_on_start=False
    )
    crawl = Crawl()
    page = crawl.label("page")
    retained: dict[str, Session] = {}
    same_attempt_identity: list[bool] = []
    first_stored = threading.Event()

    @crawl.handle(page)
    def open_extra(context: CrawlContext[None]) -> None:
        opened = context.page.session.new_page()
        same_attempt_identity.append(opened.session is context.page.session)
        if context.request.id == "req-1":
            retained["req-1"] = context.page.session
            first_stored.set()
        else:
            assert first_stored.wait(timeout=WAIT_SECONDS)
            # Attempt 1's Session inside attempt 2 must still send attempt 1's pair.
            retained["req-1"].new_page()

    with connect_over(engine) as foxhound:
        run = foxhound.start_crawl(
            crawl,
            seeds=[seed("https://shop.test/req-1", page)],
            run_id="run-sync-attempt",
        )
        # Program `run.new_page()` caches `session-1` before any sync handler runs;
        # it must omit `attempt` and must NOT strip `attempt` from subsequent handlers.
        run.new_page()
        assert engine.done.wait(timeout=WAIT_SECONDS)
        # Retained Session called from another thread after return still sends attempt.
        called = threading.Event()

        def call_retained() -> None:
            retained["req-1"].new_page()
            called.set()

        thread = threading.Thread(target=call_retained)
        thread.start()
        thread.join(timeout=WAIT_SECONDS)
        assert not thread.is_alive()
        assert called.is_set()
        run.close()

    assert len(engine.run_new_page_params) == 1
    assert "attempt" not in engine.run_new_page_params[0]
    assert same_attempt_identity == [True, True]
    assert [_attempt_pair(p) for p in engine.new_page_params].count(("req-1", 3)) == 3
    assert [_attempt_pair(p) for p in engine.new_page_params].count(("req-2", 4)) == 1


class _KeptResponseEngine(ByteStream):
    """Minimal in-memory engine answering `crawl_request.kept_response(s)`."""

    def __init__(
        self,
        *,
        max_calls_in_flight: int | None = None,
        hold_first_kept: bool = False,
        first_kept_wake: threading.Event | None = None,
    ) -> None:
        self.kept_calls: list[tuple[str, dict[str, object]]] = []
        self.first_kept_held = anyio.Event()
        self.first_kept_held_sync = threading.Event()
        self.handle_answered = anyio.Event()
        self.handle_answered_sync = threading.Event()
        self.handle_error: object = None
        self._first_kept_wake = first_kept_wake
        self._max_calls_in_flight = max_calls_in_flight
        self._hold_first_kept = hold_first_kept
        self._state_lock = threading.Lock()
        self._hold_disarmed = False
        self._held_once = False
        self._held_id: object = None
        self._pending_finish_id: object = None
        self._handle_answered = False
        self._token: EventLoopToken | None = None
        self._buf = ""
        self._send_stream, self._recv_stream = anyio.create_memory_object_stream[bytes](
            math.inf
        )

    def _emit(self, payload: dict[str, object]) -> None:
        raw = (json.dumps(payload) + "\n").encode()
        self._send_stream.send_nowait(raw)

    def _release_held_on_loop(self) -> None:
        with self._state_lock:
            self._hold_disarmed = True
            self._held_once = True
            pending = self._held_id
            self._held_id = None
        if pending is None:
            return
        with contextlib.suppress(anyio.ClosedResourceError, anyio.BrokenResourceError):
            self._emit(
                {
                    "jsonrpc": "2.0",
                    "id": pending,
                    "result": self._sample_response(
                        "req-1", "https://shop.test/api/items"
                    ),
                }
            )

    def release_held(self) -> None:
        """Disarms future holds and answers any held `kept_response` on the loop."""
        with self._state_lock:
            self._hold_disarmed = True
            self._held_once = True
            token = self._token
        if token is None:
            return
        with contextlib.suppress(anyio.RunFinishedError, RuntimeError):
            anyio.from_thread.run_sync(self._release_held_on_loop, token=token)

    def _sample_response(self, request_id: str, url: str) -> dict[str, object]:
        return {
            "request_id": request_id,
            "url": url,
            "status": 200,
            "status_text": "OK",
            "headers": {"content-type": "application/json"},
            "from_service_worker": False,
        }

    def _maybe_finish(self) -> None:
        if self._handle_answered and self._pending_finish_id is not None:
            finish_id = self._pending_finish_id
            self._pending_finish_id = None
            self._emit(
                {
                    "jsonrpc": "2.0",
                    "id": finish_id,
                    "result": {
                        "run_id": "kept-run",
                        "lifecycle": "finished",
                        "started_at": "2026-11-30T00:00:00Z",
                        "ended_at": "2026-11-30T00:00:01Z",
                        "needs": "foxhound",
                        "completeness": "complete",
                    },
                }
            )

    def _handle_line(self, line: str) -> None:
        if not line.strip():
            return
        msg = cast("dict[str, object]", json.loads(line))
        method = msg.get("method")
        msg_id = msg.get("id")
        params = cast("dict[str, object]", msg.get("params") or {})
        if method is None and msg_id == "h-1":
            self.handle_error = msg.get("error")
            self._handle_answered = True
            self.handle_answered.set()
            self.handle_answered_sync.set()
            self._maybe_finish()
            return
        if method == "hello":
            result: dict[str, object] = {
                "protocol_version": "0.1",
                "product": "foxhound",
                "product_version": "0.1.0",
                "engine_instance": "test-engine",
            }
            if self._max_calls_in_flight is not None:
                result["max_calls_in_flight"] = self._max_calls_in_flight
            self._emit({"jsonrpc": "2.0", "id": msg_id, "result": result})
            return
        if method == "crawl.start":
            self._emit(
                {
                    "jsonrpc": "2.0",
                    "id": msg_id,
                    "result": {
                        "run_id": "kept-run",
                        "lifecycle": "running",
                        "started_as": "new",
                        "needs": "foxhound",
                        "seeds": [
                            {
                                "kind": "added",
                                "crawl_request_id": "cr-1",
                                "url": "https://shop.test/",
                            }
                        ],
                    },
                }
            )
            self._emit(
                {
                    "jsonrpc": "2.0",
                    "id": "h-1",
                    "method": "crawl_request.handle",
                    "params": {
                        "run_id": "kept-run",
                        "crawl_request": {
                            "id": "cr-1",
                            "url": "https://shop.test/",
                            "label": "page",
                            "method": "GET",
                        },
                        "attempt": 1,
                        "lease_epoch": 1,
                        "page_id": "page-1",
                        "session": {
                            "id": "session-1",
                            "proxy_tier": "none",
                            "revalidate": False,
                        },
                        "tier": "discovered_api",
                    },
                }
            )
            return
        if method == "$/cancel":
            with self._state_lock:
                if self._held_id is not None and params.get("id") == self._held_id:
                    pending = self._held_id
                    self._held_id = None
                else:
                    pending = None
            if pending is not None:
                self._emit(
                    {
                        "jsonrpc": "2.0",
                        "id": pending,
                        "error": {
                            "code": -32000,
                            "message": "cancelled",
                            "data": {
                                "code": "call_cancelled",
                                "group": "engine",
                                "retryable": False,
                            },
                        },
                    }
                )
            return
        if method == "crawl_request.kept_response":
            self.kept_calls.append(("crawl_request.kept_response", params))
            with self._state_lock:
                should_hold = (
                    self._hold_first_kept
                    and not self._held_once
                    and not self._hold_disarmed
                )
                if should_hold:
                    self._held_once = True
                    self._held_id = msg_id
            if should_hold:
                self.first_kept_held.set()
                self.first_kept_held_sync.set()
                if self._first_kept_wake is not None:
                    self._first_kept_wake.set()
                return
            self._emit(
                {
                    "jsonrpc": "2.0",
                    "id": msg_id,
                    "result": self._sample_response(
                        "req-1", "https://shop.test/api/items"
                    ),
                }
            )
            return
        if method == "crawl_request.kept_responses":
            self.kept_calls.append(("crawl_request.kept_responses", params))
            self._emit(
                {
                    "jsonrpc": "2.0",
                    "id": msg_id,
                    "result": {
                        "responses": [
                            self._sample_response("req-1", "https://shop.test/api/a"),
                            self._sample_response("req-2", "https://shop.test/api/b"),
                        ]
                    },
                }
            )
            return
        if method == "run.finish":
            self._pending_finish_id = msg_id
            self._maybe_finish()
            return
        if method == "run.abort":
            self._release_held_on_loop()
            self._emit({"jsonrpc": "2.0", "id": msg_id, "result": {}})
            return
        if method in {"shutdown", "close"}:
            self._emit({"jsonrpc": "2.0", "id": msg_id, "result": {}})

    async def receive(self, max_bytes: int = 65536) -> bytes:
        del max_bytes
        if self._token is None:
            token = anyio.lowlevel.current_token()
            with self._state_lock:
                self._token = token
        try:
            return await self._recv_stream.receive()
        except anyio.ClosedResourceError:
            raise anyio.EndOfStream from None

    async def send(self, item: bytes) -> None:
        await anyio.lowlevel.checkpoint()
        if self._token is None:
            token = anyio.lowlevel.current_token()
            with self._state_lock:
                self._token = token
        self._buf += item.decode()
        while "\n" in self._buf:
            line, self._buf = self._buf.split("\n", 1)
            self._handle_line(line)

    async def send_eof(self) -> None:
        self._send_stream.close()

    async def aclose(self) -> None:
        self._send_stream.close()
        self._recv_stream.close()


def _glob(pattern: str) -> UrlMatcher:
    return UrlMatcher.model_validate({"kind": "glob", "pattern": pattern})


@pytest.mark.anyio
async def test_async_crawl_context_kept_response_and_kept_responses() -> None:
    """Async kept_response encodes timeouts and kept_responses lists items."""
    engine = _KeptResponseEngine()
    crawl = AsyncCrawl()
    page = crawl.label("page")
    observed: dict[str, object] = {}

    @crawl.handle(page)
    async def handle(ctx: AsyncCrawlContext[None]) -> None:
        default_resp = await ctx.kept_response(_glob("**/api/default"))
        observed["default_url"] = default_resp.url
        await ctx.kept_response(
            _glob("**/api/subms"),
            timeout=timedelta(microseconds=1_500),
        )
        await ctx.kept_response(_glob("**/api/null"), timeout=None)
        with pytest.raises(SettingInvalidError) as zero_err:
            await ctx.kept_response(_glob("**/api/zero"), timeout=timedelta(0))
        observed["zero_limit"] = zero_err.value.limit
        listed = await ctx.kept_responses()
        filtered = await ctx.kept_responses(_glob("**/api/*"))
        observed["listed_urls"] = [r.url for r in listed]
        observed["filtered_urls"] = [r.url for r in filtered]

    foxhound = await async_connect_over(engine)
    run = await foxhound.start_crawl(crawl, seeds=[seed("https://shop.test/", page)])
    await run.finish()
    await foxhound.close()

    assert observed["default_url"] == "https://shop.test/api/items"
    assert observed["listed_urls"] == [
        "https://shop.test/api/a",
        "https://shop.test/api/b",
    ]
    assert observed["filtered_urls"] == [
        "https://shop.test/api/a",
        "https://shop.test/api/b",
    ]
    assert observed["zero_limit"] is not None
    assert getattr(observed["zero_limit"], "key", None) == "timeout.wait"

    assert len(engine.kept_calls) == 5
    assert engine.kept_calls[0][0] == "crawl_request.kept_response"
    assert "timeout" not in engine.kept_calls[0][1]
    assert engine.kept_calls[1][1]["timeout"] == 2
    assert engine.kept_calls[2][1]["timeout"] is None
    assert engine.kept_calls[3][0] == "crawl_request.kept_responses"
    assert "url" not in engine.kept_calls[3][1]
    assert engine.kept_calls[4][0] == "crawl_request.kept_responses"
    assert engine.kept_calls[4][1]["url"] == {"kind": "glob", "pattern": "**/api/*"}


@pytest.mark.anyio
async def test_async_kept_response_bounds_calls_in_flight() -> None:
    """Async kept_response passes `timeout.wait` to bound queued calls."""
    engine = _KeptResponseEngine(max_calls_in_flight=1, hold_first_kept=True)
    crawl = AsyncCrawl()
    page = crawl.label("page")
    queued_error: list[DeadlineExceededError] = []

    @crawl.handle(page)
    async def handle(ctx: AsyncCrawlContext[None]) -> None:
        async def hold_slot() -> None:
            await ctx.kept_response(_glob("**/api/first"), timeout=None)

        async with anyio.create_task_group() as tg:
            tg.start_soon(hold_slot)
            with anyio.fail_after(WAIT_SECONDS):
                await engine.first_kept_held.wait()
            with pytest.raises(DeadlineExceededError) as err:
                await ctx.kept_response(
                    _glob("**/api/queued"),
                    timeout=timedelta(milliseconds=25),
                )
            queued_error.append(err.value)
            tg.cancel_scope.cancel()

    foxhound = await async_connect_over(engine)
    try:
        run = await foxhound.start_crawl(
            crawl, seeds=[seed("https://shop.test/", page)]
        )
        with anyio.fail_after(WAIT_SECONDS):
            await engine.handle_answered.wait()
        assert engine.handle_error is None
        await run.finish(timeout=timedelta(seconds=WAIT_SECONDS))
    finally:
        await foxhound.close()

    assert len(engine.kept_calls) == 1
    assert engine.kept_calls[0][1]["url"] == {
        "kind": "glob",
        "pattern": "**/api/first",
    }
    assert len(queued_error) == 1
    assert queued_error[0].code == "deadline_exceeded"
    assert queued_error[0].limit is not None
    assert queued_error[0].limit.key == "timeout.wait"
    assert queued_error[0].details.get("waited_for") == "calls_in_flight"


def test_sync_crawl_context_kept_response_and_kept_responses() -> None:
    """Sync CrawlContext kept_response(s) encode timeouts and bound queue wait."""
    engine = _KeptResponseEngine()
    crawl = Crawl()
    page = crawl.label("page")
    observed: dict[str, object] = {}

    @crawl.handle(page)
    def handle(ctx: CrawlContext[None]) -> None:
        default_resp = ctx.kept_response(_glob("**/api/sync-default"))
        observed["default_url"] = default_resp.url
        ctx.kept_response(
            _glob("**/api/sync-subms"),
            timeout=timedelta(microseconds=1_500),
        )
        ctx.kept_response(_glob("**/api/sync-null"), timeout=None)
        with pytest.raises(SettingInvalidError) as zero_err:
            ctx.kept_response(_glob("**/api/sync-zero"), timeout=timedelta(0))
        observed["zero_limit"] = zero_err.value.limit
        listed = ctx.kept_responses()
        filtered = ctx.kept_responses(_glob("**/api/*"))
        observed["listed_urls"] = [r.url for r in listed]
        observed["filtered_urls"] = [r.url for r in filtered]

    with connect_over(engine) as foxhound:
        run = foxhound.start_crawl(crawl, seeds=[seed("https://shop.test/", page)])
        run.finish()

    assert observed["default_url"] == "https://shop.test/api/items"
    assert observed["listed_urls"] == [
        "https://shop.test/api/a",
        "https://shop.test/api/b",
    ]
    assert observed["filtered_urls"] == [
        "https://shop.test/api/a",
        "https://shop.test/api/b",
    ]
    assert observed["zero_limit"] is not None
    assert getattr(observed["zero_limit"], "key", None) == "timeout.wait"

    assert len(engine.kept_calls) == 5
    assert "timeout" not in engine.kept_calls[0][1]
    assert engine.kept_calls[1][1]["timeout"] == 2
    assert engine.kept_calls[2][1]["timeout"] is None
    assert "url" not in engine.kept_calls[3][1]
    assert engine.kept_calls[4][1]["url"] == {"kind": "glob", "pattern": "**/api/*"}

    # Verify sync `kept_response` also bounds queue wait under `timeout.wait`.
    first_kept_wake = threading.Event()
    capped_engine = _KeptResponseEngine(
        max_calls_in_flight=1,
        hold_first_kept=True,
        first_kept_wake=first_kept_wake,
    )
    capped_crawl = Crawl()
    capped_page = capped_crawl.label("page")
    sync_queued_error: list[DeadlineExceededError] = []
    worker_errors: list[BaseException] = []

    @capped_crawl.handle(capped_page)
    def handle_capped(ctx: CrawlContext[None]) -> None:
        def hold_slot() -> None:
            try:
                ctx.kept_response(_glob("**/api/first"), timeout=None)
            except BaseException as exc:
                worker_errors.append(exc)
            finally:
                first_kept_wake.set()

        worker = threading.Thread(target=hold_slot, daemon=True)
        worker.start()
        try:
            assert first_kept_wake.wait(timeout=WAIT_SECONDS)
            if not capped_engine.first_kept_held_sync.is_set():
                if worker_errors:
                    raise worker_errors[0]
                message = "hold_slot exited before the engine held **/api/first"
                raise AssertionError(message)
            with pytest.raises(DeadlineExceededError) as err:
                ctx.kept_response(
                    _glob("**/api/queued"),
                    timeout=timedelta(milliseconds=25),
                )
            sync_queued_error.append(err.value)
        finally:
            capped_engine.release_held()
            join_timeout = (
                WAIT_SECONDS
                if capped_engine.first_kept_held_sync.is_set()
                else min(WAIT_SECONDS, 1.0)
            )
            worker.join(timeout=join_timeout)
        assert not worker.is_alive()

    with connect_over(capped_engine) as capped_foxhound:
        capped_run = capped_foxhound.start_crawl(
            capped_crawl, seeds=[seed("https://shop.test/", capped_page)]
        )
        assert capped_engine.handle_answered_sync.wait(timeout=WAIT_SECONDS)
        assert capped_engine.handle_error is None
        assert worker_errors == []
        capped_run.finish(timeout=timedelta(seconds=WAIT_SECONDS))

    assert len(capped_engine.kept_calls) == 1
    assert capped_engine.kept_calls[0][1]["url"] == {
        "kind": "glob",
        "pattern": "**/api/first",
    }
    assert len(sync_queued_error) == 1
    assert sync_queued_error[0].code == "deadline_exceeded"
    assert sync_queued_error[0].limit is not None
    assert sync_queued_error[0].limit.key == "timeout.wait"
    assert sync_queued_error[0].details.get("waited_for") == "calls_in_flight"


class _ContextContractEngine(ByteStream):
    """Minimal in-memory engine serving two requests with depth, tier, and response."""

    def __init__(self, run_id: str) -> None:
        self._run_id = run_id
        self._incoming: list[bytes] = []
        self._buffer = b""
        self._ready = anyio.Event()
        self._closed = False
        self.replies: dict[str, dict[str, object]] = {}
        self.handled = anyio.Event()
        self.done = threading.Event()

    def _push(self, message: dict[str, object]) -> None:
        self._incoming.append(f"{json.dumps(message)}\n".encode())
        self._ready.set()

    async def receive(self, max_bytes: int = 65536) -> bytes:
        del max_bytes
        while not self._incoming:
            if self._closed:
                raise anyio.EndOfStream
            self._ready = anyio.Event()
            await self._ready.wait()
        return self._incoming.pop(0)

    async def send(self, item: bytes | bytearray | memoryview) -> None:
        self._buffer += bytes(item)
        while b"\n" in self._buffer:
            line, self._buffer = self._buffer.split(b"\n", 1)
            if not line.strip():
                continue
            parsed: dict[str, object] = json.loads(line)
            msg_id = parsed.get("id")
            method = parsed.get("method")
            if method == "hello":
                self._push(
                    {
                        "jsonrpc": "2.0",
                        "id": msg_id,
                        "result": {
                            "protocol_version": "0.1",
                            "product": "foxhound",
                            "product_version": "0.0.0",
                            "engine_instance": "inst",
                        },
                    }
                )
            elif method == "crawl.start":
                self._push(
                    {
                        "jsonrpc": "2.0",
                        "id": msg_id,
                        "result": {
                            "run_id": self._run_id,
                            "lifecycle": "running",
                            "needs": "foxhound",
                            "started_as": "new",
                        },
                    }
                )
                for req_id, depth, attempt, tier in (
                    ("req-skip", 2, 1, "http"),
                    ("req-retry", 3, 2, "custom_tier"),
                ):
                    self._push(
                        {
                            "jsonrpc": "2.0",
                            "id": f"srv-{req_id}",
                            "method": "crawl_request.handle",
                            "params": {
                                "run_id": self._run_id,
                                "crawl_request": {
                                    "id": req_id,
                                    "url": f"https://shop.test/{req_id}",
                                    "label": "page",
                                    "method": "GET",
                                    "depth": depth,
                                },
                                "attempt": attempt,
                                "lease_epoch": 1,
                                "page_id": f"page-{req_id}",
                                "session": {
                                    "id": "session-1",
                                    "proxy_tier": "none",
                                    "revalidate": False,
                                },
                                "tier": tier,
                                "response": {
                                    "url": f"https://shop.test/final/{req_id}",
                                    "status": 200,
                                    "status_text": "OK",
                                    "headers": {"content-type": "text/html"},
                                    "encoding": "UTF-8",
                                    "request_id": f"doc-{req_id}",
                                    "from_service_worker": False,
                                    "redirect_chain": [
                                        {
                                            "url": f"https://shop.test/{req_id}",
                                            "status": 302,
                                            "refresh": False,
                                        },
                                        {
                                            "url": f"https://shop.test/bounce/{req_id}",
                                            "status": 200,
                                            "refresh": True,
                                        },
                                    ],
                                },
                            },
                        }
                    )
            elif method == "run.abort":
                self._push({"jsonrpc": "2.0", "id": msg_id, "result": {}})
            elif method is None and isinstance(msg_id, str):
                self.replies[msg_id] = parsed
                if len(self.replies) == 2:
                    self.handled.set()
                    self.done.set()

    async def send_eof(self) -> None:
        self._closed = True
        self._ready.set()

    async def aclose(self) -> None:
        self._closed = True
        self._ready.set()


@pytest.mark.covers("story:11-1026", "story:11-1029", "story:11-1032")
@pytest.mark.anyio
async def test_async_crawl_context_exposes_depth_attempt_tier_response_skip_retry() -> (
    None
):
    """`AsyncCrawlContext` exposes depth, attempt, tier, response, skip and retry."""
    from goodfetch_foxhound.generated.errors import (
        AttemptEndedError,
        RetryRequestedError,
    )

    engine = _ContextContractEngine("run-py-async-ctx")
    crawl = AsyncCrawl()
    page = crawl.label("page")
    observed: list[dict[str, object]] = []
    excluded = ("log", "session", "send_request", "locator", "extend_timeout")

    @crawl.handle(page)
    async def handle(ctx: AsyncCrawlContext[None]) -> None:
        for forbidden in excluded:
            assert not hasattr(ctx, forbidden), f"unexpected member {forbidden}"
        observed.append(
            {
                "id": ctx.request.id,
                "depth": ctx.request.depth,
                "attempt": ctx.request.attempt,
                "tier": ctx.tier(),
                "status": ctx.response.status,
                "url": ctx.response.url,
                "hops": len(ctx.response.redirect_chain),
                "refresh": ctx.response.redirect_chain[1].refresh,
            }
        )
        if ctx.request.id == "req-skip":
            with pytest.raises(AttemptEndedError):
                ctx.skip("out of stock")
            with pytest.raises(AttemptEndedError):
                await ctx.enqueue("/after", page)
            return
        with pytest.raises(RetryRequestedError):
            ctx.retry("rate limited")

    foxhound = await async_connect_over(engine)
    run = await foxhound.start_crawl(
        crawl,
        seeds=[seed("https://shop.test/req-skip", page)],
        run_id="run-py-async-ctx",
    )
    with anyio.fail_after(WAIT_SECONDS):
        await engine.handled.wait()
    await run.close()
    await foxhound.close()

    assert len(observed) == 2
    by_id = {str(item["id"]): item for item in observed}
    assert by_id["req-skip"] == {
        "id": "req-skip",
        "depth": 2,
        "attempt": 1,
        "tier": "http",
        "status": 200,
        "url": "https://shop.test/final/req-skip",
        "hops": 2,
        "refresh": True,
    }
    assert by_id["req-retry"]["tier"] == "custom_tier"
    assert by_id["req-retry"]["attempt"] == 2
    assert engine.replies["srv-req-skip"].get("result") == {
        "skipped": {"message": "out of stock"}
    }
    err = engine.replies["srv-req-retry"].get("error")
    assert isinstance(err, dict)
    assert err["data"]["code"] == "retry_requested"


@pytest.mark.covers("story:11-1026", "story:11-1029", "story:11-1032")
def test_sync_crawl_context_exposes_depth_attempt_tier_response_skip_retry() -> None:
    """Sync `CrawlContext` exposes depth, attempt, tier, response, skip and retry."""
    from goodfetch_foxhound.generated.errors import AttemptEndedError

    engine = _ContextContractEngine("run-py-sync-ctx")
    crawl = Crawl()
    page = crawl.label("page")
    tiers: dict[str, str] = {}
    excluded = ("log", "session", "send_request", "locator", "extend_timeout")

    @crawl.handle(page)
    def handle(ctx: CrawlContext[None]) -> None:
        for forbidden in excluded:
            assert not hasattr(ctx, forbidden), f"unexpected member {forbidden}"
        tiers[ctx.request.id] = ctx.tier()
        assert ctx.response.status == 200
        assert len(ctx.response.redirect_chain) == 2
        if ctx.request.id == "req-skip":
            assert ctx.request.depth == 2
            assert ctx.request.attempt == 1
            with pytest.raises(AttemptEndedError):
                ctx.skip("sync skip")
            with pytest.raises(AttemptEndedError):
                ctx.enqueue("/after", page)
            return
        ctx.retry("sync retry")

    with connect_over(engine) as foxhound:
        run = foxhound.start_crawl(
            crawl,
            seeds=[seed("https://shop.test/req-skip", page)],
            run_id="run-py-sync-ctx",
        )
        assert engine.done.wait(timeout=WAIT_SECONDS)
        run.close()

    assert tiers == {"req-skip": "http", "req-retry": "custom_tier"}
    assert engine.replies["srv-req-skip"].get("result") == {
        "skipped": {"message": "sync skip"}
    }
    err = engine.replies["srv-req-retry"].get("error")
    assert isinstance(err, dict)
    assert err["data"]["code"] == "retry_requested"


class _ContentTypesAndKeptEngine(ByteStream):
    """In-memory engine for `crawl.content_types` and `kept_response(s)`."""

    def __init__(
        self, run_id: str, pdf_path: str, json_path: str, pdf_len: int, json_len: int
    ) -> None:
        self.run_id = run_id
        self.pdf_path = pdf_path
        self.json_path = json_path
        self.pdf_len = pdf_len
        self.json_len = json_len
        self.start_params: dict[str, object] = {}
        self.replies: dict[str, dict[str, object]] = {}
        self._incoming: list[bytes] = []
        self._buffer = b""
        self._closed = False
        self._ready = anyio.Event()
        self.handled = anyio.Event()
        self.done = threading.Event()

    def _push(self, message: dict[str, object]) -> None:
        self._incoming.append(f"{json.dumps(message)}\n".encode())
        self._ready.set()

    async def receive(self, max_bytes: int = 65536) -> bytes:
        del max_bytes
        while not self._incoming:
            if self._closed:
                raise anyio.EndOfStream
            self._ready = anyio.Event()
            await self._ready.wait()
        return self._incoming.pop(0)

    def _on_message(self, message: dict[str, object]) -> None:
        req_id = message.get("id")
        method = message.get("method")
        params = message.get("params")
        params_dict: dict[str, object] = (
            cast("dict[str, object]", params) if isinstance(params, dict) else {}
        )
        if method == "hello":
            self._push(
                {
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {
                        "protocol_version": "0.1",
                        "product": "foxhound",
                        "product_version": "0.0.0",
                        "engine_instance": "inst",
                    },
                }
            )
        elif method == "crawl.start":
            self.start_params = params_dict
            self._push(
                {
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {
                        "run_id": self.run_id,
                        "lifecycle": "running",
                        "needs": "foxhound",
                        "started_as": "new",
                    },
                }
            )
            for rid, label, url, ct in (
                ("req-pdf", "pdf", "https://files.test/report.pdf", "application/pdf"),
                ("req-keep", "keeping", "https://access.test/page-events", "text/html"),
                ("req-none", "not_keeping", "https://access.test/plain", "text/html"),
            ):
                self._push(
                    {
                        "jsonrpc": "2.0",
                        "id": f"srv-{rid}",
                        "method": "crawl_request.handle",
                        "params": {
                            "run_id": self.run_id,
                            "crawl_request": {
                                "id": rid,
                                "url": url,
                                "label": label,
                                "method": "GET",
                                "depth": 0,
                            },
                            "attempt": 1,
                            "lease_epoch": 1,
                            "page_id": f"page-{rid}",
                            "session": {
                                "id": "session-1",
                                "proxy_tier": "none",
                                "revalidate": False,
                            },
                            "tier": "http" if label == "pdf" else "browser",
                            "response": {
                                "url": url,
                                "status": 200,
                                "status_text": "OK",
                                "headers": {"content-type": ct},
                                "encoding": None,
                                "request_id": f"doc-{rid}",
                                "from_service_worker": False,
                                "redirect_chain": [],
                            },
                        },
                    }
                )
        elif method in ("page.content", "locator.wait_for"):
            self._push(
                {
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": {
                        "code": -32000,
                        "message": (
                            f"`{method}` reads the page's document, but its "
                            "response is `application/pdf`, which holds none."
                        ),
                        "data": {
                            "code": "response_not_document",
                            "group": "program",
                            "retryable": False,
                            "content_type": "application/pdf",
                            "call": method,
                            "fix": (
                                "Read the body from the handler's response "
                                "(`ctx.response`); its page holds no document."
                            ),
                        },
                    },
                }
            )
        elif method == "response.body":
            is_pdf = params_dict.get("request_id") == "doc-req-pdf"
            self._push(
                {
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {
                        "run_id": self.run_id,
                        "body": ("a" if is_pdf else "b") * 64,
                        "path": self.pdf_path if is_pdf else self.json_path,
                        "size": self.pdf_len if is_pdf else self.json_len,
                        "encoding": "UTF-8",
                    },
                }
            )
        elif method in ("crawl_request.kept_response", "crawl_request.kept_responses"):
            if params_dict.get("crawl_request_id") == "req-none":
                self._push(
                    {
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "error": {
                            "code": -32000,
                            "message": "The Label `not_keeping` keeps no responses.",
                            "data": {
                                "code": "responses_not_kept",
                                "group": "program",
                                "retryable": False,
                                "label": "not_keeping",
                                "fix": (
                                    "set `fetch.kept_responses.urls` on the "
                                    "Label `not_keeping` or on the Run"
                                ),
                            },
                        },
                    }
                )
            else:
                kept: dict[str, object] = {
                    "url": "https://access.test/page-events/data.json",
                    "status": 200,
                    "status_text": "OK",
                    "headers": {"content-type": "application/json"},
                    "encoding": "UTF-8",
                    "request_id": "kept-json-1",
                    "from_service_worker": False,
                    "redirect_chain": [],
                }
                result: dict[str, object] = (
                    kept
                    if method == "crawl_request.kept_response"
                    else {"responses": [kept]}
                )
                self._push({"jsonrpc": "2.0", "id": req_id, "result": result})
        elif method == "run.abort":
            self._push({"jsonrpc": "2.0", "id": req_id, "result": {}})
        elif method is None and isinstance(req_id, str):
            self.replies[req_id] = message
            if len(self.replies) == 3:
                self.handled.set()
                self.done.set()

    async def send(self, item: bytes | bytearray | memoryview) -> None:
        self._buffer += bytes(item)
        while b"\n" in self._buffer:
            line, self._buffer = self._buffer.split(b"\n", 1)
            if line.strip():
                self._on_message(json.loads(line))

    async def send_eof(self) -> None:
        self._closed = True
        self._ready.set()

    async def aclose(self) -> None:
        self._closed = True
        self._ready.set()


@pytest.mark.covers("story:11-1030", "story:11-1031")
@pytest.mark.anyio
async def test_async_content_types_and_kept_responses(tmp_path: Path) -> None:
    """`AsyncCrawlContext` reads PDF bytes, document errors, and kept responses."""
    from goodfetch_foxhound.generated.errors import (
        ResponseNotDocumentError,
        ResponsesNotKeptError,
    )

    pdf_bytes = b"%PDF-1.7\nbody"
    json_bytes = b'{"items":[1,2]}'
    pdf_file = tmp_path / "report.pdf"
    json_file = tmp_path / "data.json"
    pdf_file.write_bytes(pdf_bytes)
    json_file.write_bytes(json_bytes)

    engine = _ContentTypesAndKeptEngine(
        "run-py-async-1476",
        str(pdf_file),
        str(json_file),
        len(pdf_bytes),
        len(json_bytes),
    )
    crawl = AsyncCrawl()
    pdf = crawl.label("pdf", settings={"crawl": {"content_types": ["application/pdf"]}})
    keeping = crawl.label(
        "keeping",
        settings={
            "fetch": {
                "tier": "browser",
                "kept_responses": {"urls": ["**/page-events/data.json"]},
            }
        },
    )
    not_keeping = crawl.label("not_keeping", settings={"fetch": {"tier": "browser"}})

    read_pdf: list[bytes] = []
    doc_errors: list[ResponseNotDocumentError] = []
    kept_json: list[object] = []
    not_kept_errors: list[ResponsesNotKeptError] = []

    @crawl.handle(pdf)
    async def handle_pdf(ctx: AsyncCrawlContext[None]) -> None:
        read_pdf.append(await ctx.response.body())
        with pytest.raises(ResponseNotDocumentError) as content_exc:
            await ctx.page.content()
        doc_errors.append(content_exc.value)
        with pytest.raises(ResponseNotDocumentError) as locator_exc:
            await ctx.page.locator("body").wait_for()
        doc_errors.append(locator_exc.value)

    @crawl.handle(keeping)
    async def handle_keeping(ctx: AsyncCrawlContext[None]) -> None:
        resp = await ctx.kept_response(_glob("**/page-events/data.json"))
        kept_json.append(await resp.json())
        listed = await ctx.kept_responses()
        assert len(listed) == 1

    @crawl.handle(not_keeping)
    async def handle_not_keeping(ctx: AsyncCrawlContext[None]) -> None:
        with pytest.raises(ResponsesNotKeptError) as wait_exc:
            await ctx.kept_response(_glob("**/page-events/data.json"))
        not_kept_errors.append(wait_exc.value)
        with pytest.raises(ResponsesNotKeptError) as list_exc:
            await ctx.kept_responses()
        not_kept_errors.append(list_exc.value)

    foxhound = await async_connect_over(engine)
    run = await foxhound.start_crawl(
        crawl,
        seeds=[seed("https://files.test/report.pdf", pdf)],
        run_id="run-py-async-1476",
    )
    with anyio.fail_after(WAIT_SECONDS):
        await engine.handled.wait()
    await run.close()
    await foxhound.close()

    assert read_pdf == [pdf_bytes]
    assert len(doc_errors) == 2
    for doc_exc in doc_errors:
        assert doc_exc.typed_details is not None
        assert doc_exc.typed_details.content_type == "application/pdf"
        assert doc_exc.fix is not None and "ctx.response" in doc_exc.fix
    assert kept_json == [{"items": [1, 2]}]
    assert len(not_kept_errors) == 2
    for kept_exc in not_kept_errors:
        assert kept_exc.typed_details is not None
        assert kept_exc.typed_details.label == "not_keeping"
        assert kept_exc.fix is not None and "fetch.kept_responses.urls" in kept_exc.fix


@pytest.mark.covers("story:11-1030", "story:11-1031")
def test_sync_content_types_and_kept_responses(tmp_path: Path) -> None:
    """Sync `CrawlContext` reads PDF bytes, document errors, and kept responses."""
    from goodfetch_foxhound.generated.errors import (
        ResponseNotDocumentError,
        ResponsesNotKeptError,
    )

    pdf_bytes = b"%PDF-1.7\nbody"
    json_bytes = b'{"items":[1,2]}'
    pdf_file = tmp_path / "report.pdf"
    json_file = tmp_path / "data.json"
    pdf_file.write_bytes(pdf_bytes)
    json_file.write_bytes(json_bytes)

    engine = _ContentTypesAndKeptEngine(
        "run-py-sync-1476",
        str(pdf_file),
        str(json_file),
        len(pdf_bytes),
        len(json_bytes),
    )
    crawl = Crawl()
    pdf = crawl.label("pdf", settings={"crawl": {"content_types": ["application/pdf"]}})
    keeping = crawl.label(
        "keeping",
        settings={
            "fetch": {
                "tier": "browser",
                "kept_responses": {"urls": ["**/page-events/data.json"]},
            }
        },
    )
    not_keeping = crawl.label("not_keeping", settings={"fetch": {"tier": "browser"}})

    read_pdf: list[bytes] = []
    kept_json: list[object] = []

    @crawl.handle(pdf)
    def handle_pdf(ctx: CrawlContext[None]) -> None:
        read_pdf.append(ctx.response.body())
        with pytest.raises(ResponseNotDocumentError) as exc_info:
            ctx.page.content()
        assert exc_info.value.typed_details is not None
        assert exc_info.value.typed_details.content_type == "application/pdf"
        assert exc_info.value.fix is not None and "ctx.response" in exc_info.value.fix

    @crawl.handle(keeping)
    def handle_keeping(ctx: CrawlContext[None]) -> None:
        resp = ctx.kept_response(_glob("**/page-events/data.json"))
        kept_json.append(resp.json())
        assert len(ctx.kept_responses()) == 1

    @crawl.handle(not_keeping)
    def handle_not_keeping(ctx: CrawlContext[None]) -> None:
        with pytest.raises(ResponsesNotKeptError) as exc_info:
            ctx.kept_responses()
        assert exc_info.value.typed_details is not None
        assert exc_info.value.typed_details.label == "not_keeping"
        assert (
            exc_info.value.fix is not None
            and "fetch.kept_responses.urls" in exc_info.value.fix
        )

    with connect_over(engine) as foxhound:
        run = foxhound.start_crawl(
            crawl,
            seeds=[seed("https://files.test/report.pdf", pdf)],
            run_id="run-py-sync-1476",
        )
        assert engine.done.wait(timeout=WAIT_SECONDS)
        run.close()

    assert read_pdf == [pdf_bytes]
    assert kept_json == [{"items": [1, 2]}]


class _AttemptEndingsEngine(ByteStream):
    """In-memory engine dispatching store/stale/skip/retry/bug/goodfetch cases."""

    def __init__(self, run_id: str) -> None:
        self.run_id = run_id
        self.replies: dict[str, dict[str, object]] = {}
        self.enqueued_ids: list[str] = []
        self._incoming: list[bytes] = []
        self._buffer = b""
        self._closed = False
        self._ready = anyio.Event()
        self.handled = anyio.Event()
        self.done = threading.Event()

    def _emit(self, message: dict[str, object]) -> None:
        self._incoming.append(f"{json.dumps(message)}\n".encode())
        self._ready.set()

    def _dispatch(self, srv_id: str, req_id: str, url: str, epoch: int) -> None:
        self._emit(
            {
                "jsonrpc": "2.0",
                "id": srv_id,
                "method": "crawl_request.handle",
                "params": {
                    "run_id": self.run_id,
                    "crawl_request": {
                        "id": req_id,
                        "url": url,
                        "label": "page",
                        "method": "GET",
                        "depth": 0,
                    },
                    "attempt": 1,
                    "lease_epoch": epoch,
                    "page_id": f"page-{req_id}",
                    "session": {"id": "s1", "pool": "run"},
                    "tier": "http",
                },
            }
        )

    async def receive(self, max_bytes: int = 65536) -> bytes:
        del max_bytes
        while not self._incoming:
            if self._closed:
                raise anyio.EndOfStream
            self._ready = anyio.Event()
            await self._ready.wait()
        return self._incoming.pop(0)

    async def send(self, item: bytes) -> None:
        self._buffer += item
        while b"\n" in self._buffer:
            line, self._buffer = self._buffer.split(b"\n", 1)
            if not line.strip():
                continue
            parsed: object = json.loads(line.decode())
            if not isinstance(parsed, dict):
                continue
            msg = cast("dict[str, object]", parsed)
            method = msg.get("method")
            msg_id = msg.get("id")
            if isinstance(method, str) and msg_id is not None:
                if method == "hello":
                    self._emit(
                        {
                            "jsonrpc": "2.0",
                            "id": msg_id,
                            "result": {
                                "protocol_version": "0.1",
                                "product": "foxhound",
                                "product_version": "0.1.0",
                                "engine_instance": "test-engine",
                                "resolved_settings": [],
                            },
                        }
                    )
                elif method == "crawl.start":
                    self._emit(
                        {
                            "jsonrpc": "2.0",
                            "id": msg_id,
                            "result": {
                                "run_id": self.run_id,
                                "lifecycle": "running",
                                "started_as": "new",
                                "needs": "foxhound",
                                "seeds": [
                                    {
                                        "added": True,
                                        "id": "1",
                                        "url": "https://shop.test/store",
                                    }
                                ],
                            },
                        }
                    )
                    self._dispatch(
                        "srv-store", "req-store", "https://shop.test/store", 1
                    )
                elif method == "crawl_request.enqueue":
                    raw_params = msg.get("params")
                    if isinstance(raw_params, dict):
                        params = cast("dict[str, object]", raw_params)
                        self.enqueued_ids.append(
                            str(params.get("crawl_request_id", ""))
                        )
                elif method in ("run.abort", "run.close", "connection.close"):
                    self._emit({"jsonrpc": "2.0", "id": msg_id, "result": {}})
            elif isinstance(msg_id, str):
                self.replies[msg_id] = msg
                if msg_id == "srv-store":
                    self._dispatch(
                        "srv-stale", "req-stale", "https://shop.test/stale", 2
                    )
                    self._dispatch("srv-skip", "req-skip", "https://shop.test/skip", 3)
                    self._dispatch(
                        "srv-retry", "req-retry", "https://shop.test/retry", 4
                    )
                    self._dispatch("srv-bug", "req-bug", "https://shop.test/bug", 5)
                    self._dispatch("srv-gf", "req-gf", "https://shop.test/gf", 6)
                    self._dispatch(
                        "srv-gf-retry", "req-gf-retry", "https://shop.test/gf-retry", 7
                    )
                if len(self.replies) == 7:
                    self.handled.set()
                    self.done.set()

    async def send_eof(self) -> None:
        self._closed = True
        self._ready.set()

    async def aclose(self) -> None:
        self._closed = True
        self._ready.set()


@pytest.mark.anyio
@pytest.mark.covers("story:11-1033", "story:11-1034", "story:11-1035")
async def test_async_attempt_endings_stale_context_skip_retry_and_handler_failed() -> (
    None
):
    """Async attempt endings: AttemptEndedError, skip/retry, handler_failed."""
    from goodfetch_collie_client.generated.errors import NavigationFailedError
    from goodfetch_foxhound.generated.errors import (
        AttemptEndedError,
        ResponsesNotKeptError,
    )

    assert issubclass(AttemptEndedError, BaseException)
    assert not issubclass(AttemptEndedError, Exception)

    engine = _AttemptEndingsEngine("run-py-async-1477")
    crawl = AsyncCrawl()
    page = crawl.label("page")
    stored: list[AsyncCrawlContext[None]] = []
    reasons: dict[str, object] = {}
    except_exception_caught: list[str] = []

    @crawl.handle(page)
    async def handle(ctx: AsyncCrawlContext[None]) -> None:
        if ctx.request.id == "req-store":
            stored.append(ctx)
            return
        if ctx.request.id == "req-stale":
            stale = stored[0]
            try:
                await stale.enqueue("https://shop.test/from-stale", page)
            except Exception:
                except_exception_caught.append("stale")
            except AttemptEndedError as err:
                reasons["stale"] = err.details.get("reason")
            return
        if ctx.request.id == "req-skip":
            try:
                ctx.skip("not wanted")
            except Exception:
                except_exception_caught.append("skip")
            except AttemptEndedError as err:
                reasons["skip_unwind"] = err.details.get("reason")
                with pytest.raises(AttemptEndedError) as post:
                    await ctx.enqueue("https://shop.test/after-skip", page)
                reasons["after_skip"] = post.value.details.get("reason")
            return
        if ctx.request.id == "req-retry":
            try:
                ctx.retry("try later")
            except Exception:
                with pytest.raises(AttemptEndedError) as post:
                    await ctx.enqueue("https://shop.test/after-retry", page)
                reasons["after_retry"] = post.value.details.get("reason")
            return
        if ctx.request.id == "req-bug":
            raise ValueError("missing price")
        if ctx.request.id == "req-gf":
            raise ResponsesNotKeptError("not kept", details={"label": "page"})
        if ctx.request.id == "req-gf-retry":
            raise NavigationFailedError("upstream reset")

    foxhound = await async_connect_over(engine)
    run = await foxhound.start_crawl(
        crawl,
        seeds=[seed("https://shop.test/store", page)],
        run_id="run-py-async-1477",
    )
    with anyio.fail_after(WAIT_SECONDS):
        await engine.handled.wait()
    await run.close()
    await foxhound.close()

    assert except_exception_caught == []
    assert engine.enqueued_ids == []
    assert reasons == {
        "stale": "returned",
        "skip_unwind": "skipped",
        "after_skip": "skipped",
        "after_retry": "retry_requested",
    }
    assert engine.replies["srv-skip"].get("result") == {
        "skipped": {"message": "not wanted"}
    }
    retry_err = engine.replies["srv-retry"].get("error")
    assert isinstance(retry_err, dict)
    assert retry_err["data"]["code"] == "retry_requested"
    assert retry_err["data"]["retryable"] is True

    bug_err = engine.replies["srv-bug"].get("error")
    assert isinstance(bug_err, dict)
    bug_err_map = cast("dict[str, object]", bug_err)
    bug_data = cast("dict[str, object]", bug_err_map["data"])
    assert bug_data["code"] == "handler_failed"
    assert bug_data["exception_type"] == "ValueError"
    assert bug_data["exception_message"] == "missing price"
    assert "missing price" in str(bug_err_map["message"])
    assert "test_crawl_run.py" in str(bug_data["exception_stack"])

    gf_err = engine.replies["srv-gf"].get("error")
    assert isinstance(gf_err, dict)
    assert gf_err["data"]["code"] == "responses_not_kept"
    assert gf_err["data"]["retryable"] is False

    gf_retry_err = engine.replies["srv-gf-retry"].get("error")
    assert isinstance(gf_retry_err, dict)
    assert gf_retry_err["data"]["code"] == "navigation_failed"
    assert gf_retry_err["data"]["retryable"] is True


@pytest.mark.covers("story:11-1033", "story:11-1034", "story:11-1035")
def test_sync_attempt_endings_stale_context_skip_retry_and_handler_failed() -> None:
    """Sync attempt endings: AttemptEndedError, skip/retry, handler_failed."""
    from goodfetch_collie_client.generated.errors import NavigationFailedError
    from goodfetch_foxhound.generated.errors import (
        AttemptEndedError,
        ResponsesNotKeptError,
    )

    engine = _AttemptEndingsEngine("run-py-sync-1477")
    crawl = Crawl()
    page = crawl.label("page")
    stored: list[CrawlContext[None]] = []
    reasons: dict[str, object] = {}
    except_exception_caught: list[str] = []

    @crawl.handle(page)
    def handle(ctx: CrawlContext[None]) -> None:
        if ctx.request.id == "req-store":
            stored.append(ctx)
            return
        if ctx.request.id == "req-stale":
            stale = stored[0]
            try:
                stale.enqueue("https://shop.test/from-stale", page)
            except Exception:
                except_exception_caught.append("stale")
            except AttemptEndedError as err:
                reasons["stale"] = err.details.get("reason")
            return
        if ctx.request.id == "req-skip":
            try:
                ctx.skip("sync skip")
            except Exception:
                except_exception_caught.append("skip")
            except AttemptEndedError as err:
                reasons["skip_unwind"] = err.details.get("reason")
                with pytest.raises(AttemptEndedError) as post:
                    ctx.enqueue("https://shop.test/after-skip", page)
                reasons["after_skip"] = post.value.details.get("reason")
            return
        if ctx.request.id == "req-retry":
            try:
                ctx.retry("sync retry")
            except Exception:
                with pytest.raises(AttemptEndedError) as post:
                    ctx.enqueue("https://shop.test/after-retry", page)
                reasons["after_retry"] = post.value.details.get("reason")
            return
        if ctx.request.id == "req-bug":
            raise RuntimeError("sync boom")
        if ctx.request.id == "req-gf":
            raise ResponsesNotKeptError("not kept", details={"label": "page"})
        if ctx.request.id == "req-gf-retry":
            raise NavigationFailedError("sync reset")

    with connect_over(engine) as foxhound:
        run = foxhound.start_crawl(
            crawl,
            seeds=[seed("https://shop.test/store", page)],
            run_id="run-py-sync-1477",
        )
        assert engine.done.wait(timeout=WAIT_SECONDS)
        run.close()

    assert except_exception_caught == []
    assert engine.enqueued_ids == []
    assert reasons == {
        "stale": "returned",
        "skip_unwind": "skipped",
        "after_skip": "skipped",
        "after_retry": "retry_requested",
    }
    assert engine.replies["srv-skip"].get("result") == {
        "skipped": {"message": "sync skip"}
    }
    bug_err = engine.replies["srv-bug"].get("error")
    assert isinstance(bug_err, dict)
    bug_err_map = cast("dict[str, object]", bug_err)
    bug_data = cast("dict[str, object]", bug_err_map["data"])
    assert bug_data["code"] == "handler_failed"
    assert bug_data["exception_type"] == "RuntimeError"
    assert bug_data["exception_message"] == "sync boom"
    assert "test_crawl_run.py" in str(bug_data["exception_stack"])

    gf_err = engine.replies["srv-gf"].get("error")
    assert isinstance(gf_err, dict)
    assert gf_err["data"]["code"] == "responses_not_kept"
    assert gf_err["data"]["retryable"] is False

    gf_retry_err = engine.replies["srv-gf-retry"].get("error")
    assert isinstance(gf_retry_err, dict)
    assert gf_retry_err["data"]["code"] == "navigation_failed"
    assert gf_retry_err["data"]["retryable"] is True


@pytest.mark.covers("story:11-1038", "story:11-1039", "story:11-1040")
def test_site_preferences_refused_in_flight_waiting_and_page_doc_rule() -> None:
    """SitePreferencesRefusedError, InFlightWait, page.lend, and doc rule."""
    from goodfetch_collie_client.generated.errors import (
        RefusedError,
        SitePreferencesRefusedError,
    )
    from goodfetch_foxhound.crawl import AsyncCrawlContext, CrawlContext
    from goodfetch_foxhound.generated.models import (
        CrawlRunProgress,
        InFlightPhase,
        InFlightWait,
    )

    for reason in ("robots_txt", "crawl_delay", "use_signals"):
        err = SitePreferencesRefusedError(
            f"refused by {reason}",
            url="https://1.access-policy.test/private/catalog/2",
            details={"reason": reason},
        )
        assert isinstance(err, RefusedError)
        assert err.code == "site_preferences_refused"
        assert err.retryable is False
        assert err.url == "https://1.access-policy.test/private/catalog/2"
        assert err.typed_details is not None
        assert err.typed_details.reason == reason

    progress = CrawlRunProgress.model_validate(
        {
            "run_id": "run-1479",
            "lifecycle": "running",
            "at": "2026-01-01T00:00:02Z",
            "epoch": 1,
            "pauses": [],
            "position": 1,
            "writer": "live",
            "in_flight": [
                {
                    "request_id": "req-1",
                    "url": "https://1.access-policy.test/catalog/1",
                    "phase": "waiting_for_permit",
                    "tier": "http",
                    "attempt": 1,
                    "started_at": "2026-01-01T00:00:01Z",
                    "waiting": {
                        "reason": "domain_delay",
                        "setting": {
                            "key": "politeness.domain.delay",
                            "value": 3500,
                            "layer": "run",
                        },
                    },
                }
            ],
            "last": False,
        }
    )
    assert progress.in_flight is not None
    req = progress.in_flight[0]
    assert req.phase == InFlightPhase.waiting_for_permit
    assert isinstance(req.waiting, InFlightWait)
    assert req.waiting.reason == "domain_delay"
    assert req.waiting.setting is not None
    assert req.waiting.setting.key == "politeness.domain.delay"
    assert req.waiting.setting.layer == "run"

    rule = (
        "Already navigated. The handler runs once the request's navigation has "
        "happened, so a route set on this page applies from its next navigation."
    )
    for cls in (AsyncCrawlContext, CrawlContext):
        doc = cls.page.__doc__
        collapsed = " ".join((doc or "").split())
        assert collapsed.startswith(rule), f"{cls.__name__}.page doc: {collapsed!r}"


def test_async_crawl_run_is_garbage_collected_without_registry_cycle() -> None:
    """Registering AsyncCrawlRun internals must not pin it via bound methods."""
    import gc
    import weakref

    from goodfetch_collie_client.generated.models import (
        Lifecycle,
        Product,
        RunId,
        RunStarted,
        StartedAs,
    )
    from goodfetch_foxhound.crawl_run import AsyncCrawlRun, CrawlRuns

    class _StubConnection:
        def serve(self, _method: str, _handler: object) -> None:
            pass

    crawl = AsyncCrawl()
    connection = cast("ClientConnection", _StubConnection())
    crawls = CrawlRuns(connection)
    started = RunStarted(
        run_id=RunId("run-gc-leak-check"),
        started_as=StartedAs.new,
        lifecycle=Lifecycle.running,
        needs=Product.foxhound,
    )

    def _make_ref() -> weakref.ref[AsyncCrawlRun]:
        run = AsyncCrawlRun(
            connection,
            started,
            crawl,
            crawls,
            seeds=[],
            detached=True,
            hold=False,
        )
        return weakref.ref(run)

    ref = _make_ref()
    gc.collect()
    gc.collect()
    assert ref() is None, "AsyncCrawlRun leaked after frame exit + gc.collect()"


class _DocTierLocatorsEngine(ByteStream):
    """In-memory engine serving `http` and `browser` locator + `page.read` calls."""

    def __init__(self, run_id: str) -> None:
        self._run_id = run_id
        self._incoming: list[bytes] = []
        self._buffer = b""
        self._ready = anyio.Event()
        self._closed = False
        self.seen_calls: list[tuple[str, dict[str, object]]] = []
        self.pushed_by_tier: dict[str, list[dict[str, object]]] = {}
        self.replies: dict[str, dict[str, object]] = {}
        self.handled = anyio.Event()

    def _push(self, message: dict[str, object]) -> None:
        self._incoming.append(f"{json.dumps(message)}\n".encode())
        self._ready.set()

    async def receive(self, max_bytes: int = 65536) -> bytes:
        del max_bytes
        while not self._incoming:
            if self._closed:
                raise anyio.EndOfStream
            self._ready = anyio.Event()
            await self._ready.wait()
        return self._incoming.pop(0)

    async def send(self, item: bytes | bytearray | memoryview) -> None:
        self._buffer += bytes(item)
        while b"\n" in self._buffer:
            line, self._buffer = self._buffer.split(b"\n", 1)
            if not line.strip():
                continue
            parsed: dict[str, object] = json.loads(line)
            msg_id = parsed.get("id")
            method = parsed.get("method")
            params = parsed.get("params")
            params_dict: dict[str, object] = (
                cast("dict[str, object]", params) if isinstance(params, dict) else {}
            )
            if isinstance(method, str):
                self.seen_calls.append((method, params_dict))
                if method == "hello":
                    self._push(
                        {
                            "jsonrpc": "2.0",
                            "id": msg_id,
                            "result": {
                                "protocol_version": "0.1",
                                "product": "foxhound",
                                "product_version": "0.0.0",
                                "engine_instance": "inst",
                            },
                        }
                    )
                elif method == "crawl.start":
                    self._push(
                        {
                            "jsonrpc": "2.0",
                            "id": msg_id,
                            "result": {
                                "run_id": self._run_id,
                                "lifecycle": "running",
                                "needs": "foxhound",
                                "started_as": "new",
                            },
                        }
                    )
                    for req_id, tier, page_id in (
                        ("req-http", "http", "page-http"),
                        ("req-browser", "browser", "page-browser"),
                    ):
                        self._push(
                            {
                                "jsonrpc": "2.0",
                                "id": f"srv-{req_id}",
                                "method": "crawl_request.handle",
                                "params": {
                                    "run_id": self._run_id,
                                    "crawl_request": {
                                        "id": req_id,
                                        "url": "https://sitemap-seed.test/books/1",
                                        "label": "book",
                                        "method": "GET",
                                        "depth": 0,
                                    },
                                    "attempt": 1,
                                    "lease_epoch": 1,
                                    "page_id": page_id,
                                    "session": {
                                        "id": "session-1",
                                        "proxy_tier": "none",
                                        "revalidate": False,
                                    },
                                    "tier": tier,
                                    "response": {
                                        "url": "https://sitemap-seed.test/books/1",
                                        "status": 200,
                                        "status_text": "OK",
                                        "headers": {"content-type": "text/html"},
                                        "encoding": "UTF-8",
                                        "request_id": f"doc-{req_id}",
                                        "from_service_worker": False,
                                        "redirect_chain": [],
                                    },
                                },
                            }
                        )
                elif method == "locator.count":
                    self._push({"jsonrpc": "2.0", "id": msg_id, "result": {"count": 1}})
                elif method == "locator.is_visible":
                    self._push(
                        {"jsonrpc": "2.0", "id": msg_id, "result": {"value": True}}
                    )
                elif method == "locator.is_hidden":
                    self._push(
                        {"jsonrpc": "2.0", "id": msg_id, "result": {"value": False}}
                    )
                elif method == "page.read":
                    self._push(
                        {
                            "jsonrpc": "2.0",
                            "id": msg_id,
                            "result": {
                                "values": {"title": "The Monograph"},
                                "value_transforms": {},
                                "unread": [],
                            },
                        }
                    )
                elif method == "crawl_request.push":
                    req_id = str(params_dict.get("crawl_request_id", ""))
                    tier = "http" if req_id == "req-http" else "browser"
                    records = params_dict.get("records")
                    self.pushed_by_tier[tier] = (
                        list(cast("list[dict[str, object]]", records))
                        if isinstance(records, list)
                        else []
                    )
                    self._push({"jsonrpc": "2.0", "id": msg_id, "result": {}})
                else:
                    self._push({"jsonrpc": "2.0", "id": msg_id, "result": {}})
            elif isinstance(msg_id, str) and msg_id.startswith("srv-"):
                self.replies[msg_id] = parsed
                if len(self.replies) == 2:
                    self.handled.set()

    async def send_eof(self) -> None:
        self._closed = True
        self._ready.set()

    async def aclose(self) -> None:
        self._closed = True
        self._ready.set()


@pytest.mark.covers("story:11-1026", "story:11-1027")
@pytest.mark.anyio
async def test_same_handler_uses_locators_and_page_read_on_http_and_browser() -> None:
    """Same handler runs `get_by_role`, `get_by_text`, and `page.read` on both tiers."""
    engine = _DocTierLocatorsEngine("run-1474-py")
    crawl = AsyncCrawl()
    book = crawl.label("book")
    books = crawl.dataset("books")

    @crawl.handle(book)
    async def read_book(ctx: AsyncCrawlContext[None]) -> None:
        heading = ctx.page.get_by_role("heading", level=1)
        count = await heading.count()
        visible = await heading.is_visible()
        hidden = await heading.is_hidden()
        read = await ctx.page.read({"title": _css("h1.title")})
        title = _text(read, "title")
        text_visible = await ctx.page.get_by_text(title, exact=True).is_visible()
        record: JSONObject = {
            "title": title,
            "heading_count": count,
            "heading_visible": visible,
            "heading_hidden": hidden,
            "text_visible": text_visible,
        }
        await ctx.push(books, record)

    foxhound = await async_connect_over(engine)
    run = await foxhound.start_crawl(
        crawl,
        seeds=[seed("https://sitemap-seed.test/books/1", book)],
        run_id="run-1474-py",
    )
    with anyio.fail_after(WAIT_SECONDS):
        await engine.handled.wait()
    await run.close()
    await foxhound.close()

    assert engine.pushed_by_tier["http"] == engine.pushed_by_tier["browser"]
    assert engine.pushed_by_tier["http"] == [
        {
            "title": "The Monograph",
            "heading_count": 1,
            "heading_visible": True,
            "heading_hidden": False,
            "text_visible": True,
        }
    ]
    assert [m for m, _ in engine.seen_calls if m == "run.start"] == []
    assert sorted(
        (params for method, params in engine.seen_calls if method == "locator.count"),
        key=lambda item: str(cast("dict[str, object]", item["locator"])["page_id"]),
    ) == [
        {
            "locator": {
                "page_id": "page-browser",
                "selector": "",
                "by": {"kind": "role", "role": "heading", "level": 1},
            }
        },
        {
            "locator": {
                "page_id": "page-http",
                "selector": "",
                "by": {"kind": "role", "role": "heading", "level": 1},
            }
        },
    ]


class _ClickDiscoveryEngine(ByteStream):
    """In-memory engine exercising click discovery and escalation."""

    def __init__(self, run_id: str, *, mode: str) -> None:
        self._run_id = run_id
        self._mode = mode
        self._queue: list[bytes] = []
        self._ready = anyio.Event()
        self._closed = False
        self._buffer = ""
        self.seen_calls: list[tuple[str, dict[str, object]]] = []
        self.replies: dict[str, dict[str, object]] = {}
        self.handled = anyio.Event()

    def _push(self, message: dict[str, object]) -> None:
        self._queue.append(f"{json.dumps(message)}\n".encode())
        self._ready.set()

    def _deliver(
        self,
        srv_id: str,
        req_id: str,
        label: str,
        tier: str,
        page_id: str,
        lease_epoch: int,
    ) -> None:
        self._push(
            {
                "jsonrpc": "2.0",
                "id": srv_id,
                "method": "crawl_request.handle",
                "params": {
                    "run_id": self._run_id,
                    "crawl_request": {
                        "id": req_id,
                        "url": "https://shop.test/page",
                        "label": label,
                        "method": "GET",
                        "depth": 0,
                    },
                    "attempt": 1,
                    "lease_epoch": lease_epoch,
                    "page_id": page_id,
                    "session": {
                        "id": "session-1",
                        "proxy_tier": "none",
                        "revalidate": False,
                    },
                    "tier": tier,
                    "response": {
                        "url": "https://shop.test/page",
                        "status": 200,
                        "status_text": "OK",
                        "headers": {"content-type": "text/html"},
                        "encoding": "UTF-8",
                        "request_id": f"doc-{srv_id}",
                        "from_service_worker": False,
                        "redirect_chain": [],
                    },
                },
            }
        )

    async def receive(self, max_bytes: int = 65536) -> bytes:
        del max_bytes
        while not self._queue:
            if self._closed:
                raise anyio.EndOfStream
            self._ready = anyio.Event()
            await self._ready.wait()
        return self._queue.pop(0)

    async def send(self, item: bytes) -> None:
        self._buffer += item.decode("utf-8")
        while "\n" in self._buffer:
            line, self._buffer = self._buffer.split("\n", 1)
            if not line.strip():
                continue
            parsed: dict[str, object] = json.loads(line)
            msg_id = parsed.get("id")
            method = parsed.get("method")
            params = parsed.get("params")
            params_dict: dict[str, object] = (
                cast("dict[str, object]", params) if isinstance(params, dict) else {}
            )
            if isinstance(method, str):
                self.seen_calls.append((method, params_dict))
                if method == "hello":
                    self._push(
                        {
                            "jsonrpc": "2.0",
                            "id": msg_id,
                            "result": {
                                "protocol_version": "0.1",
                                "product": "foxhound",
                                "product_version": "0.0.0",
                                "engine_instance": "inst",
                            },
                        }
                    )
                elif method == "crawl.start":
                    self._push(
                        {
                            "jsonrpc": "2.0",
                            "id": msg_id,
                            "result": {
                                "run_id": self._run_id,
                                "lifecycle": "running",
                                "needs": "foxhound",
                                "started_as": "new",
                            },
                        }
                    )
                    if self._mode == "click":
                        self._deliver(
                            "srv-browser",
                            "req-browser",
                            "home",
                            "browser",
                            "page-browser",
                            1,
                        )
                    else:
                        self._deliver(
                            "srv-auto-http",
                            "req-auto",
                            "auto_label",
                            "http",
                            "page-auto-http",
                            1,
                        )
                        self._deliver(
                            "srv-forced-http",
                            "req-forced",
                            "forced_label",
                            "http",
                            "page-forced-http",
                            1,
                        )
                        self._deliver(
                            "srv-open-tier",
                            "req-open",
                            "open_label",
                            "custom_tier",
                            "page-open",
                            1,
                        )
                elif method == "locator.count":
                    self._push({"jsonrpc": "2.0", "id": msg_id, "result": {"count": 2}})
                elif method == "locator.is_visible":
                    self._push(
                        {"jsonrpc": "2.0", "id": msg_id, "result": {"value": True}}
                    )
                elif method == "page.request":
                    self._push(
                        {
                            "jsonrpc": "2.0",
                            "id": msg_id,
                            "result": {
                                "url": "https://shop.test/api/status",
                                "status": 200,
                                "status_text": "OK",
                                "headers": {"content-type": "application/json"},
                                "encoding": "UTF-8",
                                "request_id": "sub-1",
                                "from_service_worker": False,
                                "redirect_chain": [],
                            },
                        }
                    )
                elif method == "crawl_request.enqueue_links_by_clicking_elements":
                    locator_raw = params_dict.get("locator")
                    page_id = (
                        cast("dict[str, object]", locator_raw).get("page_id")
                        if isinstance(locator_raw, dict)
                        else None
                    )
                    click_op = "crawl_request.enqueue_links_by_clicking_elements"
                    if page_id == "page-auto-http":
                        self._push(
                            {
                                "jsonrpc": "2.0",
                                "id": msg_id,
                                "error": {
                                    "code": -32000,
                                    "message": "escalated to browser",
                                    "data": {
                                        "code": "attempt_ended",
                                        "group": "program",
                                        "retryable": False,
                                        "reason": "escalated",
                                        "call": click_op,
                                        "tier": "http",
                                    },
                                },
                            }
                        )
                    elif page_id == "page-forced-http":
                        fix = "`fetch.tier: auto` or `fetch.tier: browser`"
                        self._push(
                            {
                                "jsonrpc": "2.0",
                                "id": msg_id,
                                "error": {
                                    "code": -32000,
                                    "message": "browser required",
                                    "data": {
                                        "code": "browser_required",
                                        "group": "program",
                                        "retryable": False,
                                        "key": "fetch.tier",
                                        "tier": "http",
                                        "label": "forced_label",
                                        "call": click_op,
                                        "fix": fix,
                                    },
                                },
                            }
                        )
                    else:
                        self._push(
                            {
                                "jsonrpc": "2.0",
                                "id": msg_id,
                                "result": {
                                    "links": [
                                        {
                                            "kind": "added",
                                            "id": "cr-1",
                                            "url": "https://shop.test/item/1",
                                        }
                                    ],
                                    "aborted": [
                                        {
                                            "kind": "unsafe_request_aborted",
                                            "method": "POST",
                                            "url": "https://shop.test/place-order",
                                        }
                                    ],
                                    "refused": [
                                        {
                                            "index": 2,
                                            "code": "deadline_exceeded",
                                            "message": "element disabled",
                                        }
                                    ],
                                },
                            }
                        )
                else:
                    self._push({"jsonrpc": "2.0", "id": msg_id, "result": {}})
            elif isinstance(msg_id, str) and msg_id.startswith("srv-"):
                self.replies[msg_id] = parsed
                if self._mode == "click":
                    self.handled.set()
                else:
                    if msg_id == "srv-auto-http":
                        self._deliver(
                            "srv-auto-browser",
                            "req-auto",
                            "auto_label",
                            "browser",
                            "page-auto-browser",
                            2,
                        )
                    if len(self.replies) == 4:
                        self.handled.set()

    async def send_eof(self) -> None:
        self._closed = True
        self._ready.set()

    async def aclose(self) -> None:
        self._closed = True
        self._ready.set()


@pytest.mark.covers(
    "story:11-1028", "operation:crawl_request.enqueue_links_by_clicking_elements"
)
@pytest.mark.anyio
async def test_async_enqueue_links_by_clicking_elements_and_validation() -> None:
    """Async `enqueue_links_by_clicking_elements` sends payload/options and checks."""
    other_crawl = AsyncCrawl()
    foreign = other_crawl.label("foreign")

    engine = _ClickDiscoveryEngine("run-1475-click-async", mode="click")
    crawl = AsyncCrawl()
    home = crawl.label("home")
    item = crawl.label(
        "item",
        payload={
            "type": "object",
            "properties": {"source": {"type": "string"}},
            "required": ["source"],
        },
    )
    observed: list[EnqueuedLinksByClickingElements] = []
    errors: list[Exception] = []

    @crawl.handle(home)
    async def handle_home(ctx: AsyncCrawlContext[None]) -> None:
        buttons = ctx.page.locator("button.nav")
        with pytest.raises(LabelUnknownError) as unknown:
            await ctx.enqueue_links_by_clicking_elements(buttons, foreign)
        errors.append(unknown.value)
        with pytest.raises(PayloadInvalidError) as invalid:
            await ctx.enqueue_links_by_clicking_elements(
                buttons, item, {"source": float("nan")}
            )
        errors.append(invalid.value)
        result = await ctx.enqueue_links_by_clicking_elements(
            buttons,
            item,
            {"source": "click"},
            include=["/item/*"],
            exclude=["/item/excluded"],
            limit=5,
            priority=3,
        )
        observed.append(result)

    @crawl.handle(item)
    async def handle_item(ctx: AsyncCrawlContext[JSONObject]) -> None:
        del ctx

    del handle_home, handle_item

    foxhound = await async_connect_over(engine)
    run = await foxhound.start_crawl(
        crawl,
        seeds=[seed("https://shop.test/page", home)],
        run_id="run-1475-click-async",
    )
    with anyio.fail_after(WAIT_SECONDS):
        await engine.handled.wait()
    await run.close()
    await foxhound.close()

    assert len(errors) == 2
    assert len(observed) == 1
    result = observed[0]
    assert isinstance(result, EnqueuedLinksByClickingElements)
    assert len(result.links) == 1
    assert result.aborted is not None and len(result.aborted) == 1
    assert isinstance(result.aborted[0], AbortedDiscoveryRequest)
    assert result.aborted[0].root.kind == "unsafe_request_aborted"
    assert result.aborted[0].root.method == "POST"
    assert result.aborted[0].root.url == "https://shop.test/place-order"
    assert result.refused is not None and len(result.refused) == 1
    assert isinstance(result.refused[0], DiscoveryClickRefusal)
    assert result.refused[0].index == 2
    assert [
        params
        for method, params in engine.seen_calls
        if method == "crawl_request.enqueue_links_by_clicking_elements"
    ] == [
        {
            "run_id": "run-1475-click-async",
            "crawl_request_id": "req-browser",
            "lease_epoch": 1,
            "locator": {"page_id": "page-browser", "selector": "button.nav"},
            "label": "item",
            "payload": {"source": "click"},
            "include": ["/item/*"],
            "exclude": ["/item/excluded"],
            "limit": 5,
            "priority": 3,
        }
    ]


@pytest.mark.covers(
    "story:11-1028", "operation:crawl_request.enqueue_links_by_clicking_elements"
)
def test_sync_enqueue_links_by_clicking_elements() -> None:
    """Sync `enqueue_links_by_clicking_elements` mirrors async behavior."""
    engine = _ClickDiscoveryEngine("run-1475-click-sync", mode="click")
    crawl = Crawl()
    home = crawl.label("home")
    found = crawl.label("found")
    done = threading.Event()
    observed: list[EnqueuedLinksByClickingElements] = []

    @crawl.handle(home)
    def handle_home(ctx: CrawlContext[None]) -> None:
        result = ctx.enqueue_links_by_clicking_elements(
            ctx.page.locator("button.nav"),
            found,
            include=["/item/*"],
            limit=3,
            priority=2,
        )
        observed.append(result)
        done.set()

    @crawl.handle(found)
    def handle_found(ctx: CrawlContext[None]) -> None:
        del ctx

    del handle_home, handle_found

    foxhound = connect_over(engine)
    run = foxhound.start_crawl(
        crawl,
        seeds=[seed("https://shop.test/page", home)],
        run_id="run-1475-click-sync",
    )
    assert done.wait(timeout=WAIT_SECONDS)
    run.close()
    foxhound.close()

    assert len(observed) == 1
    assert observed[0].aborted is not None
    assert observed[0].aborted[0].root.method == "POST"


@pytest.mark.covers(
    "story:11-1028", "operation:crawl_request.enqueue_links_by_clicking_elements"
)
@pytest.mark.anyio
async def test_escalation_browser_required_open_tier_and_questions_on_http() -> None:
    """Auto escalates with attempt unchanged; forced http fails `browser_required`."""
    engine = _ClickDiscoveryEngine("run-1475-esc-py", mode="escalation")
    crawl = AsyncCrawl()
    auto_label = crawl.label("auto_label")
    forced_label = crawl.label("forced_label")
    open_label = crawl.label("open_label")
    found = crawl.label("found")

    auto_seen: list[tuple[str, int]] = []
    forced_errors: list[BrowserRequiredError] = []
    open_tiers: list[str] = []
    http_answers: list[tuple[int, bool, int]] = []

    @crawl.handle(auto_label)
    async def handle_auto(ctx: AsyncCrawlContext[None]) -> None:
        auto_seen.append((ctx.tier(), ctx.request.attempt))
        await ctx.enqueue_links_by_clicking_elements(ctx.page.locator("button"), found)

    @crawl.handle(forced_label)
    async def handle_forced(ctx: AsyncCrawlContext[None]) -> None:
        count = await ctx.page.locator("button").count()
        visible = await ctx.page.locator("button").is_visible()
        sub = await ctx.page.request("https://shop.test/api/status")
        http_answers.append((count, visible, sub.status))
        try:
            await ctx.enqueue_links_by_clicking_elements(
                ctx.page.locator("button"), found
            )
        except BrowserRequiredError as error:
            forced_errors.append(error)
            raise

    @crawl.handle(open_label)
    async def handle_open(ctx: AsyncCrawlContext[None]) -> None:
        open_tiers.append(ctx.tier())

    @crawl.handle(found)
    async def handle_found(ctx: AsyncCrawlContext[None]) -> None:
        del ctx

    del handle_auto, handle_forced, handle_open, handle_found

    foxhound = await async_connect_over(engine)
    run = await foxhound.start_crawl(
        crawl,
        seeds=[seed("https://shop.test/page", auto_label)],
        run_id="run-1475-esc-py",
    )
    with anyio.fail_after(WAIT_SECONDS):
        await engine.handled.wait()
    await run.close()
    await foxhound.close()

    assert auto_seen == [("http", 1), ("browser", 1)]
    assert http_answers == [(2, True, 200)]
    assert open_tiers == ["custom_tier"]
    assert len(forced_errors) == 1
    assert forced_errors[0].typed_details is not None
    assert forced_errors[0].typed_details.tier == "http"
    assert forced_errors[0].typed_details.label == "forced_label"
    assert forced_errors[0].typed_details.key == "fetch.tier"
    assert forced_errors[0].fix is not None
    assert "fetch.tier" in forced_errors[0].fix

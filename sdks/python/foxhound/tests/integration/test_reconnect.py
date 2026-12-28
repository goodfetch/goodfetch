"""A remote Daemon's dropped link under `run.records` (spec 606, ticket #5118).

The Scripted engine, played as a Daemon over a WebSocket, drops the Client
mid-stream during `run.records`, then plays the rest of its script to the next
Client that connects. Both live `CrawlRun.records` and read-only
`CrawlRunView.records` (async on asyncio/Trio and sync) reconnect and resume
after the last received Record with remaining credits, keeping `fresh=True`
only before the first Record arrives and preserving `run_id`, `dataset`,
`through`, and `wall`. Non-resumable sequence streams such as
`key_value_store.keys` continue to raise `ConnectionLostError` on drop.
"""

from __future__ import annotations

from typing import TYPE_CHECKING

import anyio.to_thread
import pytest
from goodfetch_collie_client.generated.connection import WEBSOCKET_SUBPROTOCOL
from goodfetch_collie_client.generated.errors import ConnectionLostError
from goodfetch_collie_client.goodfetch_error import GoodfetchError
from goodfetch_foxhound import (
    AsyncCrawl,
    AsyncCrawlContext,
    AsyncFoxhound,
    Crawl,
    CrawlContext,
    Foxhound,
    seed,
)
from goodfetch_test_support import Product as ToolProduct
from goodfetch_test_support import (
    TestEnv,
    Way,
    scripted_engine_env,
    start_scripted_daemon,
    three_ways,
)
from pydantic import BaseModel

if TYPE_CHECKING:
    from collections.abc import Awaitable, Callable


async def _exit_code(wait: Callable[[], int]) -> int:
    return await anyio.to_thread.run_sync(wait)


async def _failure(call: Awaitable[object]) -> GoodfetchError:
    try:
        await call
    except GoodfetchError as error:
        return error
    msg = "expected GoodfetchError"
    raise AssertionError(msg)


ATTACHED = "sdk-python/connect/foxhound-accepted.json"
TOKEN = "remote-daemon-token"
RESUMES_RECORDS = "sdk-python/connect/remote-drop-resumes-records.json"
RESUMES_VIEW_RECORDS = "sdk-python/connect/remote-drop-resumes-view-records.json"
FAILS_NON_RESUMABLE_KV_KEYS = (
    "sdk-python/connect/remote-drop-fails-non-resumable-kv-keys.json"
)


class ProductItem(BaseModel):
    """One crawled product Record."""

    id: str
    name: str
    price: str


def _remote_env(test_env: TestEnv, address: str) -> dict[str, str]:
    return {
        **scripted_engine_env(test_env, ToolProduct.FOXHOUND, ATTACHED),
        "GOODFETCH_URL": f"ws://{address}",
        "GOODFETCH_TOKEN": TOKEN,
    }


@pytest.mark.covers("story:11-6")
@three_ways
async def test_crawl_run_records_resumes_across_pre_and_post_record_drops(
    way: Way, test_env: TestEnv
) -> None:
    """`CrawlRun.records` keeps `fresh` before first Record, then sets `after`."""
    daemon = start_scripted_daemon(
        test_env,
        RESUMES_RECORDS,
        "websocket",
        subprotocol=WEBSOCKET_SUBPROTOCOL,
    )
    env = _remote_env(test_env, daemon.address)

    if way is Way.SYNC:

        def run_sync() -> list[tuple[int, str]]:
            crawl = Crawl()
            listing = crawl.label("listing")
            products = crawl.dataset("products", schema=ProductItem, key=["id"])

            @crawl.handle(listing)
            def _handle(_ctx: CrawlContext[None]) -> None:
                return None

            with Foxhound.connect(env=env) as foxhound:
                run = foxhound.start_crawl(
                    crawl,
                    seeds=[seed("https://shop.test/a", listing)],
                    run_id="nightly",
                )
                with run.records(products, fresh=True) as stream:
                    got = [(rec.number, rec.value.id) for rec in stream]
                run.finish()
                return got

        received = await anyio.to_thread.run_sync(run_sync)
    else:
        crawl_async = AsyncCrawl()
        listing_a = crawl_async.label("listing")
        products_a = crawl_async.dataset("products", schema=ProductItem, key=["id"])

        @crawl_async.handle(listing_a)
        async def _handle_async(_ctx: AsyncCrawlContext[None]) -> None:
            return None

        async with AsyncFoxhound.connect(env=env) as foxhound:
            run = await foxhound.start_crawl(
                crawl_async,
                seeds=[seed("https://shop.test/a", listing_a)],
                run_id="nightly",
            )
            async with run.records(products_a, fresh=True) as stream:
                received = [(rec.number, rec.value.id) async for rec in stream]
            await run.finish()

    assert received == [(1, "P-0001"), (2, "P-0002")]
    assert await _exit_code(daemon.wait) == 0


@pytest.mark.covers("story:11-6")
@three_ways
async def test_crawl_run_view_records_preserves_through_and_wall_across_drops(
    way: Way, test_env: TestEnv
) -> None:
    """`CrawlRunView.records` keeps `through`/`wall`, drops `fresh` after Record 1."""
    daemon = start_scripted_daemon(
        test_env,
        RESUMES_VIEW_RECORDS,
        "websocket",
        subprotocol=WEBSOCKET_SUBPROTOCOL,
    )
    env = _remote_env(test_env, daemon.address)

    if way is Way.SYNC:

        def run_sync() -> list[tuple[int, str]]:
            crawl = Crawl()
            products = crawl.dataset("products", schema=ProductItem, key=["id"])
            with Foxhound.connect(env=env) as foxhound:
                view = foxhound.open_crawl_run("nightly")
                with view.records(products, through=5, wall=True, fresh=True) as stream:
                    return [(rec.number, rec.value.id) for rec in stream]

        received = await anyio.to_thread.run_sync(run_sync)
    else:
        crawl_async = AsyncCrawl()
        products_a = crawl_async.dataset("products", schema=ProductItem, key=["id"])
        async with AsyncFoxhound.connect(env=env) as foxhound:
            view = await foxhound.open_crawl_run("nightly")
            async with view.records(
                products_a, through=5, wall=True, fresh=True
            ) as stream:
                received = [(rec.number, rec.value.id) async for rec in stream]

    assert received == [(1, "P-0001"), (2, "P-0002")]
    assert await _exit_code(daemon.wait) == 0


@pytest.mark.covers("story:11-6", "error:connection_lost")
@three_ways
async def test_non_resumable_sequence_stream_raises_connection_lost_on_drop(
    way: Way, test_env: TestEnv
) -> None:
    """Non-resumable `key_value_store.keys` fails with `connection_lost` on drop."""
    daemon = start_scripted_daemon(
        test_env,
        FAILS_NON_RESUMABLE_KV_KEYS,
        "websocket",
        subprotocol=WEBSOCKET_SUBPROTOCOL,
    )
    env = _remote_env(test_env, daemon.address)

    if way is Way.SYNC:

        def run_sync() -> tuple[Exception, object]:
            with Foxhound.connect(env=env) as foxhound:
                view = foxhound.open_crawl_run("nightly")
                try:
                    with view.key_value_store.keys() as stream:
                        _ = list(stream)
                except ConnectionLostError as err:
                    listed = foxhound.call("run.list", {})
                    return err, listed
                msg = "expected ConnectionLostError"
                raise AssertionError(msg)

        error, listed_after = await anyio.to_thread.run_sync(run_sync)
    else:
        async with AsyncFoxhound.connect(env=env) as foxhound:
            view = await foxhound.open_crawl_run("nightly")

            async def drain() -> list[str]:
                async with view.key_value_store.keys() as stream:
                    return [key async for key in stream]

            error = await _failure(drain())
            listed_after = await foxhound.call("run.list", {})

    assert isinstance(error, ConnectionLostError)
    assert error.operation == "key_value_store.keys"
    assert listed_after == {"runs": []}
    assert await _exit_code(daemon.wait) == 0

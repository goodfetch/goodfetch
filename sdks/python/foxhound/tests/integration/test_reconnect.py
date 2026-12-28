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

import json
from typing import TYPE_CHECKING

import anyio.to_thread
import pytest
from goodfetch_collie import ConnectionLostError
from goodfetch_collie_client.generated.connection import WEBSOCKET_SUBPROTOCOL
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
    from pathlib import Path

    from goodfetch_collie import GoodfetchError


async def _exit_code(wait: Callable[[], int]) -> int:
    return await anyio.to_thread.run_sync(wait)


async def _failure(call: Awaitable[object]) -> GoodfetchError:
    from goodfetch_collie import GoodfetchError

    try:
        await call
    except GoodfetchError as error:
        return error
    msg = "expected GoodfetchError"
    raise AssertionError(msg)


ATTACHED = "sdk-python/connect/foxhound-accepted.json"
TOKEN = "remote-daemon-token"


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


def _hello_steps() -> list[dict[str, object]]:
    return [
        {
            "expect": {
                "method": "hello",
                "params": {
                    "protocol_version": "0.1",
                    "surface": "sdk_python",
                    "form": "python",
                    "needs": "foxhound",
                    "product_version": "0.0.0",
                    "log_level": "warn",
                    "token": TOKEN,
                },
            }
        },
        {
            "reply": {
                "result": {
                    "protocol_version": "0.1",
                    "product": "foxhound",
                    "product_version": "0.0.0",
                    "engine_instance": "0123456789abcdef",
                }
            }
        },
    ]


def _record_notification(
    call_id: int, number: int, item_id: str, name: str, price: str
) -> dict[str, object]:
    return {
        "send": {
            "notification": {
                "method": "$/record",
                "params": {
                    "id": call_id,
                    "record": {
                        "number": number,
                        "value": {"id": item_id, "name": name, "price": price},
                        "request_id": "2",
                        "url": f"https://shop.test/products/{item_id}",
                        "committed_at": "2026-01-01T00:00:00Z",
                        "provenance": {"request_id": "2"},
                    },
                },
            }
        }
    }


def _run_report(run_id: str) -> dict[str, object]:
    return {
        "run_id": run_id,
        "kind": "crawl",
        "lifecycle": "finished",
        "verdict": "verified",
        "completeness": "complete",
        "started_at": "2026-01-01T00:00:00Z",
        "ended_at": "2026-01-01T00:00:00Z",
        "usage": {
            "model": {
                "calls": 0,
                "tokens": 0,
                "input_tokens": 0,
                "cache_read_tokens": 0,
                "cache_write_tokens": 0,
                "output_tokens": 0,
                "reasoning_tokens": 0,
                "price": None,
            },
            "browser_time": 0,
            "proxy_bytes": 0,
            "requests": 0,
        },
    }


def _write_script(tmp_path: Path, name: str, steps: list[dict[str, object]]) -> str:
    path = tmp_path / name
    path.write_text(
        json.dumps({"description": name, "steps": steps}),
        encoding="utf-8",
    )
    return str(path)


@pytest.mark.covers("story:11-6")
@three_ways
async def test_crawl_run_records_resumes_across_pre_and_post_record_drops(
    way: Way, test_env: TestEnv, tmp_path: Path
) -> None:
    """`CrawlRun.records` keeps `fresh` before first Record, then sets `after`."""
    steps: list[dict[str, object]] = [
        *_hello_steps(),
        {
            "expect": {
                "method": "crawl.start",
                "params": {
                    "labels": {"listing": {}},
                    "datasets": [
                        {
                            "name": "products",
                            "schema": ProductItem.model_json_schema(),
                            "key": ["id"],
                        }
                    ],
                    "seeds": [{"url": "https://shop.test/a", "label": "listing"}],
                    "run_id": "nightly",
                },
            }
        },
        {
            "reply": {
                "result": {
                    "run_id": "nightly",
                    "lifecycle": "finished",
                    "needs": "foxhound",
                    "started_as": "ended",
                }
            }
        },
        # Link 1: run.records starts with fresh=True, drops before any Record arrives.
        {
            "expect": {
                "method": "run.records",
                "params": {
                    "run_id": "nightly",
                    "dataset": "products",
                    "fresh": True,
                },
            }
        },
        {"expect": {"method": "$/credit", "params": {"id": 2, "credits": 16}}},
        {"drop": {}},
        # Link 2: resends fresh=True and 16 credits; sends Record 1 then drops.
        *_hello_steps(),
        {
            "expect": {
                "method": "run.records",
                "params": {
                    "run_id": "nightly",
                    "dataset": "products",
                    "fresh": True,
                },
            }
        },
        {"expect": {"method": "$/credit", "params": {"id": 2, "credits": 16}}},
        _record_notification(2, 1, "P-0001", "Blue kettle", "12.34"),
        {"drop": {}},
        # Link 3: drops `fresh`, sets `after: 1`, 15 credits left; sends Record 2.
        *_hello_steps(),
        {
            "expect": {
                "method": "run.records",
                "params": {
                    "run_id": "nightly",
                    "dataset": "products",
                    "after": 1,
                },
            }
        },
        {"expect": {"method": "$/credit", "params": {"id": 2, "credits": 15}}},
        _record_notification(2, 2, "P-0002", "Red kettle", "23.45"),
        {"reply": {"result": {"count": 1, "last": 2}}},
        {"expect": {"method": "run.finish", "params": {"run_id": "nightly"}}},
        {"reply": {"result": _run_report("nightly")}},
    ]
    script = _write_script(tmp_path, "crawl-run-records-resume.json", steps)
    daemon = start_scripted_daemon(
        test_env,
        script,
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
    way: Way, test_env: TestEnv, tmp_path: Path
) -> None:
    """`CrawlRunView.records` keeps `through`/`wall`, drops `fresh` after Record 1."""
    steps: list[dict[str, object]] = [
        *_hello_steps(),
        # Link 1: open_crawl_run sends no RPC; view.records is call id 1.
        {
            "expect": {
                "method": "run.records",
                "params": {
                    "run_id": "nightly",
                    "dataset": "products",
                    "through": 5,
                    "wall": True,
                    "fresh": True,
                },
            }
        },
        {"expect": {"method": "$/credit", "params": {"id": 1, "credits": 16}}},
        {"drop": {}},
        # Link 2: pre-item drop preserves fresh=True, through=5, wall=True, 16 credits.
        *_hello_steps(),
        {
            "expect": {
                "method": "run.records",
                "params": {
                    "run_id": "nightly",
                    "dataset": "products",
                    "through": 5,
                    "wall": True,
                    "fresh": True,
                },
            }
        },
        {"expect": {"method": "$/credit", "params": {"id": 1, "credits": 16}}},
        _record_notification(1, 1, "P-0001", "Blue kettle", "12.34"),
        {"drop": {}},
        # Link 3: drops `fresh`, sets `after: 1`, keeps `through`/`wall`, 15 credits.
        *_hello_steps(),
        {
            "expect": {
                "method": "run.records",
                "params": {
                    "run_id": "nightly",
                    "dataset": "products",
                    "through": 5,
                    "wall": True,
                    "after": 1,
                },
            }
        },
        {"expect": {"method": "$/credit", "params": {"id": 1, "credits": 15}}},
        _record_notification(1, 2, "P-0002", "Red kettle", "23.45"),
        {"reply": {"result": {"count": 1, "last": 2}}},
    ]
    script = _write_script(tmp_path, "crawl-run-view-records-resume.json", steps)
    daemon = start_scripted_daemon(
        test_env,
        script,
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
    way: Way, test_env: TestEnv, tmp_path: Path
) -> None:
    """Non-resumable `key_value_store.keys` fails with `connection_lost` on drop."""
    steps: list[dict[str, object]] = [
        *_hello_steps(),
        {
            "expect": {
                "method": "key_value_store.keys",
                "params": {"run_id": "nightly"},
            }
        },
        {"expect": {"method": "$/credit", "params": {"id": 1, "credits": 16}}},
        {"drop": {}},
        *_hello_steps(),
        {
            "expect": {
                "method": "run.list",
                "params": {"_meta": {"raw": True}},
            }
        },
        {"reply": {"result": {"runs": []}}},
    ]
    script = _write_script(tmp_path, "non-resumable-kv-keys.json", steps)
    daemon = start_scripted_daemon(
        test_env,
        script,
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

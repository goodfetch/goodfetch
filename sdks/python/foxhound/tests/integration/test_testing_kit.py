"""Foxhound's testing kit (`AsyncTestEngine`, `TestEngine`, `run_handler`; issue 1501).

Covers tracer catalog crawl handler unit testing on inline and file-backed
documents across asyncio, Trio, sync `TestEngine` and stdlib `unittest`, every
`ended` kind plus unknown round-trip, setup errors, and clean teardown.
"""

from __future__ import annotations

import os
import subprocess
import sys
from pathlib import Path
from typing import TYPE_CHECKING

import anyio
import anyio.to_thread
import pytest
from foxhound_catalog import AsyncCatalog, Catalog
from goodfetch_collie_client.caller import result_of
from goodfetch_collie_client.generated.errors import (
    ClosedError,
    ResponseNotRecordedError,
    SettingInvalidError,
)
from goodfetch_foxhound import AsyncCrawl, Crawl, seed
from goodfetch_foxhound.generated.errors import (
    LabelUnhandledError,
    LabelUnknownError,
    PayloadInvalidError,
)
from goodfetch_foxhound.testing import (
    AsyncTestEngine,
    AttemptEnd,
    SavedResponse,
    TestEngine,
)
from goodfetch_test_support import Product as ToolProduct
from goodfetch_test_support import Way, three_ways
from pydantic import BaseModel

if TYPE_CHECKING:
    from collections.abc import Mapping

    from goodfetch_foxhound import AsyncCrawlContext, CrawlContext

pytestmark = pytest.mark.parametrize("product", [ToolProduct.FOXHOUND])

PROGRAMS = Path(__file__).parents[1] / "programs"
COLLIE_PROGRAMS = Path(__file__).parents[3] / "collie" / "tests" / "programs"

CATALOG_HTML = """<!doctype html>
<html>
  <body>
    <ul class="products">
      <li class="product" data-id="sku-1">
        <a href="/p/1">Alpha</a><span class="price">$12.50</span>
      </li>
      <li class="product" data-id="sku-2">
        <a href="/p/2">Beta</a><span class="price">$19.95</span>
      </li>
    </ul>
    <a rel="next" href="/catalog?page=2">Next</a>
  </body>
</html>"""


class ItemRecord(BaseModel):
    """Sample Dataset record schema for testing staged Records."""

    id: str
    count: int


class PagePayload(BaseModel):
    """Sample Label payload schema for testing run_handler payloads."""

    page: int


@pytest.mark.covers("story:11-1111")
@three_ways
async def test_run_handler_unit_tests_tracer_crawl_and_keeps_staged_outputs(
    way: Way, env: Mapping[str, str], tmp_path: Path
) -> None:
    """Tracer catalog handler works on inline & file documents across all 3 ways."""
    fixture = tmp_path / "catalog.html"
    fixture.write_text(CATALOG_HTML, encoding="utf-8")

    expected = [
        {"id": "sku-1", "name": "Alpha", "price": "12.50"},
        {"id": "sku-2", "name": "Beta", "price": "19.95"},
    ]

    if way is Way.SYNC:

        def _sync() -> None:
            catalog = Catalog()
            with TestEngine.start(env=env) as engine:
                inline = engine.run_handler(
                    catalog.crawl,
                    catalog.listing,
                    url="https://shop.test/catalog",
                    response=SavedResponse(
                        status=200,
                        content_type="text/html; charset=utf-8",
                        body=CATALOG_HTML,
                    ),
                )
                assert inline.ended.kind == "returned"
                assert inline.tier == "http"
                assert inline.records(catalog.products) == expected
                assert len(inline.enqueued) == 1

                from_file = engine.run_handler(
                    catalog.crawl,
                    catalog.listing,
                    url="https://shop.test/catalog",
                    response=SavedResponse(path=fixture),
                )
                assert from_file.ended.kind == "returned"
                assert from_file.records(catalog.products) == expected

                early_crawl = Crawl()
                item = early_crawl.label("item")
                items = early_crawl.dataset("items", schema=ItemRecord)

                @early_crawl.handle(item)
                def _early(ctx: CrawlContext[None]) -> None:
                    ctx.push(items, ItemRecord(id="a-1", count=3))
                    ctx.run.add_seed(seed("https://shop.test/extra", item))
                    ctx.run.key_value_store.set("seen", {"ok": True})
                    ctx.skip("ended early")

                early = engine.run_handler(
                    early_crawl,
                    item,
                    url="https://shop.test/item/1",
                    response=SavedResponse(body="<p>hi</p>", content_type="text/html"),
                )
                assert early.ended.kind == "skipped"
                assert early.ended.reason == "handler"
                assert early.ended.message == "ended early"
                assert early.records(items) == [ItemRecord(id="a-1", count=3)]
                assert len(early.seeds) == 1
                assert len(early.key_value_writes) == 1

        await anyio.to_thread.run_sync(_sync)
        return

    catalog = AsyncCatalog()
    async with AsyncTestEngine.start(env=env) as engine:
        inline = await engine.run_handler(
            catalog.crawl,
            catalog.listing,
            url="https://shop.test/catalog",
            response=SavedResponse(
                status=200,
                content_type="text/html; charset=utf-8",
                body=CATALOG_HTML,
            ),
        )
        assert inline.ended.kind == "returned"
        assert inline.tier == "http"
        assert inline.records(catalog.products) == expected
        assert len(inline.enqueued) == 1

        from_file = await engine.run_handler(
            catalog.crawl,
            catalog.listing,
            url="https://shop.test/catalog",
            response=SavedResponse(path=fixture),
        )
        assert from_file.ended.kind == "returned"
        assert from_file.records(catalog.products) == expected

        early_crawl = AsyncCrawl()
        item = early_crawl.label("item")
        items = early_crawl.dataset("items", schema=ItemRecord)

        @early_crawl.handle(item)
        async def _early_async(ctx: AsyncCrawlContext[None]) -> None:
            await ctx.push(items, ItemRecord(id="a-1", count=3))
            await ctx.run.add_seed(seed("https://shop.test/extra", item))
            await ctx.run.key_value_store.set("seen", {"ok": True})
            ctx.skip("ended early")

        early = await engine.run_handler(
            early_crawl,
            item,
            url="https://shop.test/item/1",
            response=SavedResponse(body="<p>hi</p>", content_type="text/html"),
        )
        assert early.ended.kind == "skipped"
        assert early.ended.reason == "handler"
        assert early.ended.message == "ended early"
        assert early.records(items) == [ItemRecord(id="a-1", count=3)]
        assert len(early.seeds) == 1
        assert len(early.key_value_writes) == 1


@pytest.mark.covers("story:11-1111")
def test_unittest_runner_runs_tracer_crawl_handler(env: Mapping[str, str]) -> None:
    """Stdlib `unittest` runs Foxhound's `TestEngine.run_handler` with no plugin."""
    child_env = {**os.environ, **env}
    child_env.pop("PYTHONSAFEPATH", None)
    existing = child_env.get("PYTHONPATH", "")
    extra = f"{PROGRAMS}{os.pathsep}{COLLIE_PROGRAMS}"
    child_env["PYTHONPATH"] = f"{extra}{os.pathsep}{existing}" if existing else extra
    ran = subprocess.run(
        [sys.executable, "-m", "unittest", "kit_unittest"],
        cwd=PROGRAMS,
        env=child_env,
        capture_output=True,
        text=True,
        check=False,
    )
    assert ran.returncode == 0, f"stdout={ran.stdout}\nstderr={ran.stderr}"


@pytest.mark.covers("story:11-1112")
@pytest.mark.anyio
async def test_run_handler_ended_kinds_unknown_round_trip_and_setup_errors(
    env: Mapping[str, str],
) -> None:
    """Every ended kind, unknown kind round-trip, and every setup error."""
    # Unknown AttemptEnd kind is kept as received and round-trips (ADR 0079).
    unknown = result_of(AttemptEnd, {"kind": "future_end", "extra": 7})
    assert unknown.root.kind == "unknown"
    assert unknown.root.tag == "future_end"
    assert unknown.model_dump(mode="json") == {
        "kind": "unknown",
        "tag": "future_end",
        "extra": 7,
    }

    crawl = AsyncCrawl()
    skipped = crawl.label("skipped")
    retried = crawl.label("retried")
    escalated = crawl.label("escalated")
    forced_http = crawl.label("forced_http", settings={"fetch": {"tier": "http"}})
    failing = crawl.label("failing")
    unhandled = crawl.label("unhandled")
    with_payload = crawl.label("with_payload", payload=PagePayload)

    @crawl.handle(skipped)
    async def _skip(ctx: AsyncCrawlContext[None]) -> None:
        ctx.skip("duplicate")

    @crawl.handle(retried)
    async def _retry(ctx: AsyncCrawlContext[None]) -> None:
        ctx.retry("back off")

    @crawl.handle(escalated)
    async def _esc(ctx: AsyncCrawlContext[None]) -> None:
        await ctx.page.evaluate("() => 1")

    @crawl.handle(forced_http)
    async def _forced(ctx: AsyncCrawlContext[None]) -> None:
        await ctx.page.evaluate("() => 1")

    @crawl.handle(failing)
    async def _fail(_ctx: AsyncCrawlContext[None]) -> None:
        msg = "boom in py handler"
        raise RuntimeError(msg)

    @crawl.handle(with_payload)
    async def _with_payload(_ctx: AsyncCrawlContext[PagePayload]) -> None:
        return None

    ok_html = SavedResponse(
        body="<html><body>ok</body></html>", content_type="text/html"
    )

    async with AsyncTestEngine.start(env=env) as engine:
        res_skip = await engine.run_handler(
            crawl, skipped, url="https://shop.test/s", response=ok_html
        )
        assert res_skip.ended.kind == "skipped"
        assert res_skip.ended.reason == "handler"
        assert res_skip.ended.message == "duplicate"

        res_retry = await engine.run_handler(
            crawl, retried, url="https://shop.test/r", response=ok_html
        )
        assert res_retry.ended.kind == "retry_requested"
        assert res_retry.ended.message == "back off"

        res_esc = await engine.run_handler(
            crawl, escalated, url="https://shop.test/e", response=ok_html
        )
        assert res_esc.ended.kind == "escalated"
        assert res_esc.ended.call == "evaluate"

        res_forced = await engine.run_handler(
            crawl, forced_http, url="https://shop.test/fh", response=ok_html
        )
        assert res_forced.ended.kind == "failed"
        assert res_forced.ended.error.code == "browser_required"

        res_blocked = await engine.run_handler(
            crawl,
            failing,
            url="https://shop.test/cf",
            response=SavedResponse(
                status=403,
                headers={"cf-mitigated": "challenge"},
                content_type="text/html",
                body="<title>Just a moment...</title>",
            ),
        )
        assert res_blocked.ended.kind == "blocked"

        res_failed = await engine.run_handler(
            crawl, failing, url="https://shop.test/f", response=ok_html
        )
        assert res_failed.ended.kind == "failed"
        assert res_failed.ended.error.code == "handler_failed"
        assert "boom in py handler" in res_failed.ended.error.message

        with pytest.raises(SettingInvalidError):
            await engine.run_handler(
                crawl,
                forced_http,
                url="https://shop.test/fh",
                tier="browser",
                response=ok_html,
            )

        with pytest.raises(PayloadInvalidError):
            await engine.run_handler(
                crawl,
                skipped,
                url="https://shop.test/s",
                payload={"unexpected": 1},
                response=ok_html,
            )

        with pytest.raises(ResponseNotRecordedError):
            await engine.run_handler(crawl, skipped, url="https://shop.test/missing")

        with pytest.raises(LabelUnhandledError):
            await engine.run_handler(
                crawl, unhandled, url="https://shop.test/u", response=ok_html
            )

        other = AsyncCrawl()
        foreign = other.label("foreign")
        with pytest.raises(LabelUnknownError):
            await engine.run_handler(
                crawl, foreign, url="https://shop.test/x", response=ok_html
            )

        res_payload = await engine.run_handler(
            crawl,
            with_payload,
            url="https://shop.test/p",
            payload=PagePayload(page=2),
            response=ok_html,
        )
        assert res_payload.ended.kind == "returned"


@pytest.mark.covers("story:11-1113")
@three_ways
async def test_engine_closes_connection_and_removes_home(
    way: Way, env: Mapping[str, str]
) -> None:
    """`TestEngine` / `AsyncTestEngine` closes its connection and deletes its home."""
    assert AsyncTestEngine.__test__ is False
    assert TestEngine.__test__ is False

    if way is Way.SYNC:

        def _sync() -> None:
            with TestEngine.start(env=env) as engine:
                home = engine.connection.engine.home
                conn = engine.connection
                assert home is not None
                assert Path(home).exists()
            assert not Path(home).exists()
            with pytest.raises(ClosedError):
                conn.start()

        await anyio.to_thread.run_sync(_sync)
        return

    async with AsyncTestEngine.start(env=env) as engine:
        home = engine.connection.engine.home
        conn = engine.connection
        assert home is not None
        assert await anyio.Path(home).exists()
    assert not await anyio.Path(home).exists()
    with pytest.raises(ClosedError):
        await conn.start()

"""Foxhound's testing kit (`AsyncTestEngine`, `TestEngine`, `run_handler`; issue 1501).

Covers tracer catalog crawl handler unit testing on inline and file-backed
documents across asyncio, Trio, sync `TestEngine` and stdlib `unittest`, every
`ended` kind plus unknown round-trip, setup errors, and clean teardown.
"""

from __future__ import annotations

import os
import subprocess
import sys
from datetime import UTC, datetime, timedelta
from pathlib import Path
from typing import TYPE_CHECKING, cast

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
from goodfetch_collie_client.generated.models import (
    PageField,
    Recording,
    RecordingMode,
)
from goodfetch_foxhound import (
    AsyncCrawl,
    AsyncFoxhound,
    Crawl,
    RequestChange,
    ResponseChange,
    seed,
)
from goodfetch_foxhound.generated.errors import (
    AttemptEndedError,
    HookUnknownError,
    LabelUnhandledError,
    LabelUnknownError,
    PayloadInvalidError,
)
from goodfetch_foxhound.generated.models import AttemptError
from goodfetch_foxhound.testing import (
    AsyncTestEngine,
    AttemptEnd,
    SavedResponse,
    TestEngine,
)
from goodfetch_test_support import Product as ToolProduct
from goodfetch_test_support import ProvingGround, Way, judge_task, three_ways
from pydantic import BaseModel, ConfigDict, Field

if TYPE_CHECKING:
    from collections.abc import Mapping

    from goodfetch_foxhound import (
        AsyncAfterResponseContext,
        AsyncBeforeRecordCommitContext,
        AsyncBeforeRequestContext,
        AsyncCrawlContext,
        AsyncPageHookContext,
        BeforeRequestContext,
        CrawlContext,
    )
    from goodfetch_foxhound.generated.models import CrawlRunReport
    from goodfetch_foxhound.generated.settings import CrawlSettings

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


class PageRecord(BaseModel):
    """Sample Dataset record schema for replay tests."""

    url: str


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
                assert inline.usage.model.calls == 0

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
                    ctx.enqueue("https://shop.test/item/2", item)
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
                assert len(early.enqueued) == 1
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
        assert inline.usage.model.calls == 0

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
            await ctx.enqueue("https://shop.test/item/2", item)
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
        assert len(early.enqueued) == 1
        assert len(early.seeds) == 1
        assert len(early.key_value_writes) == 1

        # Concurrent run_handler calls with identical (label, url) use request_id.
        concurrent_crawl = AsyncCrawl()
        same_label = concurrent_crawl.label("same")
        same_out = concurrent_crawl.dataset("out", schema=PageRecord)

        @concurrent_crawl.handle(same_label)
        async def _same_handler(ctx: AsyncCrawlContext[None]) -> None:
            read = await ctx.page.read(
                {
                    "tag": PageField.model_validate(
                        {"locator": {"kind": "css", "selector": "p"}}
                    )
                }
            )
            await ctx.push(same_out, PageRecord(url=str(read.values["tag"])))

        results: dict[str, list[PageRecord]] = {}

        async def _run_one(key: str, body: str) -> None:
            res = await engine.run_handler(
                concurrent_crawl,
                same_label,
                url="https://shop.test/same",
                response=SavedResponse(body=body, content_type="text/html"),
            )
            assert res.ended.kind == "returned"
            results[key] = res.records(same_out)

        async with anyio.create_task_group() as tg:
            tg.start_soon(_run_one, "a", "<p>alpha</p>")
            tg.start_soon(_run_one, "b", "<p>beta</p>")

        assert results["a"] == [PageRecord(url="alpha")]
        assert results["b"] == [PageRecord(url="beta")]


@pytest.mark.covers("story:11-1111")
def test_unittest_runner_runs_tracer_crawl_handler(env: Mapping[str, str]) -> None:
    """Stdlib `unittest` runs Foxhound's `TestEngine.run_handler` with no plugin."""
    child_env = {**os.environ, **env}
    host_path = os.environ.get("PATH")
    if host_path and not child_env.get("PATH"):
        child_env["PATH"] = host_path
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

        with pytest.raises(SettingInvalidError) as tier_err:
            await engine.run_handler(
                crawl,
                forced_http,
                url="https://shop.test/fh",
                tier="browser",
                response=ok_html,
            )
        assert tier_err.value.typed_details is not None
        assert tier_err.value.typed_details.key == "fetch.tier"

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


@pytest.fixture
def proving_ground_seed() -> int:
    """Proving Ground seed matching the catalog crawl tests."""
    return 1467


@pytest.mark.covers("story:11-1115", "story:11-1116")
@three_ways
async def test_replays_recorded_catalog_crawl_offline_without_politeness_delay(
    way: Way,
    env: Mapping[str, str],
    proving_ground: ProvingGround,
    tmp_path: Path,
) -> None:
    """Proving Ground catalog crawl records once and replays offline with 0 requests."""
    start = await anyio.to_thread.run_sync(proving_ground.start_url, "catalog/1")
    warc_path = tmp_path / f"catalog-{way.value}.warc"
    resolve = {host: [addr] for host, addr in proving_ground.resolve.items()}
    live_settings: CrawlSettings = {
        "fetch": {"tier": "http"},
        "network": {"resolve": resolve},
        "egress": {"private_ranges": list(resolve)},
        "crawl": {"handler": {"concurrency": 1}},
        "politeness": {"domain": {"delay": timedelta(0)}},
    }
    # A 300 s per-domain delay on a sequential multi-page crawl exceeds the
    # 60 s run timeout by 5x, so finishing proves replay bypassed Politeness
    # without asserting wall-clock elapsed duration (ADR 0064).
    replay_settings: CrawlSettings = {
        "fetch": {"tier": "http"},
        "crawl": {"handler": {"concurrency": 1}},
        "politeness": {
            "sharing": "shared",
            "domain": {"delay": timedelta(seconds=300), "concurrency": 1},
        },
    }
    replay_run_timeout = timedelta(seconds=60)

    live_catalog = AsyncCatalog()
    live_records: list[object] = []
    async with AsyncFoxhound.connect(env=env) as foxhound:
        live_run = await foxhound.start_crawl(
            live_catalog.crawl,
            seeds=[seed(start, live_catalog.listing)],
            recording=Recording(mode=RecordingMode.record, path=str(warc_path)),
            settings=live_settings,
        )
        live_report = await live_run.finish()
        assert live_report.lifecycle == "finished"
        async with live_run.records(live_catalog.products) as read:
            live_records = [rec.value async for rec in read]

    live_obs = len(
        cast(
            "list[object]",
            (await anyio.to_thread.run_sync(proving_ground.observations))["requests"],
        )
    )
    assert live_obs > 0
    answer = await anyio.to_thread.run_sync(
        judge_task, proving_ground, "catalog/1", live_records
    )
    assert answer.outcome == "verified", answer

    if way is Way.SYNC:

        def _sync_replay() -> tuple[CrawlRunReport, list[object], bool]:
            sync_catalog = Catalog()
            with TestEngine.start(env=env) as engine:
                home = engine.connection.engine.home
                assert home is not None
                run = engine.connection.start_crawl(
                    sync_catalog.crawl,
                    seeds=[seed(start, sync_catalog.listing)],
                    recording=Recording(mode=RecordingMode.replay, path=str(warc_path)),
                    timeout=replay_run_timeout,
                    settings=replay_settings,
                )
                report = run.finish()
                with run.records(sync_catalog.products) as read:
                    records: list[object] = [rec.value for rec in read]
                politeness_written = any(Path(home).rglob("politeness.sqlite*"))
                return report, records, politeness_written

        (
            replay_report,
            replay_records,
            politeness_written,
        ) = await anyio.to_thread.run_sync(_sync_replay)
    else:
        replay_catalog = AsyncCatalog()
        async with AsyncTestEngine.start(env=env) as engine:
            home = engine.connection.engine.home
            assert home is not None
            replay_run = await engine.connection.start_crawl(
                replay_catalog.crawl,
                seeds=[seed(start, replay_catalog.listing)],
                recording=Recording(mode=RecordingMode.replay, path=str(warc_path)),
                timeout=replay_run_timeout,
                settings=replay_settings,
            )
            replay_report = await replay_run.finish()
            async with replay_run.records(replay_catalog.products) as read:
                replay_records = [rec.value async for rec in read]
            politeness_written = await anyio.to_thread.run_sync(
                lambda: any(Path(home).rglob("politeness.sqlite*"))
            )

    after_obs = len(
        cast(
            "list[object]",
            (await anyio.to_thread.run_sync(proving_ground.observations))["requests"],
        )
    )
    assert after_obs == live_obs
    assert replay_records == live_records
    assert replay_report.lifecycle == "finished"
    assert not politeness_written
    rec_report = replay_report.recording
    assert rec_report is not None
    assert rec_report.mode == "replay"
    assert list(rec_report.misses or []) == []
    assert rec_report.responses_used >= 2
    assert rec_report.recorded_from is not None
    assert rec_report.recorded_to is not None
    assert rec_report.written_by


@pytest.mark.covers("story:11-1115", "story:11-1116")
@pytest.mark.anyio
async def test_empty_default_replay_missing_url_nearest_and_old_recording_report(
    env: Mapping[str, str], tmp_path: Path
) -> None:
    """Empty default replay, missing URL nearest match, and old recording metadata."""
    old_warc = tmp_path / "old.warc"
    old_warc.write_bytes(
        b"WARC/1.1\r\n"
        b"WARC-Type: warcinfo\r\n"
        b"WARC-Record-ID: <urn:uuid:00000000-0000-0000-0000-000000000301>\r\n"
        b"WARC-Date: 2020-01-05T09:00:00Z\r\n"
        b"Content-Type: application/warc-fields\r\n"
        b"Content-Length: 23\r\n\r\n"
        b"software: goodfetch/0.1\r\n\r\n"
        b"WARC/1.1\r\n"
        b"WARC-Type: response\r\n"
        b"WARC-Record-ID: <urn:uuid:00000000-0000-0000-0000-000000000302>\r\n"
        b"WARC-Date: 2020-01-05T09:00:01Z\r\n"
        b"WARC-Target-URI: https://shop.test/items?id=1\r\n"
        b"Content-Type: application/http; msgtype=response\r\n"
        b"Content-Length: 53\r\n\r\n"
        b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n\r\n<p>ok</p>\r\n\r\n"
    )

    crawl = AsyncCrawl()
    page = crawl.label("page")
    pages = crawl.dataset("pages", schema=PageRecord)

    @crawl.handle(page)
    async def _handle(ctx: AsyncCrawlContext[None]) -> None:
        await ctx.push(pages, PageRecord(url=ctx.request.url))

    async with AsyncTestEngine.start(env=env) as engine:
        # 1. Default empty replay on AsyncTestEngine fails any site.
        empty_run = await engine.connection.start_crawl(
            crawl,
            seeds=[seed("https://unreachable.test/page", page)],
            settings={"fetch": {"tier": "http"}},
        )
        empty_report = await empty_run.finish()
        assert empty_report.recording is not None
        assert "GET https://unreachable.test/page" in list(
            empty_report.recording.misses or []
        )
        async with empty_run.outcomes() as out_stream:
            empty_outcomes = [item.root async for item in out_stream]
        assert len(empty_outcomes) == 1
        assert empty_outcomes[0].kind == "failed"
        assert empty_outcomes[0].error.code == "response_not_recorded"
        assert empty_outcomes[0].error.details is not None
        assert empty_outcomes[0].error.details["method"] == "GET"
        assert empty_outcomes[0].error.details["url"] == "https://unreachable.test/page"

        # 2. Old 2020 recording is reported (not failed), and query-diff missing URL
        #    fails response_not_recorded with method, url, and nearest.
        replay_run = await engine.connection.start_crawl(
            crawl,
            seeds=[
                seed("https://shop.test/items?id=1", page),
                seed("https://shop.test/items?id=2", page),
            ],
            recording=Recording(mode=RecordingMode.replay, path=str(old_warc)),
            settings={"fetch": {"tier": "http"}},
        )
        replay_report = await replay_run.finish()
        assert replay_report.lifecycle == "finished"
        assert replay_report.recording is not None
        assert replay_report.recording.responses_used == 1
        assert replay_report.recording.written_by == "goodfetch/0.1"
        expected_at = datetime(2020, 1, 5, 9, 0, 1, tzinfo=UTC)
        assert replay_report.recording.recorded_from == expected_at
        assert replay_report.recording.recorded_to == expected_at
        assert "GET https://shop.test/items?id=2" in list(
            replay_report.recording.misses or []
        )

        async with replay_run.outcomes() as out_stream:
            outcomes = [item.root async for item in out_stream]
        ok = next(
            o for o in outcomes if o.request.url == "https://shop.test/items?id=1"
        )
        assert ok.kind == "succeeded"
        missing = next(
            o for o in outcomes if o.request.url == "https://shop.test/items?id=2"
        )
        assert missing.kind == "failed"
        assert missing.error.code == "response_not_recorded"
        assert missing.error.details is not None
        assert missing.error.details["method"] == "GET"
        assert missing.error.details["url"] == "https://shop.test/items?id=2"
        assert missing.error.details["nearest"] == ["https://shop.test/items?id=1"]

        # 3. run_handler with `recording` (omitting `response`), `attempt`, and `depth`.
        meta_crawl = AsyncCrawl()
        meta_label = meta_crawl.label("meta")
        meta_out = meta_crawl.dataset("meta_out", schema=PageRecord)

        @meta_crawl.handle(meta_label)
        async def _meta_handler(ctx: AsyncCrawlContext[None]) -> None:
            read = await ctx.page.read(
                {
                    "text": PageField.model_validate(
                        {"locator": {"kind": "css", "selector": "p"}}
                    )
                }
            )
            await ctx.push(
                meta_out,
                PageRecord(
                    url=f"attempt={ctx.request.attempt};depth={ctx.request.depth};text={read.values['text']}"
                ),
            )

        meta_res = await engine.run_handler(
            meta_crawl,
            meta_label,
            url="https://shop.test/items?id=1",
            recording=old_warc,
            attempt=3,
            depth=2,
        )
        assert meta_res.ended.kind == "returned"
        assert meta_res.records(meta_out) == [
            PageRecord(url="attempt=3;depth=2;text=ok")
        ]
        assert meta_res.usage.model.calls == 0


class _HookItemPayload(BaseModel):
    page: int


class _HookItemRecord(BaseModel):
    id: str
    price: str


@pytest.mark.covers("story:11-1114")
@pytest.mark.anyio
async def test_run_hook_all_six_stages_endings_and_hook_unknown(
    env: Mapping[str, str],
) -> None:
    """run_hook covers all six stages, endings, hook_failed, and hook_unknown."""
    crawl = AsyncCrawl()
    item = crawl.label("item", payload=_HookItemPayload)
    items = crawl.dataset("items", schema=_HookItemRecord)

    leaked: list[AsyncBeforeRequestContext[_HookItemPayload]] = []

    @crawl.before_request(labels=[item], name="addToken")
    async def _add_token(
        ctx: AsyncBeforeRequestContext[_HookItemPayload],
    ) -> RequestChange:
        leaked.append(ctx)
        assert ctx.request.payload.page == 3
        assert ctx.request.attempt == 2
        prev = ctx.previous_error
        assert prev is not None
        assert prev.code == "response_unavailable"
        return {
            "url": "https://shop.test/items?page=3&signed=1",
            "headers": {"x-token": "ok", "x-drop": None},
        }

    @crawl.before_request(labels=[item], name="skipOld")
    async def _skip_old(ctx: AsyncBeforeRequestContext[_HookItemPayload]) -> None:
        ctx.skip("too old")

    @crawl.before_request(labels=[item], name="badHeader")
    async def _bad_header(
        _ctx: AsyncBeforeRequestContext[_HookItemPayload],
    ) -> RequestChange:
        return {"headers": {"host": "evil.test"}}

    @crawl.after_response(labels=[item], name="rewriteBody")
    async def _rewrite_body(
        ctx: AsyncAfterResponseContext[_HookItemPayload],
    ) -> ResponseChange:
        text = await ctx.response.text()
        return {"body": text.replace("raw", "clean")}

    @crawl.after_response(labels=[item], name="detectBlock")
    async def _detect_block(
        ctx: AsyncAfterResponseContext[_HookItemPayload],
    ) -> None:
        ctx.block("captcha", "captcha detected")

    @crawl.after_response(labels=[item], name="askRetry")
    async def _ask_retry(ctx: AsyncAfterResponseContext[_HookItemPayload]) -> None:
        ctx.retry("stale cache")

    @crawl.before_navigation(labels=[item], name="beforeNav")
    async def _before_nav(_ctx: AsyncPageHookContext[_HookItemPayload]) -> None:
        return None

    @crawl.after_navigation(labels=[item], name="afterNav")
    async def _after_nav(_ctx: AsyncPageHookContext[_HookItemPayload]) -> None:
        return None

    @crawl.page_ready(labels=[item], name="readPage")
    async def _read_page(ctx: AsyncPageHookContext[_HookItemPayload]) -> None:
        read = await ctx.page.read(
            {
                "title": PageField.model_validate(
                    {"locator": {"kind": "css", "selector": "h1"}}
                )
            }
        )
        assert read.values["title"] == "Shop"

    @crawl.before_record_commit(labels=[item], datasets=[items], name="normalizePrice")
    async def _normalize_price(
        ctx: AsyncBeforeRecordCommitContext[_HookItemRecord],
    ) -> _HookItemRecord:
        rec = ctx.record
        return _HookItemRecord(id=rec.id, price=rec.price.strip())

    @crawl.before_record_commit(labels=[item], datasets=[items], name="dropEmpty")
    async def _drop_empty(
        ctx: AsyncBeforeRecordCommitContext[_HookItemRecord],
    ) -> None:
        ctx.drop("empty")

    @crawl.before_record_commit(labels=[item], datasets=[items], name="rejectBad")
    async def _reject_bad(
        ctx: AsyncBeforeRecordCommitContext[_HookItemRecord],
    ) -> None:
        ctx.reject("bad price")

    @crawl.before_record_commit(labels=[item], datasets=[items], name="boomHook")
    async def _boom_hook(
        _ctx: AsyncBeforeRecordCommitContext[_HookItemRecord],
    ) -> None:
        raise RuntimeError("boom")

    html_doc = SavedResponse(
        status=200,
        content_type="text/html; charset=utf-8",
        body="<html><body><h1>Shop</h1><p>raw</p></body></html>",
    )

    async with AsyncTestEngine.start(env=env) as engine:
        r1 = await engine.run_hook(
            crawl,
            "addToken",
            label=item,
            url="https://shop.test/items",
            payload=_HookItemPayload(page=3),
            attempt=2,
            headers={"x-drop": "old"},
            previous_error=AttemptError(
                attempt=1, code="response_unavailable", message="503"
            ),
        )
        assert r1.stage == "before_request"
        assert r1.ended.kind == "answered"
        assert r1.ended.url == "https://shop.test/items?page=3&signed=1"
        assert r1.ended.headers == {"x-token": "ok", "x-drop": None}

        with pytest.raises(AttemptEndedError):
            leaked[0].skip("late")

        r_skip = await engine.run_hook(
            crawl,
            "skipOld",
            label=item,
            url="https://shop.test/items",
            payload=_HookItemPayload(page=1),
        )
        assert r_skip.ended.kind == "skipped"
        assert r_skip.ended.reason == "hook"
        assert r_skip.ended.message == "too old"

        r_forbid = await engine.run_hook(
            crawl,
            "badHeader",
            label=item,
            url="https://shop.test/items",
            payload=_HookItemPayload(page=1),
        )
        assert r_forbid.ended.kind == "failed"
        assert r_forbid.ended.error.code == "hook_failed"
        assert r_forbid.ended.error.details is not None
        assert r_forbid.ended.error.details.get("wrapped_code") == "header_forbidden"

        r_body = await engine.run_hook(
            crawl,
            "rewriteBody",
            label=item,
            url="https://shop.test/items",
            payload=_HookItemPayload(page=1),
            response=html_doc,
        )
        assert r_body.stage == "after_response"
        assert r_body.ended.kind == "answered"
        assert r_body.ended.body is not None

        r_block = await engine.run_hook(
            crawl,
            "detectBlock",
            label=item,
            url="https://shop.test/items",
            payload=_HookItemPayload(page=1),
            response=html_doc,
        )
        assert r_block.ended.kind == "blocked"
        assert r_block.ended.cause == "captcha"
        assert r_block.ended.message == "captcha detected"

        r_retry = await engine.run_hook(
            crawl,
            "askRetry",
            label=item,
            url="https://shop.test/items",
            payload=_HookItemPayload(page=1),
            response=html_doc,
        )
        assert r_retry.ended.kind == "retry_requested"
        assert r_retry.ended.message == "stale cache"

        for hook_name, expected_stage in (
            ("beforeNav", "before_navigation"),
            ("afterNav", "after_navigation"),
            ("readPage", "page_ready"),
        ):
            r_page = await engine.run_hook(
                crawl,
                hook_name,
                label=item,
                url="https://shop.test/items",
                payload=_HookItemPayload(page=1),
                response=html_doc,
            )
            assert r_page.stage == expected_stage
            assert r_page.ended.kind == "answered"

        r_norm = await engine.run_hook(
            crawl,
            "normalizePrice",
            label=item,
            url="https://shop.test/items",
            payload=_HookItemPayload(page=1),
            dataset=items,
            record=_HookItemRecord(id="sku-1", price="  $12.50  "),
        )
        assert r_norm.stage == "before_record_commit"
        assert r_norm.ended.kind == "answered"
        assert r_norm.ended.record == {"id": "sku-1", "price": "$12.50"}

        r_drop = await engine.run_hook(
            crawl,
            "dropEmpty",
            label=item,
            url="https://shop.test/items",
            payload=_HookItemPayload(page=1),
            dataset=items,
            record={"id": "sku-1", "price": "$12.50"},
        )
        assert r_drop.ended.kind == "dropped"
        assert r_drop.ended.reason == "empty"

        r_reject = await engine.run_hook(
            crawl,
            "rejectBad",
            label=item,
            url="https://shop.test/items",
            payload=_HookItemPayload(page=1),
            dataset=items,
            record={"id": "sku-1", "price": "$12.50"},
        )
        assert r_reject.ended.kind == "rejected"
        assert r_reject.ended.reason == "bad price"

        r_boom = await engine.run_hook(
            crawl,
            "boomHook",
            label=item,
            url="https://shop.test/items",
            payload=_HookItemPayload(page=1),
            dataset=items,
            record={"id": "sku-1", "price": "$12.50"},
        )
        assert r_boom.ended.kind == "failed"
        assert r_boom.ended.error.code == "hook_failed"
        assert r_boom.ended.error.details is not None
        assert r_boom.ended.error.details.get("hook") == "boomHook"
        assert r_boom.ended.error.details.get("exception_message") == "boom"

        # Unknown Hook name raises HookUnknownError naming closest.
        with pytest.raises(HookUnknownError) as unknown:
            await engine.run_hook(crawl, "addTokn", url="https://shop.test/items")
        assert unknown.value.details == {"hook": "addTokn", "closest": "addToken"}

        # Empty crawl reports closest=None.
        empty = AsyncCrawl()
        with pytest.raises(HookUnknownError) as none_held:
            await engine.run_hook(empty, "addTokn", url="https://shop.test/items")
        assert none_held.value.details == {"hook": "addTokn", "closest": None}

        # Pydantic record with Field(alias=...) dumps by_alias=True on the wire.
        class _AliasedRecord(BaseModel):
            model_config = ConfigDict(populate_by_name=True)
            item_id: str = Field(alias="itemId")
            unit_price: str = Field(alias="unitPrice")

        alias_crawl = AsyncCrawl()
        alias_label = alias_crawl.label("item")
        alias_ds = alias_crawl.dataset("aliased", schema=_AliasedRecord)

        @alias_crawl.before_record_commit(
            datasets=[alias_ds], labels=[alias_label], name="trimAliased"
        )
        async def _trim_aliased(
            ctx: AsyncBeforeRecordCommitContext[_AliasedRecord],
        ) -> _AliasedRecord:
            rec = ctx.record
            return _AliasedRecord(itemId=rec.item_id, unitPrice=rec.unit_price.strip())

        r_alias = await engine.run_hook(
            alias_crawl,
            "trimAliased",
            label=alias_label,
            url="https://shop.test/items",
            dataset=alias_ds,
            record=_AliasedRecord(itemId="sku-9", unitPrice="  $9.99  "),
        )
        assert r_alias.ended.kind == "answered"
        assert r_alias.ended.record == {"itemId": "sku-9", "unitPrice": "$9.99"}

    # Sync TestEngine.run_hook twin.
    def _sync_check() -> None:
        sync_crawl = Crawl()
        sync_label = sync_crawl.label("item")

        @sync_crawl.before_request(labels=[sync_label], name="syncHeader")
        def _sync_header(_ctx: BeforeRequestContext[None]) -> RequestChange:
            return {"headers": {"x-sync": "1"}}

        with TestEngine.start(env=env) as sync_engine:
            res = sync_engine.run_hook(
                sync_crawl,
                "syncHeader",
                label=sync_label,
                url="https://shop.test/items",
            )
            assert res.ended.kind == "answered"
            assert res.ended.headers == {"x-sync": "1"}
            with pytest.raises(HookUnknownError) as sync_unknown:
                sync_engine.run_hook(
                    sync_crawl, "syncHead", url="https://shop.test/items"
                )
            assert sync_unknown.value.details == {
                "hook": "syncHead",
                "closest": "syncHeader",
            }

    await anyio.to_thread.run_sync(_sync_check)

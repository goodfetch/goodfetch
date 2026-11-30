"""A crawl inside a service (spec #611, issue #1504; ADRs 0049, 0078, 0080, 0093, 0102).

Proves four service guarantees in Python (asyncio and Trio via AnyIO):
1. One shared `AsyncFoxhound` connection and one module-level `AsyncCrawl`
   declared at module load serve concurrent calls on different `catalog`
   categories (`catalog/1` and `catalog/2`) plus a third later call, returning
   oracle-verified Records with distinct Run IDs and isolated Frontiers,
   Datasets and HTTP Sessions (`story:11-1120`).
2. Cancelling a caller's AnyIO task ends `finish()`'s wait, leaving the
   `async with` scope closes the Run at a resumable Checkpoint (shielded from
   the outer cancellation) and leaves zero live Runs (`story:11-1121`).
3. Per-call `timeout` and `limits` on `start_crawl` end a slow or large crawl
   early as `stopped` + `incomplete` with the reason named (`story:11-1128`).
4. Closing an `AsyncFoxhound` connected to a Daemon leaves the Daemon (same
   PID) and its Runs running, while closing an Attached connection stops the
   engine (`story:11-1129`).
"""

from __future__ import annotations

import subprocess
import sys
from datetime import timedelta
from typing import TYPE_CHECKING, cast
from urllib.parse import urlsplit, urlunsplit

import anyio
import anyio.to_thread
import pytest
from collie_calls import exit_code
from foxhound_catalog import LISTING_FIELDS
from goodfetch_collie_client.generated.errors import ClosedError, SettingInvalidError
from goodfetch_collie_client.generated.models import PageField
from goodfetch_collie_client.limits import Limits
from goodfetch_foxhound import AsyncCrawl, AsyncFoxhound, Crawl, Foxhound, seed
from goodfetch_foxhound.generated.models import CrawlDeclaration
from goodfetch_test_support import Product as ToolProduct
from goodfetch_test_support import judge_task

if TYPE_CHECKING:
    from collections.abc import Awaitable, Callable, Mapping

    from goodfetch_collie_client.generated.models import PageRead
    from goodfetch_collie_client.json_values import JSONObject
    from goodfetch_foxhound import AsyncCrawlContext, AsyncCrawlRun, CrawlContext
    from goodfetch_foxhound.crawl import Label
    from goodfetch_foxhound.generated.models import CrawlRunReport
    from goodfetch_foxhound.generated.settings import CrawlSettings
    from goodfetch_test_support import ProvingGround, TestEnv

PRODUCT_FIELDS: dict[str, PageField] = {
    "id": PageField.model_validate(
        {
            "locator": {"kind": "css", "selector": "article.product"},
            "attribute": "data-id",
        }
    ),
    "name": PageField.model_validate(
        {"locator": {"kind": "css", "selector": "article.product h1.name"}}
    ),
    "price": PageField.model_validate(
        {
            "locator": {"kind": "css", "selector": "article.product span.price"},
            "attribute": "data-price",
        }
    ),
}
"""Fields read from a `catalog/2` single-product page."""

COOKIE_FIELDS: dict[str, PageField] = {
    "text": PageField.model_validate({"locator": {"kind": "css", "selector": "main"}}),
}
"""Echoed cookie text on `cache.test/vary/<name>`."""

_COOKIE_TEXT_BY_RUN: dict[str, list[str]] = {}
"""Echoed cookie text observed per Run ID by the module-level service Crawl."""

_COOKIE_HOOKS_BY_URL: dict[str, Callable[[str], None]] = {}
"""Per-URL synchronization hooks for concurrent cookie isolation tests."""

_LISTING_HOOKS_BY_URL: dict[str, Callable[[], Awaitable[None]]] = {}
"""Listing hold hooks keeping Call 1 live on `1.catalog.test` while Call 2 runs."""

SERVICE_CRAWL = AsyncCrawl()
"""Declared once at module load and shared across concurrent service calls."""
LISTING_LABEL = SERVICE_CRAWL.label("listing")
PRODUCT_LABEL = SERVICE_CRAWL.label("product")
COOKIE_LABEL = SERVICE_CRAWL.label("cookie")
PRODUCTS_DATASET = SERVICE_CRAWL.dataset("products", key=["id"])


def _extract_listing_products(read: PageRead) -> list[JSONObject]:
    raw_ids: object = read.values.get("ids")
    raw_names: object = read.values.get("names")
    raw_prices: object = read.values.get("prices")
    if (
        not isinstance(raw_ids, list)
        or not isinstance(raw_names, list)
        or not isinstance(raw_prices, list)
    ):
        msg = "listing page missing product lists"
        raise ValueError(msg)
    ids = cast("list[object]", raw_ids)
    names = cast("list[object]", raw_names)
    prices = cast("list[object]", raw_prices)
    return [
        {"id": str(id_), "name": str(name), "price": str(price)}
        for id_, name, price in zip(ids, names, prices, strict=True)
    ]


@SERVICE_CRAWL.handle(LISTING_LABEL)
async def _handle_listing(context: AsyncCrawlContext[None]) -> None:
    hook = _LISTING_HOOKS_BY_URL.get(context.request.url)
    if hook is not None:
        await hook()
    read = await context.page.read(LISTING_FIELDS)
    for record in _extract_listing_products(read):
        await context.push(PRODUCTS_DATASET, record)
    next_page = read.values.get("next")
    if isinstance(next_page, str):
        await context.enqueue(next_page, LISTING_LABEL)


@SERVICE_CRAWL.handle(PRODUCT_LABEL)
async def _handle_product(context: AsyncCrawlContext[None]) -> None:
    read = await context.page.read(PRODUCT_FIELDS)
    record: JSONObject = {
        "id": str(read.values.get("id") or ""),
        "name": str(read.values.get("name") or ""),
        "price": str(read.values.get("price") or ""),
    }
    await context.push(PRODUCTS_DATASET, record)


@SERVICE_CRAWL.handle(COOKIE_LABEL)
async def _handle_cookie(context: AsyncCrawlContext[None]) -> None:
    read = await context.page.read(COOKIE_FIELDS)
    text = str(read.values.get("text") or "")
    _COOKIE_TEXT_BY_RUN.setdefault(context.run.id, []).append(text)
    hook = _COOKIE_HOOKS_BY_URL.get(context.request.url)
    if hook is not None:
        hook(text)


def _browser_processes(home: str) -> list[str]:
    """Return browser processes tied to `home` via `--user-data-dir=`."""
    if sys.platform == "win32":
        return []
    listed = subprocess.run(
        ["ps", "-axww", "-o", "pid=,args="],
        check=True,
        capture_output=True,
        text=True,
    )
    return [
        line
        for line in listed.stdout.splitlines()
        if home in line and "--user-data-dir=" in line
    ]


FAST_SETTINGS: CrawlSettings = {
    "fetch": {"tier": "http"},
    "politeness": {"domain": {"delay": timedelta(0), "concurrency": 2}},
}
"""Plain HTTP settings with zero domain delay for fast service crawl tests."""


def _cache_url(base_url: str, path: str) -> str:
    parts = urlsplit(base_url)
    port = f":{parts.port}" if parts.port is not None else ""
    return urlunsplit((parts.scheme, f"cache.test{port}", path, "", ""))


@pytest.fixture
def product() -> ToolProduct:
    """Run Foxhound's executable."""
    return ToolProduct.FOXHOUND


@pytest.fixture
def proving_ground_seed() -> int:
    """Seed matching the Rust and TypeScript service-crawl tests."""
    return 1467


@pytest.fixture
def with_browser() -> bool:
    """Serve each attempt a page on the test's Browser cache."""
    return True


async def _collect_products(run: AsyncCrawlRun) -> list[object]:
    async with run.records(PRODUCTS_DATASET) as stream:
        return [record.value async for record in stream]


async def _live_run_count(foxhound: AsyncFoxhound) -> int:
    listed = cast("dict[str, object]", await foxhound.call("run.list", {}))
    runs = cast("list[dict[str, object]]", listed["runs"])
    return sum(1 for row in runs if row.get("lifecycle") == "running")


async def _daemon_status(foxhound: AsyncFoxhound) -> dict[str, object]:
    return cast("dict[str, object]", await foxhound.call("daemon.status", {}))


@pytest.mark.covers("story:11-1120")
@pytest.mark.anyio
async def test_concurrent_service_calls_share_connection_with_isolated_runs(
    env: Mapping[str, str],
    proving_ground: ProvingGround,
) -> None:
    """Two concurrent calls and a third later call share one connection and Crawl."""
    listing_url = await anyio.to_thread.run_sync(proving_ground.start_url, "catalog/1")
    product_url = await anyio.to_thread.run_sync(proving_ground.start_url, "catalog/2")
    set_cookie_url = _cache_url(listing_url, "/cookie/call-one")
    check_call_two_cookie = _cache_url(listing_url, "/vary/call-two")
    check_call_three_cookie = _cache_url(listing_url, "/vary/call-three")

    results: dict[str, tuple[str, CrawlRunReport, list[object]]] = {}
    cookie_set = anyio.Event()
    call_two_done = anyio.Event()

    def _signal_cookie_set(text: str) -> None:
        if "Cookie: visitor=call-one." in text:
            cookie_set.set()

    async def _hold_listing_until_call_two() -> None:
        await call_two_done.wait()

    async def run_call(
        key: str,
        target_url: str,
        target_label: Label[None],
        cookie_url: str,
    ) -> None:
        async with await foxhound.start_crawl(
            SERVICE_CRAWL,
            seeds=[seed(target_url, target_label), seed(cookie_url, COOKIE_LABEL)],
            settings=FAST_SETTINGS,
        ) as run:
            report = await run.finish()
            records = await _collect_products(run)
            results[key] = (run.id, report, records)

    async def run_first() -> None:
        try:
            await run_call("first", listing_url, LISTING_LABEL, set_cookie_url)
        finally:
            cookie_set.set()

    async def run_second() -> None:
        try:
            await cookie_set.wait()
            await run_call("second", product_url, PRODUCT_LABEL, check_call_two_cookie)
        finally:
            call_two_done.set()

    _COOKIE_HOOKS_BY_URL[set_cookie_url] = _signal_cookie_set
    _LISTING_HOOKS_BY_URL[listing_url] = _hold_listing_until_call_two
    try:
        async with await AsyncFoxhound.connect(env=env) as foxhound:
            async with anyio.create_task_group() as group:
                group.start_soon(run_first)
                group.start_soon(run_second)
            _LISTING_HOOKS_BY_URL.pop(listing_url, None)
            await run_call("third", listing_url, LISTING_LABEL, check_call_three_cookie)
            live_after = await _live_run_count(foxhound)
    finally:
        _COOKIE_HOOKS_BY_URL.pop(set_cookie_url, None)
        _LISTING_HOOKS_BY_URL.pop(listing_url, None)
        call_two_done.set()

    id1, r1, recs1 = results["first"]
    id2, r2, recs2 = results["second"]
    id3, r3, recs3 = results["third"]

    assert r1.lifecycle == "finished"
    assert r2.lifecycle == "finished"
    assert r3.lifecycle == "finished"
    assert len({id1, id2, id3}) == 3

    assert r1.requests is not None and r1.requests.succeeded == 11
    assert r2.requests is not None and r2.requests.succeeded == 2
    assert r3.requests is not None and r3.requests.succeeded == 11

    assert len(recs1) == 100
    assert len(recs2) == 1
    assert len(recs3) == 100

    a1 = await anyio.to_thread.run_sync(judge_task, proving_ground, "catalog/1", recs1)
    a2 = await anyio.to_thread.run_sync(judge_task, proving_ground, "catalog/2", recs2)
    a3 = await anyio.to_thread.run_sync(judge_task, proving_ground, "catalog/1", recs3)
    assert a1.outcome == "verified", a1
    assert a2.outcome == "verified", a2
    assert a3.outcome == "verified", a3

    c1 = _COOKIE_TEXT_BY_RUN.get(id1, [])
    c2 = _COOKIE_TEXT_BY_RUN.get(id2, [])
    c3 = _COOKIE_TEXT_BY_RUN.get(id3, [])
    assert any("Cookie: visitor=call-one." in text for text in c1), c1
    assert any("Cookie: none." in text for text in c2), c2
    assert any("Cookie: none." in text for text in c3), c3
    assert live_after == 0


@pytest.mark.covers("story:11-1121")
@pytest.mark.anyio
async def test_cancelled_caller_task_stops_run_at_checkpoint_with_zero_leaks(
    env: Mapping[str, str],
    proving_ground: ProvingGround,
) -> None:
    """Cancelling the caller task ends finish() and leaving scope stops the Run."""
    # Prove the stopped Run is resumable from its Checkpoint and completes any
    # remaining pending work without leaking live Runs.
    listing_url = await anyio.to_thread.run_sync(proving_ground.start_url, "catalog/1")
    home = env["GOODFETCH_HOME"]
    page_two_entered = anyio.Event()
    handler_settled = anyio.Event()

    gated_crawl = AsyncCrawl()
    gated_listing = gated_crawl.label("listing")
    gated_products = gated_crawl.dataset("products", key=["id"])

    @gated_crawl.handle(gated_listing)
    async def handle_gated(context: AsyncCrawlContext[None]) -> None:
        if context.request.url.endswith("/catalog/2"):
            page_two_entered.set()
            try:
                await context.page.wait_for_function("() => false")
            finally:
                handler_settled.set()
            return
        read = await context.page.read(LISTING_FIELDS)
        for record in _extract_listing_products(read):
            await context.push(gated_products, record)
        next_page = read.values.get("next")
        if isinstance(next_page, str):
            await context.enqueue(next_page, gated_listing)

    del handle_gated

    run_id = "py-service-disconnect"
    disconnect_settings: CrawlSettings = {
        "fetch": {"tier": "browser"},
        "politeness": {"domain": {"delay": timedelta(0)}},
        "crawl": {"handler": {"concurrency": 1}},
    }
    async with await AsyncFoxhound.connect(env=env) as foxhound:
        cancelled_scope = anyio.CancelScope()

        async def caller_request() -> None:
            with cancelled_scope:
                async with await foxhound.start_crawl(
                    gated_crawl,
                    seeds=[seed(listing_url, gated_listing)],
                    run_id=run_id,
                    settings=disconnect_settings,
                ) as run:
                    await run.finish()

        with anyio.fail_after(30):
            async with anyio.create_task_group() as group:
                group.start_soon(caller_request)
                await page_two_entered.wait()
                if sys.platform != "win32":
                    assert await anyio.to_thread.run_sync(_browser_processes, home)
                cancelled_scope.cancel()

        assert cancelled_scope.cancelled_caught
        assert handler_settled.is_set()
        assert await anyio.to_thread.run_sync(_browser_processes, home) == []

        view = await foxhound.open_crawl_run(run_id)
        try:
            with anyio.fail_after(10):
                stopped = await view.report()
        finally:
            await view.close()
        assert stopped.lifecycle == "stopped"
        assert stopped.completeness == "incomplete"
        assert stopped.checkpoint is not None
        assert stopped.stop_reason is not None
        assert stopped.stop_reason.root.kind == "abort"
        assert getattr(stopped.stop_reason.root, "by", None) == "client"

        # Prove the stopped Run resumes from its Checkpoint and completes the catalog.
        async with await foxhound.start_crawl(
            SERVICE_CRAWL,
            seeds=[seed(listing_url, LISTING_LABEL)],
            run_id=run_id,
            settings={**FAST_SETTINGS, "crawl": {"keep_alive": True}},
        ) as resumed:
            assert resumed.started_as == "resumed"
            await resumed.retry_failed()
            completed = await resumed.finish()
        assert completed.lifecycle == "finished"
        assert completed.completeness == "complete"
        assert completed.requests is not None and completed.requests.succeeded == 10
        assert await _live_run_count(foxhound) == 0

    assert await anyio.to_thread.run_sync(_browser_processes, home) == []


@pytest.mark.covers("story:11-1128")
@pytest.mark.anyio
async def test_per_call_timeout_and_limits_end_slow_crawl_early(
    env: Mapping[str, str],
    proving_ground: ProvingGround,
) -> None:
    """Per-call timeout and limits end a slow or large crawl early as incomplete."""
    listing_url = await anyio.to_thread.run_sync(proving_ground.start_url, "catalog/1")
    product_url = await anyio.to_thread.run_sync(proving_ground.start_url, "catalog/2")

    async with await AsyncFoxhound.connect(env=env) as foxhound:
        with pytest.raises(SettingInvalidError):
            await foxhound.start_crawl(
                SERVICE_CRAWL,
                seeds=[seed(product_url, PRODUCT_LABEL)],
                timeout=timedelta(0),
                settings=FAST_SETTINGS,
            )

        slow_settings: CrawlSettings = {
            "fetch": {"tier": "http"},
            "politeness": {"domain": {"delay": timedelta(milliseconds=200)}},
        }
        async with await foxhound.start_crawl(
            SERVICE_CRAWL,
            seeds=[seed(listing_url, LISTING_LABEL)],
            timeout=timedelta(milliseconds=250),
            settings=slow_settings,
        ) as timed_out_run:
            timed_out = await timed_out_run.finish()
        assert timed_out.lifecycle == "stopped"
        assert timed_out.completeness == "incomplete"
        assert timed_out.stop_reason is not None
        assert timed_out.stop_reason.root.kind == "timeout"

        async with await foxhound.start_crawl(
            SERVICE_CRAWL,
            seeds=[seed(listing_url, LISTING_LABEL)],
            limits=Limits(requests=2),
            settings=FAST_SETTINGS,
        ) as limited_run:
            limited = await limited_run.finish()
            partial_records = await _collect_products(limited_run)
        assert limited.lifecycle == "stopped"
        assert limited.completeness == "incomplete"
        assert limited.stop_reason is not None
        assert limited.stop_reason.root.kind == "limit"
        assert getattr(limited.stop_reason.root, "usage_kind", None) == "requests"
        assert len(partial_records) < 100
        assert await _live_run_count(foxhound) == 0

    # Sync Foxhound.start_crawl also accepts timeout / timeout=None.
    def _sync_timeout_check() -> None:
        sync_crawl = Crawl()
        page_label = sync_crawl.label("page")

        @sync_crawl.handle(page_label)
        def _noop(context: CrawlContext[None]) -> None:
            del context

        with Foxhound.connect(
            env=env,
            settings={"timeout": {"run": timedelta(milliseconds=100)}},
        ) as sync_foxhound:
            with pytest.raises(SettingInvalidError):
                sync_foxhound.start_crawl(
                    sync_crawl,
                    seeds=[seed(product_url, page_label)],
                    timeout=timedelta(0),
                    settings=FAST_SETTINGS,
                )
            null_override_settings: CrawlSettings = {
                "fetch": {"tier": "http"},
                "politeness": {
                    "domain": {
                        "delay": timedelta(milliseconds=150),
                        "concurrency": 1,
                    }
                },
            }
            with sync_foxhound.start_crawl(
                sync_crawl,
                seeds=[
                    seed(_cache_url(listing_url, "/vary/py-null-1"), page_label),
                    seed(_cache_url(listing_url, "/vary/py-null-2"), page_label),
                ],
                timeout=None,
                settings=null_override_settings,
            ) as run:
                report = run.finish()
            assert report.lifecycle == "finished"
            assert report.completeness == "complete"
            assert report.requests is not None and report.requests.succeeded == 2

    await anyio.to_thread.run_sync(_sync_timeout_check)


@pytest.mark.covers("story:11-1129")
@pytest.mark.anyio
async def test_closing_foxhound_leaves_daemon_alive_but_stops_attached_engine(
    env: Mapping[str, str],
    test_env: TestEnv,
    proving_ground: ProvingGround,
) -> None:
    """Daemon close keeps Daemon and Runs alive; Attached close stops engine."""
    product_url = await anyio.to_thread.run_sync(proving_ground.start_url, "catalog/2")
    foxhound_bin = str(test_env.tools.path(ToolProduct.FOXHOUND.tool))

    # 1. Daemon connection close leaves Daemon and its Runs running.
    service: AsyncFoxhound | None = None
    observer: AsyncFoxhound | None = None
    try:
        service = await AsyncFoxhound.connect(env=env, engine="daemon")
        observer = await AsyncFoxhound.connect(env=env, engine="daemon")
        assert service.engine.kind == "daemon"
        assert observer.engine.kind == "daemon"

        before_status = await _daemon_status(observer)
        assert before_status["clients"] == 2

        detached_id = "py-service-detached-daemon"
        declaration = CrawlDeclaration.model_validate(
            {"labels": [{"name": "product"}], "datasets": []}
        )
        await service.start_crawl(
            declaration,
            seeds=[seed(product_url, "product")],
            run_id=detached_id,
            detached=True,
            settings={**FAST_SETTINGS, "crawl": {"keep_alive": True}},
        )
        observer_run = await observer.start()

        await service.close()

        after_status = await _daemon_status(observer)
        assert after_status["pid"] == before_status["pid"]
        assert after_status["clients"] == 1
        assert after_status["live_runs"] == 2

        finished_detached = cast(
            "dict[str, object]",
            await observer.call("run.finish", {"run_id": detached_id}),
        )
        assert finished_detached["lifecycle"] == "finished"
        await observer_run.finish()

        final_status = await _daemon_status(observer)
        assert final_status["live_runs"] == 0
    finally:
        if service is not None:
            await service.close()
        if observer is not None:
            await observer.close()
        if service is not None:
            stop = test_env.start([foxhound_bin, "daemon", "stop"], env=env)
            stopped_code = await exit_code(lambda: stop.wait(30))
            assert stopped_code == 0

    # 2. Attached connection close stops its engine and its live Run.
    attached = await AsyncFoxhound.connect(env=env, engine="attached")
    attached_run_id = "py-service-attached-run"
    try:
        assert attached.engine.kind == "attached"
        await attached.start_crawl(
            SERVICE_CRAWL,
            seeds=[seed(product_url, PRODUCT_LABEL)],
            run_id=attached_run_id,
            settings={**FAST_SETTINGS, "crawl": {"keep_alive": True}},
        )
        await attached.close()
        with pytest.raises(ClosedError):
            await attached.start()
    finally:
        await attached.close()

    async with await AsyncFoxhound.connect(env=env, engine="attached") as inspector:
        view = await inspector.open_crawl_run(attached_run_id)
        try:
            report = await view.report()
        finally:
            await view.close()
    assert report.lifecycle == "stopped"
    assert report.completeness == "incomplete"

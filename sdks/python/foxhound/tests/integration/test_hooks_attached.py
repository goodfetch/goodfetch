"""Proving Ground Attached tests for Python Crawl Hooks in code (ADR 0104).

Covers settings-before-code order, declaration order across single/mixed/unscoped
Hooks, typed Payloads and Records, and `hook_ineffective` for navigation Hooks
on forced `http` at Run start.
"""

from __future__ import annotations

import json
import shutil
from datetime import timedelta
from pathlib import Path
from typing import TYPE_CHECKING

import anyio
import anyio.to_thread
import pytest
from goodfetch_collie_client.generated.errors import (
    NavigationFailedError,
    SettingInvalidError,
)
from goodfetch_collie_client.generated.models import (
    SecretHeader,
    SecretHeader1,
    SessionId,
)
from goodfetch_collie_client.raw_call import carried_id
from goodfetch_foxhound import (
    AsyncAfterResponseContext,
    AsyncBeforeRecordCommitContext,
    AsyncBeforeRequestContext,
    AsyncCrawl,
    AsyncCrawlContext,
    AsyncFoxhound,
    AsyncPageHookContext,
    RequestChange,
    ResponseChange,
    seed,
)
from goodfetch_foxhound.generated.errors import HookIneffectiveError
from goodfetch_test_support import Product as ToolProduct
from pydantic import BaseModel, Field

if TYPE_CHECKING:
    from collections.abc import Mapping

    from goodfetch_foxhound.generated.settings import CrawlSettings
    from goodfetch_test_support import ProvingGround

SETTINGS: CrawlSettings = {
    "fetch": {"tier": "http"},
    "crawl": {"handler": {"concurrency": 1}},
}


class BookPayload(BaseModel):
    """Typed Payload for book pages."""

    shelf: int


class AuthorPayload(BaseModel):
    """Typed Payload for author pages."""

    code: str


class BookRecord(BaseModel):
    """Typed Record for titles Dataset."""

    title: str


@pytest.fixture
def product() -> ToolProduct:
    """The test runs Foxhound's executable."""
    return ToolProduct.FOXHOUND


@pytest.fixture
def proving_ground_seed() -> int:
    """Seed for the Proving Ground fixture."""
    return 1481


@pytest.fixture
def with_browser() -> bool:
    """Provide Proving Ground host routing in the test env."""
    return True


def _install_settings_hook_plugin(
    home: Path, scripted_bin: Path, plugin_name: str, hook_name: str
) -> None:
    policy = home / "0.0" / "operator-policy.toml"
    policy.parent.mkdir(parents=True, exist_ok=True)
    existing = (
        policy.read_text(encoding="utf-8") if policy.exists() else 'version = "0.1"\n'
    )
    policy.write_text(
        f"{existing}\n[settings.plugins.{plugin_name}]\nallow = true\n\n"
        f'[[settings.hooks]]\nname = "{hook_name}"\nstage = "before_request"\n'
        f'plugin = "{plugin_name}"\n',
        encoding="utf-8",
    )
    bundle = home / "plugins" / plugin_name / "1.0.0"
    bundle.mkdir(parents=True, exist_ok=True)
    shutil.copy2(scripted_bin, bundle / "plugin")
    (bundle / "script.json").write_text(
        json.dumps(
            {
                "hello": {
                    "protocol_version": "0.1",
                    "name": plugin_name,
                    "version": "1.0.0",
                    "kinds": [{"kind": "hook", "capabilities": []}],
                    "hook_stages": ["before_request"],
                    "network_level": "none",
                },
                "answers": {"hook.call": {"result": {}}},
            }
        ),
        encoding="utf-8",
    )
    (bundle / "goodfetch-plugin.json").write_text(
        json.dumps(
            {
                "manifest_version": "0.1",
                "name": plugin_name,
                "version": "1.0.0",
                "kinds": ["hook"],
                "hook_stages": ["before_request"],
                "protocol": {"min": "0.1", "max": "0.1"},
                "entrypoint": "plugin",
                "network_level": "none",
            }
        ),
        encoding="utf-8",
    )


@pytest.mark.covers("story:11-1041", "story:11-1042", "story:11-1045")
@pytest.mark.anyio
async def test_python_hooks_settings_before_code_and_scoping_on_proving_ground(
    env: Mapping[str, str], proving_ground: ProvingGround
) -> None:
    """Runs settings Hooks before code Hooks in order on Proving Ground."""
    start = await anyio.to_thread.run_sync(proving_ground.start_url, "catalog/1")
    home_str = env.get("GOODFETCH_HOME")
    engine_str = env.get("GOODFETCH_FOXHOUND_ENGINE_PATH")
    home = Path(home_str) if home_str else None
    scripted_bin = (
        Path(engine_str).parent / "goodfetch-scripted-plugin" if engine_str else None
    )
    has_settings_plugin = (
        home is not None and scripted_bin is not None and scripted_bin.exists()
    )
    if has_settings_plugin and home is not None and scripted_bin is not None:
        _install_settings_hook_plugin(
            home, scripted_bin, "py-order-probe", "settings_first"
        )

    async with await AsyncFoxhound.connect(env=env) as foxhound:
        # 1. Navigation Hook on Label forcing http fails start with hook_ineffective
        nav_crawl = AsyncCrawl()
        static_page = nav_crawl.label("static", settings={"fetch": {"tier": "http"}})

        @nav_crawl.handle(static_page)
        async def _static_handler(ctx: AsyncCrawlContext[None]) -> None:
            del ctx

        @nav_crawl.before_navigation(labels=[static_page], name="nav_http")
        async def _nav_hook(ctx: AsyncPageHookContext[None]) -> None:
            del ctx

        del _static_handler, _nav_hook
        with pytest.raises(HookIneffectiveError) as nav_err:
            await foxhound.start_crawl(
                nav_crawl, seeds=[seed(start, static_page)], settings=SETTINGS
            )
        assert nav_err.value.details["hook"] == "nav_http"
        assert nav_err.value.details["stage"] == "before_navigation"

        # 2. Scoped + mixed + unscoped Hooks run in declaration order after settings
        events: list[str] = []
        hook_session_id: SessionId | None = None
        handler_session_id: SessionId | None = None
        crawl = AsyncCrawl()
        book = crawl.label("book", payload=BookPayload)
        author = crawl.label("author", payload=AuthorPayload)
        titles = crawl.dataset("titles", schema=BookRecord)

        @crawl.before_request(labels=[book], name="first_book")
        async def first_book(ctx: AsyncBeforeRequestContext[BookPayload]) -> None:
            if has_settings_plugin and home is not None:
                trace = (
                    home / "0.0" / "runs" / ctx.run.id / "trace" / "plugin-calls.jsonl"
                )
                if trace.exists() and "py-order-probe" in trace.read_text(
                    encoding="utf-8"
                ):
                    events.append("settings_first")
            events.append(f"before:first_book:{ctx.request.payload.shelf}")

        @crawl.before_request(labels=[book, author], name="both")
        async def both(ctx: AsyncBeforeRequestContext[object]) -> None:
            events.append(f"before:both:{ctx.request.label}")

        @crawl.after_response(name="seen_resp")
        async def seen_resp(ctx: AsyncAfterResponseContext[object]) -> None:
            events.append(f"after:{ctx.request.label}:{ctx.response.status}")

        @crawl.page_ready(labels=[book], name="ready_book")
        async def ready_book(ctx: AsyncPageHookContext[BookPayload]) -> None:
            nonlocal hook_session_id
            sid = carried_id(ctx.page.session)
            assert isinstance(sid, SessionId)
            hook_session_id = sid
            events.append(f"page_ready:{ctx.request.payload.shelf}")

        @crawl.before_record_commit(
            datasets=[titles], labels=[book], name="check_title"
        )
        async def check_title(
            ctx: AsyncBeforeRecordCommitContext[BookRecord],
        ) -> None:
            events.append(f"record:{ctx.dataset}:{ctx.record.title}")

        @crawl.handle(book)
        async def handle_book(ctx: AsyncCrawlContext[BookPayload]) -> None:
            nonlocal handler_session_id
            sid = carried_id(ctx.page.session)
            assert isinstance(sid, SessionId)
            handler_session_id = sid
            await ctx.push(
                titles, BookRecord(title=f"shelf-{ctx.request.payload.shelf}")
            )

        @crawl.handle(author)
        async def handle_author(ctx: AsyncCrawlContext[AuthorPayload]) -> None:
            del ctx

        del (
            first_book,
            both,
            seen_resp,
            ready_book,
            check_title,
            handle_book,
            handle_author,
        )

        run = await foxhound.start_crawl(
            crawl,
            seeds=[
                seed(start, book, BookPayload(shelf=7)),
                seed(f"{start}?author=1", author, AuthorPayload(code="a1")),
            ],
            settings=SETTINGS,
        )
        report = await run.finish()
        assert report.requests is not None
        assert report.requests.succeeded == 2

        if has_settings_plugin:
            assert "settings_first" in events
            assert events.index("settings_first") < events.index("before:first_book:7")
        assert events.index("before:first_book:7") < events.index("before:both:book")
        assert events.index("before:both:book") < events.index("after:book:200")
        assert events.index("after:book:200") < events.index("page_ready:7")
        assert events.index("page_ready:7") < events.index("record:titles:shelf-7")
        assert "before:both:author" in events
        assert "after:author:200" in events
        assert sum(1 for e in events if e.startswith("before:first_book")) == 1
        assert hook_session_id is not None
        assert hook_session_id.root != ""
        assert hook_session_id == handler_session_id


class ItemRecord(BaseModel):
    """Typed Record with schema constraint (`price >= 1`) for #1482."""

    sku: str
    price: int = Field(ge=1)


@pytest.mark.anyio
@pytest.mark.covers("story:11-1043", "story:11-1044", "story:11-1061")
async def test_hook_returns_and_ending_calls_on_proving_ground(
    env: Mapping[str, str],
    proving_ground: ProvingGround,
) -> None:
    """Proves hook returns/endings, rejected_records, and dropped_by_reason."""
    rewrite_from = proving_ground.url("catalog.test", "/catalog/1")
    rewrite_to = proving_ground.url("catalog.test", "/catalog/2")
    skip_url = proving_ground.url("catalog.test", "/catalog/3")
    replace_url = proving_ground.url("catalog.test", "/catalog/4")
    block_url = proving_ground.url("catalog.test", "/catalog/5")
    retry_url = proving_ground.url("catalog.test", "/catalog/6")
    main_url = proving_ground.url("catalog.test", "/catalog/7")
    fail_stage_url = proving_ground.url("catalog.test", "/catalog/8")
    child_url = proving_ground.url("catalog.test", "/catalog/99")
    oos_url = proving_ground.url("news.test", "/news/1")

    async with await AsyncFoxhound.connect(
        env={
            **env,
            "GF_PY_HOOK_SECRET": "py-secret-value-1482",
        }
    ) as foxhound:
        crawl = AsyncCrawl()
        rewrite = crawl.label("rewrite")
        oos = crawl.label("oos")
        skip_lbl = crawl.label("skip_lbl")
        forbidden = crawl.label("forbidden")
        replace = crawl.label("replace")
        block_lbl = crawl.label("block_lbl")
        retry_lbl = crawl.label("retry_lbl")
        main = crawl.label("main")
        fail_stage = crawl.label("fail_stage")
        child = crawl.label("child")
        items = crawl.dataset("items", schema=ItemRecord)

        @crawl.before_request(labels=[rewrite], name="py_rewrite")
        async def py_rewrite(ctx: AsyncBeforeRequestContext[None]) -> RequestChange:
            del ctx
            return {
                "url": rewrite_to,
                "headers": {
                    "X-Added": "py-hook",
                    "X-Remove": None,
                    "X-Api-Key": SecretHeader(
                        SecretHeader1(form="value", placeholder="api_key")
                    ),
                },
            }

        @crawl.before_request(labels=[oos], name="py_oos")
        async def py_oos(ctx: AsyncBeforeRequestContext[None]) -> RequestChange:
            del ctx
            return {"url": oos_url}

        @crawl.before_request(labels=[skip_lbl], name="py_skip")
        async def py_skip(ctx: AsyncBeforeRequestContext[None]) -> RequestChange | None:
            ctx.skip("py skipped")

        @crawl.before_request(labels=[forbidden], name="py_forbidden")
        async def py_forbidden(ctx: AsyncBeforeRequestContext[None]) -> RequestChange:
            del ctx
            return {"headers": {"Host": "evil.test"}}

        @crawl.after_response(labels=[replace], name="py_replace")
        async def py_replace(ctx: AsyncAfterResponseContext[None]) -> ResponseChange:
            del ctx
            return {"body": "<html><body><h1>PY Replaced</h1></body></html>"}

        @crawl.after_response(labels=[block_lbl], name="py_block")
        async def py_block(
            ctx: AsyncAfterResponseContext[None],
        ) -> ResponseChange | None:
            ctx.block("rate_limit", "py soft block")

        retry_attempts: list[int] = []

        @crawl.after_response(labels=[retry_lbl], name="py_retry")
        async def py_retry(
            ctx: AsyncAfterResponseContext[None],
        ) -> ResponseChange | None:
            retry_attempts.append(ctx.request.attempt)
            if ctx.request.attempt == 1:
                ctx.retry("py retry once")
            return None

        @crawl.before_record_commit(datasets=[items], name="py_curate")
        async def py_curate(
            ctx: AsyncBeforeRecordCommitContext[ItemRecord],
        ) -> ItemRecord | None:
            if ctx.record.sku == "transform":
                return ItemRecord(sku="TRANSFORM_PY", price=77)
            if ctx.record.sku == "break_schema":
                return ItemRecord.model_construct(sku="break_schema", price=-2)
            if ctx.record.sku == "drop_me":
                ctx.drop("stale_py")
            if ctx.record.sku == "reject_me":
                ctx.reject("bad_margin_py")
            if ctx.record.sku == "raise_here":
                msg = "py record hook failed"
                raise RuntimeError(msg)
            return ctx.record

        replaced_heading = ""
        child_ran = False

        @crawl.handle(rewrite)
        async def h_rewrite(ctx: AsyncCrawlContext[None]) -> None:
            del ctx

        @crawl.handle(oos)
        async def h_oos(ctx: AsyncCrawlContext[None]) -> None:
            del ctx

        @crawl.handle(skip_lbl)
        async def h_skip(ctx: AsyncCrawlContext[None]) -> None:
            del ctx

        @crawl.handle(forbidden)
        async def h_forbidden(ctx: AsyncCrawlContext[None]) -> None:
            del ctx

        @crawl.handle(replace)
        async def h_replace(ctx: AsyncCrawlContext[None]) -> None:
            nonlocal replaced_heading
            replaced_heading = await ctx.page.content()

        @crawl.handle(block_lbl)
        async def h_block(ctx: AsyncCrawlContext[None]) -> None:
            del ctx

        @crawl.handle(retry_lbl)
        async def h_retry(ctx: AsyncCrawlContext[None]) -> None:
            del ctx

        @crawl.handle(main)
        async def h_main(ctx: AsyncCrawlContext[None]) -> None:
            await ctx.push(items, ItemRecord(sku="transform", price=10))
            await ctx.push(items, ItemRecord(sku="break_schema", price=10))
            await ctx.push(items, ItemRecord(sku="drop_me", price=10))
            await ctx.push(items, ItemRecord(sku="reject_me", price=10))

        @crawl.handle(fail_stage)
        async def h_fail(ctx: AsyncCrawlContext[None]) -> None:
            await ctx.push(items, ItemRecord(sku="before_raise", price=5))
            await ctx.push(items, ItemRecord(sku="raise_here", price=5))
            await ctx.enqueue(child_url, child)
            await ctx.run.key_value_store.set("py_staged_key", {"ok": True})

        @crawl.handle(child)
        async def h_child(ctx: AsyncCrawlContext[None]) -> None:
            nonlocal child_ran
            del ctx
            child_ran = True

        del (
            py_rewrite,
            py_oos,
            py_skip,
            py_forbidden,
            py_replace,
            py_block,
            py_retry,
            py_curate,
            h_rewrite,
            h_oos,
            h_skip,
            h_forbidden,
            h_replace,
            h_block,
            h_retry,
            h_main,
            h_fail,
            h_child,
        )

        run = await foxhound.start_crawl(
            crawl,
            seeds=[
                seed(rewrite_from, rewrite, headers={"X-Remove": "drop-me"}),
                seed(proving_ground.url("catalog.test", "/catalog/9"), oos),
                seed(skip_url, skip_lbl),
                seed(proving_ground.url("catalog.test", "/catalog/10"), forbidden),
                seed(replace_url, replace),
                seed(block_url, block_lbl),
                seed(retry_url, retry_lbl),
                seed(main_url, main),
                seed(fail_stage_url, fail_stage),
            ],
            settings={
                "fetch": {"tier": "http"},
                "crawl": {"handler": {"concurrency": 1}, "retry": {"max": 2}},
                "session": {"pool": {"max_size": 1}},
                "secrets": {
                    "placeholders": {
                        "api_key": {
                            "reference": "env:GF_PY_HOOK_SECRET",
                            "domains": ["catalog.test"],
                        }
                    }
                },
            },
        )
        report = await run.finish()
        assert "<h1>PY Replaced</h1>" in replaced_heading
        assert retry_attempts == [1, 2]
        assert not child_ran
        assert await run.key_value_store.get("py_staged_key") is None

        assert report.records is not None
        ds = next(r for r in report.records if r.dataset == "items")
        assert ds.committed == 1
        assert ds.dropped == 1
        assert ds.rejected == 2
        assert ds.dropped_by_reason == {"stale_py": 1}

        committed = [rec async for rec in run.records(items)]
        assert len(committed) == 1
        assert committed[0].value == ItemRecord(sku="TRANSFORM_PY", price=77)

        rejected = [rec async for rec in run.rejected_records(items)]
        assert len(rejected) == 2
        assert rejected[0].data == {"sku": "break_schema", "price": -2}
        assert rejected[0].hook == "py_curate"
        assert rejected[0].url == main_url
        assert rejected[1].data == {"sku": "reject_me", "price": 10}
        assert rejected[1].reason == "bad_margin_py"
        assert rejected[1].hook == "py_curate"
        assert rejected[1].url == main_url
        assert rejected[1].request_id == rejected[0].request_id


@pytest.mark.covers("story:11-1046", "story:11-1047", "story:11-1048")
@pytest.mark.anyio
async def test_hook_failures_retry_rules_and_label_timeout_on_proving_ground(
    proving_ground: ProvingGround,
    env: Mapping[str, str],
) -> None:
    """Proves hook_failed retries, Label timeout.hook, and outcomes/failed_requests."""
    async with await AsyncFoxhound.connect(env=env) as foxhound:
        crawl = AsyncCrawl()
        prog_no_retry = crawl.label("prog_no_retry")
        prog_retry = crawl.label(
            "prog_retry",
            settings={"crawl": {"retry": {"handler_failed": True}}},
        )
        wrapped_retry = crawl.label("wrapped_retry")
        wrapped_no_retry = crawl.label(
            "wrapped_no_retry",
            settings={"crawl": {"retry": {"handler_failed": True}}},
        )
        tight = crawl.label(
            "tight",
            settings={"timeout": {"hook": timedelta(milliseconds=1000)}},
        )

        prog_retry_calls = 0
        wrapped_retry_calls = 0
        tight_calls = 0

        @crawl.before_request(labels=[prog_no_retry], name="py_prog_no_retry")
        async def h_pnr(ctx: AsyncBeforeRequestContext[None]) -> None:
            del ctx
            msg = "py program boom"
            raise ValueError(msg)

        @crawl.before_request(labels=[prog_retry], name="py_prog_retry")
        async def h_pr(ctx: AsyncBeforeRequestContext[None]) -> None:
            nonlocal prog_retry_calls
            del ctx
            prog_retry_calls += 1
            if prog_retry_calls == 1:
                msg = "py retryable bug"
                raise RuntimeError(msg)

        @crawl.before_request(labels=[wrapped_retry], name="py_wrapped_retry")
        async def h_wr(ctx: AsyncBeforeRequestContext[None]) -> None:
            nonlocal wrapped_retry_calls
            del ctx
            wrapped_retry_calls += 1
            if wrapped_retry_calls == 1:
                raise NavigationFailedError("py net hiccup")

        @crawl.before_request(labels=[wrapped_no_retry], name="py_wrapped_no_retry")
        async def h_wnr(ctx: AsyncBeforeRequestContext[None]) -> None:
            del ctx
            raise SettingInvalidError("py bad setting")

        @crawl.before_request(labels=[tight], name="py_slow_hook")
        async def h_tight(ctx: AsyncBeforeRequestContext[None]) -> None:
            nonlocal tight_calls
            del ctx
            tight_calls += 1
            if tight_calls == 1:
                await anyio.sleep_forever()

        for lbl in (prog_no_retry, prog_retry, wrapped_retry, wrapped_no_retry, tight):

            @crawl.handle(lbl)
            async def _h(ctx: AsyncCrawlContext[None]) -> None:
                del ctx

            del _h

        del h_pnr, h_pr, h_wr, h_wnr, h_tight

        run = await foxhound.start_crawl(
            crawl,
            seeds=[
                seed(proving_ground.url("catalog.test", "/catalog/1"), prog_no_retry),
                seed(proving_ground.url("catalog.test", "/catalog/2"), prog_retry),
                seed(proving_ground.url("catalog.test", "/catalog/3"), wrapped_retry),
                seed(
                    proving_ground.url("catalog.test", "/catalog/4"),
                    wrapped_no_retry,
                ),
                seed(proving_ground.url("catalog.test", "/catalog/5"), tight),
            ],
            settings={
                "fetch": {"tier": "http"},
                "timeout": {"hook": timedelta(seconds=5)},
                "crawl": {"handler": {"concurrency": 1}, "retry": {"max": 2}},
            },
        )
        await run.finish()

        outcomes = [o.root async for o in run.outcomes()]
        by = {o.request.label: o for o in outcomes}

        pnr = by["prog_no_retry"]
        assert pnr.kind == "failed"
        assert pnr.attempts == 1
        assert pnr.error.code == "hook_failed"
        assert pnr.error.details is not None
        assert pnr.error.details["stage"] == "before_request"
        assert pnr.error.details["hook"] == "py_prog_no_retry"
        assert pnr.error.details["label"] == "prog_no_retry"
        assert pnr.error.details["exception_type"] == "ValueError"
        assert pnr.error.details["exception_message"] == "py program boom"
        assert pnr.error.details["wrapped_code"] is None

        assert by["prog_retry"].kind == "succeeded"
        assert by["prog_retry"].attempts == 2

        wr = by["wrapped_retry"]
        assert wr.kind == "succeeded"
        assert wr.attempts == 2
        assert wr.errors[0].details is not None
        assert wr.errors[0].details["wrapped_code"] == "navigation_failed"

        wnr = by["wrapped_no_retry"]
        assert wnr.kind == "failed"
        assert wnr.attempts == 1
        assert wnr.error.details is not None
        assert wnr.error.details["wrapped_code"] == "setting_invalid"

        ti = by["tight"]
        assert ti.kind == "succeeded"
        assert ti.attempts == 2
        assert ti.errors[0].code == "deadline_exceeded"
        assert ti.errors[0].details is not None
        assert ti.errors[0].details["limit"] == {
            "key": "timeout.hook",
            "value": 1000,
            "layer": "run",
            "origin": "settings",
        }

        failed_stream = [o async for o in run.outcomes(kinds=["failed"])]
        failed_list = await run.failed_requests()
        assert len(failed_stream) == 2
        assert len(failed_list) == 2

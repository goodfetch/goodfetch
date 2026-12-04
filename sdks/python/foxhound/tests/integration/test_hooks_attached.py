"""Proving Ground Attached tests for Python Crawl Hooks in code (ADR 0104).

Covers settings-before-code order, declaration order across single/mixed/unscoped
Hooks, typed Payloads and Records, and `hook_ineffective` for navigation Hooks
on forced `http` at Run start.
"""

from __future__ import annotations

import json
import shutil
from pathlib import Path
from typing import TYPE_CHECKING

import anyio.to_thread
import pytest
from goodfetch_foxhound import (
    AsyncAfterResponseContext,
    AsyncBeforeRecordCommitContext,
    AsyncBeforeRequestContext,
    AsyncCrawl,
    AsyncCrawlContext,
    AsyncFoxhound,
    AsyncPageHookContext,
    seed,
)
from goodfetch_foxhound.generated.errors import HookIneffectiveError
from goodfetch_test_support import Product as ToolProduct
from pydantic import BaseModel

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
    policy = home / "policy.toml"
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


@pytest.mark.browser
@pytest.mark.attached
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
        crawl = AsyncCrawl()
        book = crawl.label("book", payload=BookPayload)
        author = crawl.label("author", payload=AuthorPayload)
        titles = crawl.dataset("titles", schema=BookRecord)

        @crawl.before_request(labels=[book], name="first_book")
        async def first_book(ctx: AsyncBeforeRequestContext[BookPayload]) -> None:
            if has_settings_plugin and home is not None:
                trace = home / "runs" / ctx.run.id / "trace" / "plugin-calls.jsonl"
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

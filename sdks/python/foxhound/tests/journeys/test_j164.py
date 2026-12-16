"""J-164 on the `sdk-python` surface (ADRs 0020, 0063, 0069, 0086, 0093, 0110, 0117).

Golden scenario 06 (#1052): "Crawl static, script-rendered and scrolling pages
with one handler".
"""

from __future__ import annotations

import datetime
from typing import TYPE_CHECKING, Any, cast

import anyio.to_thread
from goodfetch_collie_client.generated.models import (
    Count,
    Lifecycle,
    PageField,
    UrlMatcher,
)
from goodfetch_foxhound import (
    AsyncCrawl,
    AsyncCrawlContext,
    AsyncFoxhound,
    Dataset,
    DatasetRecord,
    seed,
)
from goodfetch_foxhound.generated.models import TierChosen
from goodfetch_test_support import JourneyRun, journey
from pydantic import BaseModel

if TYPE_CHECKING:
    from goodfetch_foxhound import AsyncCrawlRun
    from goodfetch_foxhound.generated.models import CrawlRequestOutcome
    from goodfetch_foxhound.generated.settings import CrawlSettings
    from goodfetch_test_support import ProvingGround

RUN_ID = "mixed-tier-scenario-06"


class QuoteRecord(BaseModel):
    """One extracted quote/item record."""

    source: str
    id: str
    text: str


def _settings_for(proving_ground: ProvingGround) -> CrawlSettings:
    resolve = {host: [address] for host, address in proving_ground.resolve.items()}
    return {
        "fetch": {"tier": "auto", "http_from": "learned"},
        "browser": {"block_resources": ["image", "font"]},
        "consent": {"handling": "off"},
        "politeness": {
            "domain": {"concurrency": 1, "delay": datetime.timedelta(0)},
            "backoff": {"enabled": False},
        },
        "crawl": {
            "handler": {"concurrency": 1},
            "retry": {"max": 0},
        },
        "network": {"resolve": resolve},
        "egress": {"private_ranges": list(resolve)},
    }


def _string_list(values: dict[str, Any], field: str) -> list[str]:
    raw: object = values.get(field)
    if not isinstance(raw, list):
        return []
    entries = cast("list[object]", raw)
    return [entry for entry in entries if isinstance(entry, str)]


def _host_of(request: dict[str, object]) -> str:
    host = cast("str", request.get("host", ""))
    return host.split(":", 1)[0]


def _target_of(request: dict[str, object]) -> str:
    return cast("str", request.get("target", ""))


async def _handle_page(
    context: AsyncCrawlContext[None],
    quotes: Dataset[QuoteRecord],
) -> None:
    url = context.request.url
    label = context.request.label
    if label in {"scroll", "scroll_api"}:
        response = await context.kept_response(
            UrlMatcher.model_validate({"kind": "glob", "pattern": "**/api/feed/1"}),
            timeout=datetime.timedelta(seconds=15),
        )
        body = await response.json()
        assert isinstance(body, dict)
        raw_items = body.get("items")
        assert isinstance(raw_items, list)
        if not raw_items:
            msg = "scrolling feed returned no items"
            raise RuntimeError(msg)
        for item in raw_items:
            assert isinstance(item, dict)
            item_id = item.get("id")
            item_name = item.get("name")
            assert isinstance(item_id, str)
            assert isinstance(item_name, str)
            await context.push(
                quotes, QuoteRecord(source=url, id=item_id, text=item_name)
            )
        return
    if label == "pictured":
        read = await context.page.read(
            {
                "heading": PageField.model_validate(
                    {"locator": {"kind": "css", "selector": "h1"}}
                )
            }
        )
        heading = read.values.get("heading")
        assert isinstance(heading, str)
        await context.push(quotes, QuoteRecord(source=url, id=url, text=heading))
        return
    await context.page.locator("li.product, li.item").wait_for_count(
        Count(min=1), timeout=datetime.timedelta(seconds=3)
    )
    read = await context.page.read(
        {
            "items": PageField.model_validate(
                {
                    "list": {
                        "locator": {"kind": "css", "selector": "li.product, li.item"}
                    }
                }
            )
        }
    )
    items = _string_list(read.values, "items")
    if not items:
        msg = "page has no quotes"
        raise RuntimeError(msg)
    for index, text in enumerate(items):
        await context.push(
            quotes, QuoteRecord(source=url, id=f"{url}#{index}", text=text)
        )


@journey("J-164", "sdk-python", browser=True)
async def test_j164(run: JourneyRun) -> None:
    """J-164 on `sdk-python`."""
    proving_ground = run.proving_ground
    assert proving_ground is not None, "J-164 has a Proving ground"

    crawl = AsyncCrawl()
    static_label = crawl.label("static", settings={"fetch": {"tier": "http"}})
    mixed_label = crawl.label("mixed")
    pictured_label = crawl.label("pictured", settings={"fetch": {"tier": "browser"}})
    scroll_label = crawl.label(
        "scroll",
        settings={
            "fetch": {
                "tier": "browser",
                "kept_responses": {"urls": ["**/api/feed/*"]},
            }
        },
    )
    scroll_api_label = crawl.label(
        "scroll_api",
        settings={"fetch": {"kept_responses": {"urls": ["**/api/feed/*"]}}},
    )
    quotes = crawl.dataset("quotes", schema=QuoteRecord)

    async def shared_handler(context: AsyncCrawlContext[None]) -> None:
        await _handle_page(context, quotes)

    for label in (
        static_label,
        mixed_label,
        pictured_label,
        scroll_label,
        scroll_api_label,
    ):
        crawl.handle(label)(shared_handler)

    static_urls = [
        proving_ground.url("catalog.test", "/catalog/1"),
        proving_ground.url("catalog.test", "/catalog/2"),
    ]
    mixed_samples = [
        proving_ground.url("tiers.test", "/mixed/1"),
        proving_ground.url("tiers.test", "/mixed/3"),
        proving_ground.url("tiers.test", "/mixed/5"),
    ]
    mixed_learned_static_url = proving_ground.url("tiers.test", "/mixed/7")
    script_rendered_urls = [
        proving_ground.url("tiers.test", "/mixed/2"),
        proving_ground.url("tiers.test", "/mixed/4"),
    ]
    pictured_url = proving_ground.url("tiers.test", "/pictured/1")
    scroll_browser_url = proving_ground.url("1.rendered.test", "/feed")
    scroll_api_samples = [
        proving_ground.url("rendered.test", "/feed?n=1"),
        proving_ground.url("rendered.test", "/feed?n=2"),
        proving_ground.url("rendered.test", "/feed?n=3"),
    ]
    scroll_api_learned_url = proving_ground.url("rendered.test", "/feed?n=4")
    empty_url = proving_ground.url("tiers.test", "/states")
    robots_disallowed_url = proving_ground.url(
        "tokens.access-policy.test", "/foxhound/1"
    )

    foxhound: AsyncFoxhound | None = None
    crawl_run: AsyncCrawlRun | None = None
    lifecycle: Lifecycle | None = None
    records: list[DatasetRecord[QuoteRecord]] = []
    outcomes: list[CrawlRequestOutcome] = []
    observed: list[dict[str, object]] = []

    try:

        async def run_crawl() -> None:
            nonlocal foxhound, crawl_run, lifecycle
            foxhound = await AsyncFoxhound.connect(env=run.env)
            crawl_run = await foxhound.start_crawl(
                crawl,
                run_id=RUN_ID,
                seeds=[
                    *(seed(url, static_label) for url in static_urls),
                    *(seed(url, mixed_label) for url in mixed_samples),
                    seed(mixed_learned_static_url, mixed_label),
                    *(seed(url, mixed_label) for url in script_rendered_urls),
                    seed(empty_url, mixed_label),
                    seed(robots_disallowed_url, mixed_label),
                    seed(pictured_url, pictured_label),
                    seed(scroll_browser_url, scroll_label),
                    *(seed(url, scroll_api_label) for url in scroll_api_samples),
                    seed(scroll_api_learned_url, scroll_api_label),
                ],
                settings=_settings_for(proving_ground),
            )
            report = await crawl_run.finish()
            lifecycle = report.lifecycle

        await run.step(
            "Run one mixed-tier crawl with a single handler over static, "
            "script-rendered, pictured, scrolling, empty and robots-disallowed "
            "Proving ground pages with `browser.block_resources` blocking images "
            "and fonts",
            run_crawl,
        )

        async def read_results() -> None:
            nonlocal records, outcomes, observed
            assert crawl_run is not None
            records = [record async for record in crawl_run.records(quotes)]
            outcomes = [outcome async for outcome in crawl_run.outcomes()]
            raw_obs = await anyio.to_thread.run_sync(proving_ground.observations)
            raw_requests = cast("list[dict[str, object]]", raw_obs.get("requests", []))
            observed = [
                req
                for req in raw_requests
                if _target_of(req) not in {"/robots.txt", "/favicon.ico"}
            ]

        await run.step(
            "Read the Run's committed Records with Provenance, request outcomes "
            "and the Proving ground's observed requests",
            read_results,
        )

        async def check_static() -> None:
            assert lifecycle == Lifecycle.finished
            for url in static_urls:
                page_records = [r for r in records if r.value.source == url]
                assert len(page_records) > 0
                for record in page_records:
                    tier = record.provenance.tier
                    assert tier is not None
                    assert tier.tier == "http"
                    assert tier.chosen == TierChosen.forced
            learned_records = [
                r for r in records if r.value.source == mixed_learned_static_url
            ]
            assert len(learned_records) > 0
            for record in learned_records:
                tier = record.provenance.tier
                assert tier is not None
                assert tier.tier == "http"
                assert tier.chosen == TierChosen.compared

        await run.check(
            "Each static page's Provenance says `http` (forced on the static "
            "Label and compared after sampling on the mixed Label)",
            check_static,
        )

        async def check_script_rendered() -> None:
            for url in script_rendered_urls:
                page_records = [r for r in records if r.value.source == url]
                assert len(page_records) > 0
                for record in page_records:
                    tier = record.provenance.tier
                    assert tier is not None
                    assert tier.tier == "browser"
                    assert tier.chosen == TierChosen.escalation
                outcome = next(o for o in outcomes if o.root.request.url == url)
                assert outcome.root.kind == "succeeded"
                assert outcome.root.attempts == 1
                assert outcome.root.errors == []

        await run.check(
            "Each script-rendered page escalated to `browser` without counting a retry",
            check_script_rendered,
        )

        async def check_scrolling() -> None:
            scroll_browser_records = [
                r for r in records if r.value.source == scroll_browser_url
            ]
            assert len(scroll_browser_records) == 6
            for record in scroll_browser_records:
                assert record.provenance.tier is not None
                assert record.provenance.tier.tier == "browser"
            rendered_one = [
                _target_of(req)
                for req in observed
                if _host_of(req) == "1.rendered.test"
            ]
            assert rendered_one == ["/feed", "/api/feed/1"]

            scroll_api_records = [
                r for r in records if r.value.source == scroll_api_learned_url
            ]
            assert len(scroll_api_records) == 6
            for record in scroll_api_records:
                tier = record.provenance.tier
                assert tier is not None
                assert tier.tier == "discovered_api"
                assert tier.chosen == TierChosen.compared
            rendered_all = [
                _target_of(req) for req in observed if _host_of(req) == "rendered.test"
            ]
            fourth_pos = len(rendered_all) - 1 - rendered_all[::-1].index("/feed?n=4")
            assert rendered_all[fourth_pos:] == ["/feed?n=4", "/api/feed/1"]

        await run.check(
            "The scrolling page's first JSON call is read from a kept response "
            "with the Proving ground receiving the page and the call once each, "
            "on `browser` and once learned onto `discovered_api`",
            check_scrolling,
        )

        async def check_no_assets() -> None:
            pictured_records = [r for r in records if r.value.source == pictured_url]
            assert len(pictured_records) == 1
            assert pictured_records[0].provenance.tier is not None
            assert pictured_records[0].provenance.tier.tier == "browser"
            leaked_assets = [
                f"{_host_of(req)}{_target_of(req)}"
                for req in observed
                if _target_of(req).startswith(("/images/", "/fonts/"))
                or _target_of(req).endswith((".gif", ".woff2"))
            ]
            assert leaked_assets == []

        await run.check(
            "No image or font is requested by a browser page",
            check_no_assets,
        )

        async def check_empty_and_robots() -> None:
            empty_outcome = next(o for o in outcomes if o.root.request.url == empty_url)
            assert empty_outcome.root.kind == "failed"
            assert [r for r in records if r.value.source == empty_url] == []

            robots_outcome = next(
                o for o in outcomes if o.root.request.url == robots_disallowed_url
            )
            assert robots_outcome.root.kind == "skipped"
            assert robots_outcome.root.reason == "robots_txt"
            disallowed_hits = [
                req
                for req in observed
                if _host_of(req) == "tokens.access-policy.test"
                and _target_of(req) == "/foxhound/1"
            ]
            assert disallowed_hits == []

        await run.check(
            "A page with no quote never ends `succeeded`, and a robots-disallowed "
            "path for `goodfetch-foxhound` is skipped without reaching the site",
            check_empty_and_robots,
        )
    finally:
        if crawl_run is not None:
            await crawl_run.close()
        if foxhound is not None:
            await foxhound.close()

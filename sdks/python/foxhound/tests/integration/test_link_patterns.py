"""Regular expressions in crawl link patterns in Python (ADRs 0093, 0117, 0120; #3707).

Tests native `re.Pattern` values in `crawl.scope.include`, `crawl.scope.exclude`,
`crawl.path_budgets`, `sitemap`, and `ctx.enqueue_links` on Foxhound's executable
against the Proving ground:
- regex matches the exact same URLs as globs of the same reach on all 5 surfaces;
- translated Python `re.Pattern` matches in the engine as `pattern.search(url)` does;
- look-around, back-references, and possessive quantifiers fail start (crawl-wide)
  or `enqueue_links` with `PatternUnsupportedError` (`pattern_unsupported`).
"""

from __future__ import annotations

import re
from datetime import timedelta
from typing import TYPE_CHECKING
from urllib.parse import urljoin, urlparse

import pytest
from goodfetch_collie_client.generated.errors import PatternUnsupportedError
from goodfetch_foxhound import (
    AsyncCrawl,
    AsyncFoxhound,
    LinkPattern,
    seed,
    sitemap,
)
from goodfetch_test_support import Product as ToolProduct

if TYPE_CHECKING:
    from collections.abc import Mapping

    from goodfetch_foxhound import AsyncCrawlContext
    from goodfetch_foxhound.generated.models import Enqueued
    from goodfetch_foxhound.generated.settings import (
        CrawlPathBudgetsItem,
        FoxhoundSettings,
        RunCrawlScopeSettings,
    )
    from goodfetch_test_support import ProvingGround


@pytest.fixture
def product() -> ToolProduct:
    """The test runs Foxhound's executable."""
    return ToolProduct.FOXHOUND


@pytest.fixture
def proving_ground_seed() -> int:
    """The Proving ground seed shared with Rust and TypeScript tests."""
    return 903


def _fast_site_settings(proving_ground: ProvingGround) -> FoxhoundSettings:
    resolve: dict[str, list[str]] = {
        host: [address] for host, address in proving_ground.resolve.items()
    }
    return {
        "fetch": {"tier": "http"},
        "network": {"resolve": resolve},
        "egress": {"private_ranges": list(resolve)},
        "politeness": {"domain": {"concurrency": 8, "delay": timedelta(0)}},
        "tls": {"accept_invalid_certs": {"scope.test": None}},
    }


def _enqueue_outcome(answer: Enqueued) -> str:
    return answer.root.reason if answer.root.kind == "not_added" else answer.root.kind


@pytest.mark.covers("setting:crawl.scope.include", "setting:crawl.scope.exclude")
@pytest.mark.anyio
async def test_regex_scope_include_and_exclude_match_glob_and_python_re_search(
    env: Mapping[str, str],
    proving_ground: ProvingGround,
) -> None:
    """`re.Pattern` in scope include/exclude matches globs and `pattern.search(url)`."""
    foxhound = await AsyncFoxhound.connect(
        env=env, settings=_fast_site_settings(proving_ground)
    )
    probes = [
        proving_ground.url("scope.test", "/about"),
        proving_ground.url("www.scope.test", "/news"),
        proving_ground.url("shop.scope.test", "/cart"),
        proving_ground.url("elsewhere.test", "/offsite"),
    ]
    seed_url = proving_ground.url("scope.test", "/")

    async def run_scope(
        scope_cfg: RunCrawlScopeSettings,
    ) -> list[str]:
        answers: list[str] = []
        crawl = AsyncCrawl()
        root = crawl.label("root")
        page = crawl.label("page")

        @crawl.handle(root)
        async def _handle_root(ctx: AsyncCrawlContext[None]) -> None:
            answers.extend(
                [_enqueue_outcome(await ctx.enqueue(target, page)) for target in probes]
            )

        @crawl.handle(page)
        async def _handle_page(ctx: AsyncCrawlContext[None]) -> None:
            del ctx

        run = await foxhound.start_crawl(
            crawl,
            seeds=[seed(seed_url, root)],
            settings={"crawl": {"scope": scope_cfg}},
        )
        report = await run.finish()
        assert report.lifecycle == "finished"
        return answers

    glob_inc = await run_scope({"include": ["**/about", "**/offsite"]})
    regex_inc = await run_scope(
        {"include": [re.compile(r"/ABOUT\Z", re.IGNORECASE), re.compile(r"/offsite$")]}
    )
    assert regex_inc == ["added", "out_of_scope", "out_of_scope", "out_of_scope"]
    assert regex_inc == glob_inc

    glob_exc = await run_scope({"exclude": ["**/about"]})
    regex_exc = await run_scope({"exclude": [re.compile(r"/about$")]})
    assert regex_exc == ["out_of_scope", "added", "out_of_scope", "out_of_scope"]
    assert regex_exc == glob_exc

    # Language parity: Python `re.Pattern` constructs (IGNORECASE, VERBOSE with
    # `# (?=...)`, ASCII \d/\w, \Z, escaped class ops) match identically to
    # `bool(pattern.search(url))`.
    parity_urls = [
        proving_ground.url("scope.test", "/items/42"),
        proving_ground.url("scope.test", "/ITEMS/99"),
        proving_ground.url("scope.test", "/items/abc"),
        proving_ground.url("scope.test", "/items/a-b"),
    ]
    parity_patterns = [
        re.compile(r"/items/\d+\Z", re.IGNORECASE),
        re.compile(r"/items/\d+  # not (?=lookahead)", re.VERBOSE | re.ASCII),
        re.compile(r"/items/\w+$", re.ASCII),
        re.compile(r"/items/[a-z][--][a-z]$"),
    ]

    async def run_parity(pattern: re.Pattern[str]) -> list[str]:
        answers: list[str] = []
        crawl = AsyncCrawl()
        root = crawl.label("root")
        page = crawl.label("page")

        @crawl.handle(root)
        async def _handle_parity(ctx: AsyncCrawlContext[None]) -> None:
            answers.extend(
                [
                    _enqueue_outcome(await ctx.enqueue(target, page))
                    for target in parity_urls
                ]
            )

        @crawl.handle(page)
        async def _handle_parity_page(ctx: AsyncCrawlContext[None]) -> None:
            del ctx

        run = await foxhound.start_crawl(
            crawl,
            seeds=[seed(seed_url, root)],
            settings={
                "crawl": {
                    "handle_statuses": [404],
                    "scope": {"include": [pattern]},
                }
            },
        )
        report = await run.finish()
        assert report.lifecycle == "finished"
        return answers

    for pattern in parity_patterns:
        answers = await run_parity(pattern)
        expected = [
            "added" if pattern.search(target) is not None else "out_of_scope"
            for target in parity_urls
        ]
        assert answers == expected

    await foxhound.close()


@pytest.mark.covers("setting:crawl.path_budgets")
@pytest.mark.anyio
async def test_regex_path_budgets_match_glob_reach_on_facets(
    env: Mapping[str, str],
    proving_ground: ProvingGround,
) -> None:
    """`re.Pattern` in `crawl.path_budgets` matches glob reach on `facets.test`."""
    foxhound = await AsyncFoxhound.connect(
        env=env, settings=_fast_site_settings(proving_ground)
    )
    shop_url = proving_ground.url("facets.test", "/shop")

    async def run_shop(
        budgets: list[CrawlPathBudgetsItem],
    ) -> tuple[int, int, str | None, list[str]]:
        listings = 0
        products = 0
        crawl = AsyncCrawl()
        page = crawl.label("page")

        @crawl.handle(page)
        async def _handle(ctx: AsyncCrawlContext[None]) -> None:
            nonlocal listings, products
            if "/shop?" in ctx.request.url:
                listings += 1
            elif "/products/" in ctx.request.url:
                products += 1
            await ctx.enqueue_links(ctx.page.locator("a[href]"), page)

        run = await foxhound.start_crawl(
            crawl,
            seeds=[seed(shop_url, page)],
            settings={"crawl": {"path_budgets": budgets}},
        )
        report = await run.finish()
        assert report.lifecycle == "finished"
        codes = [r.code for r in (report.completeness_reasons or [])]
        return listings, products, report.completeness, codes

    glob_result = await run_shop(
        [
            {"pattern": "/shop?*", "max_requests": 5},
            {"pattern": "/shop**", "max_requests": 1},
        ]
    )
    regex_result = await run_shop(
        [
            {"pattern": re.compile(r"^/shop\?"), "max_requests": 5},
            {"pattern": re.compile(r"^/shop"), "max_requests": 1},
        ]
    )
    assert regex_result == (5, 24, "incomplete", ["crawl.path_budgets"])
    assert regex_result == glob_result

    await foxhound.close()


@pytest.mark.covers(
    "setting:crawl.scope.include",
    "setting:crawl.scope.exclude",
    "setting:crawl.path_budgets",
    "error:pattern_unsupported",
    "operation:crawl.start",
    "operation:crawl_request.enqueue_links",
)
@pytest.mark.anyio
async def test_regex_sitemap_enqueue_links_and_unsupported_refusals(
    env: Mapping[str, str],
    proving_ground: ProvingGround,
) -> None:
    """`re.Pattern` in sitemaps & `enqueue_links` matches globs and refuses bad ones."""
    foxhound = await AsyncFoxhound.connect(
        env=env, settings=_fast_site_settings(proving_ground)
    )

    # 1) Sitemap rules: re.Pattern vs glob on sitemap-seed.test.
    sitemap_index = proving_ground.url("sitemap-seed.test", "/sitemap-index.xml")

    async def run_sitemap(
        rules: list[tuple[LinkPattern, str]],
    ) -> list[tuple[str, str]]:
        seen: list[tuple[str, str]] = []
        crawl = AsyncCrawl()
        labels = {name: crawl.label(name) for name in ("book", "shelf", "author")}

        async def _record(ctx: AsyncCrawlContext[None]) -> None:
            seen.append((ctx.request.label, urlparse(ctx.request.url).path))

        for label in labels.values():
            crawl.handle(label)(_record)

        bound = [(pat, labels[name]) for pat, name in rules]
        run = await foxhound.start_crawl(crawl, seeds=[sitemap(sitemap_index, bound)])
        report = await run.finish()
        assert report.lifecycle == "finished"
        return sorted(seen)

    glob_sitemap = await run_sitemap(
        [
            ("**/books/*", "book"),
            ("**/books/**", "shelf"),
            ("**/authors/*", "author"),
        ]
    )
    regex_sitemap = await run_sitemap(
        [
            (re.compile(r"/books/[^/]+$"), "book"),
            (re.compile(r"/books/"), "shelf"),
            (re.compile(r"/authors/[^/]+$"), "author"),
        ]
    )
    assert regex_sitemap == [
        ("author", "/authors/1"),
        ("author", "/authors/2"),
        ("book", "/books/1"),
        ("book", "/books/2"),
        ("book", "/books/3"),
    ]
    assert regex_sitemap == glob_sitemap

    # 2) enqueue_links include/exclude: re.Pattern vs glob on links.test/answers/.
    answers_url = proving_ground.url("links.test", "/answers/")

    async def run_enqueue(include: LinkPattern, exclude: LinkPattern) -> list[str]:
        added: list[str] = []
        crawl = AsyncCrawl()
        index = crawl.label("index")
        page = crawl.label("page")

        @crawl.handle(index)
        async def _handle_index(ctx: AsyncCrawlContext[None]) -> None:
            res = await ctx.enqueue_links(
                ctx.page.locator("ul.links a"),
                page,
                include=[include],
                exclude=[exclude],
            )
            added.extend(
                entry.root.url for entry in res.links if entry.root.kind == "added"
            )

        @crawl.handle(page)
        async def _handle_page(ctx: AsyncCrawlContext[None]) -> None:
            del ctx

        run = await foxhound.start_crawl(crawl, seeds=[seed(answers_url, index)])
        report = await run.finish()
        assert report.lifecycle == "finished"
        return added

    glob_enqueue = await run_enqueue("**/answers/*", "**/answers/2")
    regex_enqueue = await run_enqueue(
        re.compile(r"/answers/\d+"), re.compile(r"/answers/2$")
    )
    assert regex_enqueue == [
        proving_ground.url("links.test", "/answers/1"),
        proving_ground.url("links.test", "/answers/3"),
    ]
    assert regex_enqueue == glob_enqueue

    # 2b) Live-engine soundness checks for translated Python regex edge cases:
    # `{,n}` quantifiers, `re.VERBOSE` classes & `\ `, set-operator triples, and
    # ranges ending in `-` (`[!--3]` matches `!..-` or `3`, never `1` or `2`).
    edge_results: dict[str, list[str]] = {}
    edge_crawl = AsyncCrawl()
    edge_idx = edge_crawl.label("index")
    edge_pg = edge_crawl.label("page")

    @edge_crawl.handle(edge_idx)
    async def _handle_edges(ctx: AsyncCrawlContext[None]) -> None:
        # Links matching `include` are either `added` or `duplicate`; non-matches
        # are `out_of_scope`.
        cases: list[tuple[str, re.Pattern[str]]] = [
            ("omitted_lower_quantifier", re.compile(r"/answers/\d{,2}$")),
            (
                "verbose_class_hash",
                re.compile(r"/answers/ [13#] $ # digits", re.VERBOSE),
            ),
            ("verbose_space_class", re.compile(r"/answers/[ ]$", re.VERBOSE)),
            ("verbose_escaped_space", re.compile(r"/answers/1\ ", re.VERBOSE)),
            ("triple_ampersand", re.compile(r"/answers/[1&&&3]$")),
            ("triple_hyphen_tilde", re.compile(r"/answers/[---~~~1]$")),
            ("range_ending_in_hyphen", re.compile(r"/answers/[!--3]$")),
            ("literal_braces", re.compile(r"/answers/{foo}$")),
        ]
        for name, pat in cases:
            res = await ctx.enqueue_links(
                ctx.page.locator("ul.links a"),
                edge_pg,
                include=[pat],
            )
            edge_results[name] = sorted(
                urljoin(answers_url, entry.root.url)
                for entry in res.links
                if entry.root.kind == "added"
                or (entry.root.kind == "not_added" and entry.root.reason == "duplicate")
            )

    @edge_crawl.handle(edge_pg)
    async def _handle_edge_page(ctx: AsyncCrawlContext[None]) -> None:
        del ctx

    edge_run = await foxhound.start_crawl(
        edge_crawl, seeds=[seed(answers_url, edge_idx)]
    )
    edge_report = await edge_run.finish()
    assert edge_report.lifecycle == "finished"
    u1 = proving_ground.url("links.test", "/answers/1")
    u2 = proving_ground.url("links.test", "/answers/2")
    u3 = proving_ground.url("links.test", "/answers/3")
    assert edge_results == {
        "omitted_lower_quantifier": [u1, u2, u3],
        "verbose_class_hash": [u1, u3],
        "verbose_space_class": [],
        "verbose_escaped_space": [],
        "triple_ampersand": [u1, u3],
        "triple_hyphen_tilde": [u1],
        "range_ending_in_hyphen": [u3],
        "literal_braces": [],
    }

    # 3) Unsupported constructs fail start (crawl-wide) and enqueue_links (in handler).
    refusal_crawl = AsyncCrawl()
    idx = refusal_crawl.label("index")
    pg = refusal_crawl.label("page")
    caught_in_handler: list[str] = []

    @refusal_crawl.handle(idx)
    async def _handle_refusal(ctx: AsyncCrawlContext[None]) -> None:
        for field, bad, expected_construct in (
            ("include", re.compile(r"/answers/(?=\d+)"), "look_around"),
            ("exclude", re.compile(r"/answers/(\d)\1"), "backreference"),
            ("include", re.compile(r"/answers/\d++"), "other"),
        ):
            with pytest.raises(PatternUnsupportedError) as exc_info:
                if field == "include":
                    await ctx.enqueue_links(
                        ctx.page.locator("ul.links a"), pg, include=[bad]
                    )
                else:
                    await ctx.enqueue_links(
                        ctx.page.locator("ul.links a"), pg, exclude=[bad]
                    )
            assert exc_info.value.code == "pattern_unsupported"
            assert exc_info.value.details is not None
            assert exc_info.value.details.get("construct") == expected_construct
            caught_in_handler.append(expected_construct)

    @refusal_crawl.handle(pg)
    async def _handle_refusal_page(ctx: AsyncCrawlContext[None]) -> None:
        del ctx

    with pytest.raises(PatternUnsupportedError) as exc_inc:
        await foxhound.start_crawl(
            refusal_crawl,
            seeds=[seed(answers_url, idx)],
            settings={
                "crawl": {"scope": {"include": [re.compile(r"/answers/(?=\d+)")]}}
            },
        )
    assert exc_inc.value.details is not None
    assert exc_inc.value.details.get("construct") == "look_around"

    with pytest.raises(PatternUnsupportedError) as exc_exc:
        await foxhound.start_crawl(
            refusal_crawl,
            seeds=[seed(answers_url, idx)],
            settings={
                "crawl": {"scope": {"exclude": [re.compile(r"/answers/(\d)\1")]}}
            },
        )
    assert exc_exc.value.details is not None
    assert exc_exc.value.details.get("construct") == "backreference"

    with pytest.raises(PatternUnsupportedError) as exc_pb:
        await foxhound.start_crawl(
            refusal_crawl,
            seeds=[seed(answers_url, idx)],
            settings={
                "crawl": {
                    "path_budgets": [
                        {"pattern": re.compile(r"^/shop(?=\?)"), "max_requests": 5}
                    ]
                }
            },
        )
    assert exc_pb.value.details is not None
    assert exc_pb.value.details.get("construct") == "look_around"

    with pytest.raises(PatternUnsupportedError) as exc_sm:
        await foxhound.start_crawl(
            refusal_crawl,
            seeds=[sitemap(sitemap_index, [(re.compile(r"/books/(\d)\1"), pg)])],
        )
    assert exc_sm.value.details is not None
    assert exc_sm.value.details.get("construct") == "backreference"

    refusal_run = await foxhound.start_crawl(
        refusal_crawl, seeds=[seed(answers_url, idx)]
    )
    refusal_report = await refusal_run.finish()
    assert refusal_report.lifecycle == "finished"
    assert caught_in_handler == ["look_around", "backreference", "other"]

    await foxhound.close()

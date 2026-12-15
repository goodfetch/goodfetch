"""J-011 on the `sdk-python` surface (ADRs 0025, 0063, 0069 and 0123).

"Extract fields and page metadata (JSON-LD, Open Graph) from product pages into
Records": exercises `goodfetch_foxhound` across all six `extraction/1..6` tasks
of the Proving ground — metadata (text + schema.org JSON-LD + Open Graph),
hidden JSON API rendered by browser script, churning CSS class names, six
layout variants, a 2,000-product huge page, and five regional locale price
formats — and verifies every Dataset against the Proving ground's oracle.
"""

from __future__ import annotations

import datetime
import re
from typing import TYPE_CHECKING, Any, cast
from urllib.parse import urljoin, urlsplit

import anyio.to_thread
import pytest
from goodfetch_collie_client.generated.models import (
    Count,
    FormatsRequest,
    Lifecycle,
    PageField,
)
from goodfetch_foxhound import (
    AsyncCrawl,
    AsyncCrawlContext,
    AsyncFoxhound,
    seed,
)
from goodfetch_test_support import JourneyRun, journey
from pydantic import BaseModel

if TYPE_CHECKING:
    from goodfetch_collie_client.generated.models import MicrodataItem
    from goodfetch_foxhound.generated.settings import CrawlSettings
    from goodfetch_test_support import ProvingGround

SKU_PATTERN = re.compile(r"\b(X-\d{4})\b")
DOLLAR_PRICE_PATTERN = re.compile(r"\$\s*(\d+)\s*\.\s*(\d{2})\b")
TRAILING_DECIMAL_PATTERN = re.compile(r"([.,])(\d{2})$")


class ProductMetadataRecord(BaseModel):
    """One product record with JSON-LD and Open Graph metadata (`extraction/1`)."""

    id: str
    name: str
    price: str
    currency: str
    brand: str
    gtin: str
    rating: str
    description: str


class ProductRecord(BaseModel):
    """One product record (`extraction/2`, `/3`, `/4`, `/5`)."""

    id: str
    name: str
    price: str


class RegionalProductRecord(BaseModel):
    """One regional product record (`extraction/6`)."""

    id: str
    language: str
    currency: str
    price: str


def _http_settings(proving_ground: ProvingGround) -> CrawlSettings:
    """Plain HTTP settings resolving the Proving ground's hosts."""
    resolve = {host: [address] for host, address in proving_ground.resolve.items()}
    return {
        "fetch": {"tier": "http"},
        "consent": {"handling": "off"},
        "politeness": {
            "domain": {
                "delay": datetime.timedelta(0),
                "concurrency": 4,
            }
        },
        "crawl": {
            "handler": {"concurrency": 4},
            "retry": {"max": 0},
        },
        "network": {"resolve": resolve},
        "egress": {"private_ranges": list(resolve)},
    }


def _browser_settings(proving_ground: ProvingGround) -> CrawlSettings:
    """Browser rendering settings resolving the Proving ground's hosts."""
    resolve = {host: [address] for host, address in proving_ground.resolve.items()}
    return {
        "fetch": {"tier": "browser"},
        "consent": {"handling": "off"},
        "politeness": {
            "domain": {
                "delay": datetime.timedelta(0),
                "concurrency": 2,
            }
        },
        "crawl": {
            "handler": {"concurrency": 2},
            "retry": {"max": 0},
        },
        "network": {"resolve": resolve},
        "egress": {"private_ranges": list(resolve)},
    }


def _parse_locale_price(raw_price: str) -> str:
    """Converts a CLDR locale-formatted price string into a plain decimal."""
    numeric = re.sub(r"[^\d.,]", "", raw_price)
    if not numeric:
        msg = f"regional price had no digits: {raw_price!r}"
        raise ValueError(msg)
    match = TRAILING_DECIMAL_PATTERN.search(numeric)
    if match is not None:
        whole = re.sub(r"[.,]", "", numeric[: match.start()])
        fraction = match.group(2)
        return f"{whole}.{fraction}"
    return re.sub(r"[.,]", "", numeric)


def _find_microdata_currency(items: list[MicrodataItem]) -> str | None:
    """Finds `priceCurrency` inside top-level or nested schema.org microdata."""
    for item in items:
        raw_currencies = item.properties.get("priceCurrency")
        if raw_currencies:
            first = raw_currencies[0].root
            if isinstance(first, str) and first:
                return first
        raw_offers = item.properties.get("offers")
        if raw_offers:
            nested = [
                entry.root for entry in raw_offers if not isinstance(entry.root, str)
            ]
            found = _find_microdata_currency(nested)
            if found is not None:
                return found
    return None


def _extract_flexible_product(
    tables_rows: list[list[list[str]]],
    heading: str | None,
    dts: list[str],
    dds: list[str],
    main_text: str,
) -> ProductRecord:
    """Extracts `(id, name, price)` regardless of class names or DOM layout."""
    kv: dict[str, str] = {}
    for rows in tables_rows:
        for row in rows:
            if len(row) >= 2:
                kv[row[0].strip().lower()] = row[1].strip()
    if len(dts) == len(dds) and dts:
        for key, value in zip(dts, dds, strict=True):
            kv[key.strip().lower()] = value.strip()

    name = kv.get("name") or (heading.strip() if heading else "")
    sku_source = kv.get("sku") or main_text
    price_source = kv.get("price") or main_text

    sku_match = SKU_PATTERN.search(sku_source)
    price_match = DOLLAR_PRICE_PATTERN.search(price_source)
    if not name:
        msg = f"could not extract product name from {main_text!r}"
        raise ValueError(msg)
    if sku_match is None:
        msg = f"could not extract product SKU from {sku_source!r}"
        raise ValueError(msg)
    if price_match is None:
        msg = f"could not extract product price from {price_source!r}"
        raise ValueError(msg)
    price = f"{price_match.group(1)}.{price_match.group(2)}"
    return ProductRecord(id=sku_match.group(1), name=name, price=price)


def _string_list(values: dict[str, Any], field: str) -> list[str]:
    raw: object = values.get(field)
    if not isinstance(raw, list):
        return []
    entries = cast("list[object]", raw)
    return [entry for entry in entries if isinstance(entry, str)]


async def _crawl_metadata_products(
    foxhound: AsyncFoxhound,
    proving_ground: ProvingGround,
) -> list[dict[str, Any]]:
    """Task `extraction/1`: product text + schema.org JSON-LD + Open Graph."""
    start = await anyio.to_thread.run_sync(proving_ground.start_url, "extraction/1")
    crawl = AsyncCrawl()
    index_label = crawl.label("index")
    product_label = crawl.label("product")
    products = crawl.dataset("products", schema=ProductMetadataRecord)

    @crawl.handle(index_label)
    async def handle_index(context: AsyncCrawlContext[None]) -> None:
        formatted = await context.page.formats(
            FormatsRequest.model_validate({"links": True})
        )
        for link in formatted.links or []:
            if link.url is not None and "/products/X-" in urlsplit(link.url).path:
                await context.enqueue(link.url, product_label)

    @crawl.handle(product_label)
    async def handle_product(context: AsyncCrawlContext[None]) -> None:
        read = await context.page.read(
            {
                "heading": PageField.model_validate(
                    {"locator": {"kind": "css", "selector": "article.product h1"}}
                ),
            }
        )
        formatted = await context.page.formats(
            FormatsRequest.model_validate({"metadata": True})
        )
        metadata = formatted.metadata
        assert metadata is not None, "product page must return metadata"

        json_ld_objects = [
            cast("dict[str, Any]", block)
            for block in metadata.json_ld
            if isinstance(block, dict)
        ]
        product_ld = next(
            (block for block in json_ld_objects if block.get("@type") == "Product"),
            None,
        )
        assert product_ld is not None, (
            f"missing Product JSON-LD on {context.request.url}"
        )

        og_description = next(
            (
                tag.content
                for tag in metadata.open_graph
                if tag.property == "og:description"
            ),
            None,
        )
        assert og_description, f"missing og:description on {context.request.url}"

        brand_obj = cast("dict[str, Any]", product_ld["brand"])
        rating_obj = cast("dict[str, Any]", product_ld["aggregateRating"])
        offers_obj = cast("dict[str, Any]", product_ld["offers"])

        name = str(product_ld["name"])
        heading = read.values.get("heading")
        assert heading == name, f"page heading {heading!r} != JSON-LD name {name!r}"

        await context.push(
            products,
            ProductMetadataRecord(
                id=str(product_ld["sku"]),
                name=name,
                price=str(offers_obj["price"]),
                currency=str(offers_obj["priceCurrency"]),
                brand=str(brand_obj["name"]),
                gtin=str(product_ld["gtin13"]),
                rating=str(rating_obj["ratingValue"]),
                description=og_description,
            ),
        )

    async with await foxhound.start_crawl(
        crawl,
        run_id="j011-metadata",
        seeds=[seed(start, index_label)],
        settings=_http_settings(proving_ground),
    ) as crawl_run:
        report = await crawl_run.finish()
        assert report.lifecycle == Lifecycle.finished, report
        return [
            record.value.model_dump() async for record in crawl_run.records(products)
        ]


async def _crawl_hidden_api_shop(
    foxhound: AsyncFoxhound,
    proving_ground: ProvingGround,
) -> list[dict[str, Any]]:
    """Task `extraction/2`: products loaded dynamically by script from hidden API."""
    start = await anyio.to_thread.run_sync(proving_ground.start_url, "extraction/2")
    crawl = AsyncCrawl()
    shop_label = crawl.label("shop")
    products = crawl.dataset("shop-products", schema=ProductRecord)

    @crawl.handle(shop_label)
    async def handle_shop(context: AsyncCrawlContext[None]) -> None:
        page = context.page
        await page.locator("li.product").wait_for_count(Count(min=1))
        await page.wait_for_load_state(state="networkidle")
        raw_items = await page.locator("li.product").evaluate_all(
            """(els) => els.map((el) => ({
                id: el.dataset.id ?? '',
                text: el.textContent ?? '',
            }))"""
        )
        assert isinstance(raw_items, list), f"expected list of items, got {raw_items!r}"
        for entry in cast("list[dict[str, Any]]", raw_items):
            item_id = str(entry.get("id", "")).strip()
            text = str(entry.get("text", "")).strip()
            name, sep, price = text.rpartition(": $")
            assert item_id and sep and name and price, (
                f"unexpected shop item: {entry!r}"
            )
            await context.push(
                products,
                ProductRecord(id=item_id, name=name.strip(), price=price.strip()),
            )

    async with await foxhound.start_crawl(
        crawl,
        run_id="j011-hidden-api",
        seeds=[seed(start, shop_label)],
        settings=_browser_settings(proving_ground),
    ) as crawl_run:
        report = await crawl_run.finish()
        assert report.lifecycle == Lifecycle.finished, report
        return [
            record.value.model_dump() async for record in crawl_run.records(products)
        ]


async def _crawl_resilient_products(
    foxhound: AsyncFoxhound,
    proving_ground: ProvingGround,
    *,
    task: str,
    run_id: str,
    path_prefix: str,
) -> list[dict[str, Any]]:
    """Class- and layout-agnostic extractor for `extraction/3` and `extraction/4`."""
    start = await anyio.to_thread.run_sync(proving_ground.start_url, task)
    crawl = AsyncCrawl()
    index_label = crawl.label("index")
    product_label = crawl.label("product")
    products = crawl.dataset("products", schema=ProductRecord)

    @crawl.handle(index_label)
    async def handle_index(context: AsyncCrawlContext[None]) -> None:
        formatted = await context.page.formats(
            FormatsRequest.model_validate({"links": True})
        )
        for link in formatted.links or []:
            if link.url is not None and urlsplit(link.url).path.startswith(path_prefix):
                await context.enqueue(link.url, product_label)

    @crawl.handle(product_label)
    async def handle_product(context: AsyncCrawlContext[None]) -> None:
        formatted = await context.page.formats(
            FormatsRequest.model_validate({"tables": True})
        )
        read = await context.page.read(
            {
                "heading": PageField.model_validate(
                    {"locator": {"kind": "css", "selector": "h1, h2"}}
                ),
                "dts": PageField.model_validate(
                    {"list": {"locator": {"kind": "css", "selector": "dt"}}}
                ),
                "dds": PageField.model_validate(
                    {"list": {"locator": {"kind": "css", "selector": "dd"}}}
                ),
                "main": PageField.model_validate(
                    {"locator": {"kind": "css", "selector": "main"}}
                ),
            }
        )
        raw_heading = read.values.get("heading")
        heading = raw_heading if isinstance(raw_heading, str) else None
        raw_main = read.values.get("main")
        main_text = raw_main if isinstance(raw_main, str) else ""
        tables_rows = [
            [*table.header_rows, *table.body_rows] for table in (formatted.tables or [])
        ]
        record = _extract_flexible_product(
            tables_rows,
            heading,
            _string_list(read.values, "dts"),
            _string_list(read.values, "dds"),
            main_text,
        )
        await context.push(products, record)

    async with await foxhound.start_crawl(
        crawl,
        run_id=run_id,
        seeds=[seed(start, index_label)],
        settings=_http_settings(proving_ground),
    ) as crawl_run:
        report = await crawl_run.finish()
        assert report.lifecycle == Lifecycle.finished, report
        return [
            record.value.model_dump() async for record in crawl_run.records(products)
        ]


async def _crawl_huge_page(
    foxhound: AsyncFoxhound,
    proving_ground: ProvingGround,
) -> list[dict[str, Any]]:
    """Task `extraction/5`: 2,000 products on one huge table page."""
    start = await anyio.to_thread.run_sync(proving_ground.start_url, "extraction/5")
    crawl = AsyncCrawl()
    huge_label = crawl.label("huge")
    products = crawl.dataset("huge-products", schema=ProductRecord)

    @crawl.handle(huge_label)
    async def handle_huge(context: AsyncCrawlContext[None]) -> None:
        read = await context.page.read(
            {
                "rows": PageField.model_validate(
                    {
                        "rows": {"kind": "css", "selector": "tr.product"},
                        "fields": {
                            "id": {
                                "locator": {"kind": "xpath", "selector": "."},
                                "attribute": "data-id",
                            },
                            "name": {"locator": {"kind": "css", "selector": "td.name"}},
                            "price": {
                                "locator": {"kind": "css", "selector": "td.price"}
                            },
                        },
                    }
                )
            }
        )
        raw_rows = read.values.get("rows")
        assert isinstance(raw_rows, list), f"expected rows list, got {type(raw_rows)}"
        for row in cast("list[dict[str, Any]]", raw_rows):
            item_id = row.get("id")
            name = row.get("name")
            raw_price = row.get("price")
            assert isinstance(item_id, str) and item_id
            assert isinstance(name, str) and name
            assert isinstance(raw_price, str) and raw_price.startswith("$")
            await context.push(
                products,
                ProductRecord(
                    id=item_id,
                    name=name,
                    price=raw_price.removeprefix("$").strip(),
                ),
            )

    async with await foxhound.start_crawl(
        crawl,
        run_id="j011-huge",
        seeds=[seed(start, huge_label)],
        settings=_http_settings(proving_ground),
    ) as crawl_run:
        report = await crawl_run.finish()
        assert report.lifecycle == Lifecycle.finished, report
        return [
            record.value.model_dump() async for record in crawl_run.records(products)
        ]


async def _crawl_regional_pages(
    foxhound: AsyncFoxhound,
    proving_ground: ProvingGround,
) -> list[dict[str, Any]]:
    """Task `extraction/6`: follow alternate links and normalize regional prices."""
    start = await anyio.to_thread.run_sync(proving_ground.start_url, "extraction/6")
    crawl = AsyncCrawl()
    region_label = crawl.label("region")
    regional = crawl.dataset("regional-products", schema=RegionalProductRecord)

    @crawl.handle(region_label)
    async def handle_region(context: AsyncCrawlContext[None]) -> None:
        formatted = await context.page.formats(
            FormatsRequest.model_validate({"metadata": True})
        )
        read = await context.page.read(
            {
                "alternates": PageField.model_validate(
                    {
                        "list": {
                            "locator": {
                                "kind": "css",
                                "selector": "link[rel=alternate]",
                            },
                            "attribute": "href",
                        }
                    }
                ),
                "price": PageField.model_validate(
                    {"locator": {"kind": "css", "selector": "span.price"}}
                ),
                "currency": PageField.model_validate(
                    {
                        "locator": {
                            "kind": "css",
                            "selector": "meta[itemprop=priceCurrency]",
                        },
                        "attribute": "content",
                    }
                ),
            }
        )
        for href in _string_list(read.values, "alternates"):
            await context.enqueue(urljoin(context.request.url, href), region_label)

        metadata = formatted.metadata
        assert metadata is not None and metadata.lang is not None
        path_segments = [
            segment
            for segment in urlsplit(context.request.url).path.split("/")
            if segment
        ]
        assert path_segments, (
            f"regional URL has no path segments: {context.request.url}"
        )
        region_id = path_segments[0]

        currency = _find_microdata_currency(metadata.microdata) or read.values.get(
            "currency"
        )
        assert isinstance(currency, str) and currency
        raw_price = read.values.get("price")
        assert isinstance(raw_price, str) and raw_price

        await context.push(
            regional,
            RegionalProductRecord(
                id=region_id,
                language=metadata.lang,
                currency=currency,
                price=_parse_locale_price(raw_price),
            ),
        )

    async with await foxhound.start_crawl(
        crawl,
        run_id="j011-regional",
        seeds=[seed(start, region_label)],
        settings=_http_settings(proving_ground),
    ) as crawl_run:
        report = await crawl_run.finish()
        assert report.lifecycle == Lifecycle.finished, report
        return [
            record.value.model_dump() async for record in crawl_run.records(regional)
        ]


@pytest.mark.covers(
    "row:CO-14",
    "row:CO-19",
    "row:data-extraction-quality",
)
@journey("J-011", "sdk-python", browser=True)
async def test_j011(run: JourneyRun) -> None:
    """J-011 on `sdk-python`."""
    proving_ground = run.proving_ground
    assert proving_ground is not None, "J-011 has a Proving ground"

    metadata_records: list[dict[str, Any]] = []
    hidden_api_records: list[dict[str, Any]] = []
    churn_records: list[dict[str, Any]] = []
    variant_records: list[dict[str, Any]] = []
    huge_records: list[dict[str, Any]] = []
    regional_records: list[dict[str, Any]] = []

    async with await AsyncFoxhound.connect(env=run.env) as foxhound:

        async def step_metadata() -> None:
            metadata_records.extend(
                await _crawl_metadata_products(foxhound, proving_ground)
            )

        await run.step(
            "Crawl the product pages, extracting each product's fields from its text, "
            "its JSON-LD and its Open Graph metadata",
            step_metadata,
        )

        async def step_hidden_api() -> None:
            hidden_api_records.extend(
                await _crawl_hidden_api_shop(foxhound, proving_ground)
            )

        await run.step(
            "Extract the products the shop's script loads from its API",
            step_hidden_api,
        )

        async def step_churn_and_variants() -> None:
            churn_records.extend(
                await _crawl_resilient_products(
                    foxhound,
                    proving_ground,
                    task="extraction/3",
                    run_id="j011-churn",
                    path_prefix="/churn/X-",
                )
            )
            variant_records.extend(
                await _crawl_resilient_products(
                    foxhound,
                    proving_ground,
                    task="extraction/4",
                    run_id="j011-variants",
                    path_prefix="/variants/X-",
                )
            )

        await run.step(
            "Crawl the product pages whose class names churn, and those whose layout "
            "changes, extracting the same fields from each",
            step_churn_and_variants,
        )

        async def step_huge() -> None:
            huge_records.extend(await _crawl_huge_page(foxhound, proving_ground))

        await run.step("Extract every product of the huge page", step_huge)

        async def step_regional() -> None:
            regional_records.extend(
                await _crawl_regional_pages(foxhound, proving_ground)
            )

        await run.step(
            "Crawl the product's regional pages, extracting each region's price as a "
            "plain decimal",
            step_regional,
        )

    await run.expect_task(
        "The oracle verifies the Records of the pages with metadata",
        {"status": "success", "records": metadata_records},
    )
    await run.expect_task(
        "The oracle verifies the Records of the products the hidden API serves",
        {"status": "success", "records": hidden_api_records},
    )
    await run.expect_task(
        "The oracle verifies the Records of the pages whose class names churn",
        {"status": "success", "records": churn_records},
    )
    await run.expect_task(
        "The oracle verifies the Records of the pages whose layout changes",
        {"status": "success", "records": variant_records},
    )
    await run.expect_task(
        "The oracle verifies the Records of the huge page",
        {"status": "success", "records": huge_records},
    )
    await run.expect_task(
        "The oracle verifies the Records of the regional pages",
        {"status": "success", "records": regional_records},
    )

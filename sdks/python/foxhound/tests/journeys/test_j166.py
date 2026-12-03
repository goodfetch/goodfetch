"""J-166 on the `sdk-python` surface (ADRs 0063, 0075, 0082, 0093, 0102, 0103).

Golden scenario 05 (#1041): "Crawl two kinds of page into a typed, keyed Dataset
and read why each failed or was skipped" (also ADRs 0116, 0117, 0120).
"""

from __future__ import annotations

import datetime
import json
import tempfile
from pathlib import Path
from typing import TYPE_CHECKING, cast

import anyio.to_thread
from goodfetch_collie_client.generated.errors import PathNotWritableError
from goodfetch_collie_client.generated.models import Lifecycle, PageField
from goodfetch_foxhound import (
    AsyncCrawl,
    AsyncCrawlContext,
    AsyncFoxhound,
    DatasetRecord,
    seed,
)
from goodfetch_foxhound.generated.errors import PayloadInvalidError
from goodfetch_test_support import JourneyRun, journey
from pydantic import BaseModel, Field

if TYPE_CHECKING:
    from goodfetch_collie_client.generated.models import NothingDone
    from goodfetch_foxhound import AsyncCrawlRun
    from goodfetch_foxhound.generated.models import CrawlRequestOutcome
    from goodfetch_foxhound.generated.settings import CrawlSettings
    from goodfetch_test_support import ProvingGround

CATALOG_HOST = "catalog.test"
STATUSES_HOST = "statuses.test"
EDGE_HOST = "fetch-edge.test"
RUN_ID = "catalog-dataset-scenario-05"
NOTHING_RUN_ID = "catalog-dataset-scenario-05-nothing"


class ListingPayload(BaseModel):
    """Typed Payload for a catalog listing page."""

    category: str = Field(min_length=1)
    page: int = Field(ge=1)


class ProductPayload(BaseModel):
    """Typed Payload for a catalog product page."""

    category: str = Field(min_length=1)
    page: int = Field(ge=1)


class ProductRecord(BaseModel):
    """Typed, keyed Record committed to the `products` Dataset."""

    id: str = Field(min_length=1)
    name: str = Field(min_length=1)
    price: str = Field(min_length=1)
    category: str = Field(min_length=1)


def _settings_for(proving_ground: ProvingGround) -> CrawlSettings:
    resolve = {host: [address] for host, address in proving_ground.resolve.items()}
    return {
        "fetch": {"tier": "http"},
        "politeness": {
            "domain": {"concurrency": 1, "delay": datetime.timedelta(0)},
            "backoff": {"enabled": True},
        },
        "crawl": {
            "handler": {"concurrency": 2},
            "retry": {"max": 1},
        },
        "network": {"resolve": resolve},
        "egress": {"private_ranges": list(resolve)},
    }


def _non_empty_str(value: object) -> str | None:
    if not isinstance(value, str):
        return None
    trimmed = value.strip()
    return trimmed if trimmed else None


@journey("J-166", "sdk-python")
async def test_j166(run: JourneyRun) -> None:
    """J-166 on `sdk-python`."""
    proving_ground = run.proving_ground
    assert proving_ground is not None, "J-166 has a Proving ground"

    crawl = AsyncCrawl()
    listing_label = crawl.label("listing", payload=ListingPayload)
    product_label = crawl.label("product", payload=ProductPayload)
    backoff_label = crawl.label("backoff")
    products = crawl.dataset("products", schema=ProductRecord, key=["id"])

    added_links = 0
    duplicate_reason: str | None = None
    offsite_reason: str | None = None
    bad_payload_refused = False

    @crawl.handle(listing_label)
    async def handle_listing(ctx: AsyncCrawlContext[ListingPayload]) -> None:
        nonlocal added_links, duplicate_reason, offsite_reason, bad_payload_refused
        payload = ctx.request.payload
        enqueued = await ctx.enqueue_links(
            ctx.page.locator("li.product a"),
            product_label,
            lambda _link: ProductPayload(category=payload.category, page=payload.page),
        )
        added_links = sum(1 for entry in enqueued.links if entry.root.kind == "added")

        valid_payload = ProductPayload(category=payload.category, page=payload.page)
        duplicate = await ctx.enqueue("/products/P-0001", product_label, valid_payload)
        if duplicate.root.kind == "not_added":
            duplicate_reason = duplicate.root.reason

        offsite = await ctx.enqueue(
            "http://elsewhere.test/products/P-0001", product_label, valid_payload
        )
        if offsite.root.kind == "not_added":
            offsite_reason = offsite.root.reason

        try:
            await ctx.enqueue(
                "/products/P-0002",
                product_label,
                ProductPayload.model_construct(category="", page=0),
            )
        except PayloadInvalidError:
            bad_payload_refused = True

        # Enqueue a 404 product page and a listing page under `product`
        # so the product handler skips it for missing fields.
        await ctx.enqueue("/products/P-9999", product_label, valid_payload)
        await ctx.enqueue("/catalog/2", product_label, valid_payload)

    @crawl.handle(product_label)
    async def handle_product(ctx: AsyncCrawlContext[ProductPayload]) -> None:
        read = await ctx.page.read(
            {
                "id": PageField.model_validate(
                    {"locator": {"kind": "css", "selector": "span.id"}}
                ),
                "name": PageField.model_validate(
                    {"locator": {"kind": "css", "selector": "h1.name"}}
                ),
                "price": PageField.model_validate(
                    {
                        "locator": {"kind": "css", "selector": "span.price"},
                        "attribute": "data-price",
                    }
                ),
            }
        )
        product_id = _non_empty_str(read.values.get("id"))
        name = _non_empty_str(read.values.get("name"))
        price = _non_empty_str(read.values.get("price"))
        if product_id is None or name is None or price is None:
            ctx.skip("missing required product field")
        await ctx.push(
            products,
            ProductRecord(
                id=product_id,
                name=name,
                price=price,
                category=ctx.request.payload.category,
            ),
        )

    @crawl.handle(backoff_label)
    async def handle_backoff(ctx: AsyncCrawlContext[None]) -> None:
        del ctx

    listing_url = proving_ground.url(CATALOG_HOST, "/catalog/1")
    url_404 = proving_ground.url(CATALOG_HOST, "/products/P-9999")
    url_500 = proving_ground.url(STATUSES_HOST, "/errors/500")
    url_missing_field = proving_ground.url(CATALOG_HOST, "/catalog/2")
    url_429 = proving_ground.url(EDGE_HOST, "/retry-after/429/seconds")
    url_after_429 = proving_ground.url(EDGE_HOST, "/after-429")

    foxhound: AsyncFoxhound | None = None
    crawl_run: AsyncCrawlRun | None = None
    records: list[DatasetRecord[ProductRecord]] = []
    outcomes: list[CrawlRequestOutcome] = []
    saw_backoff = False
    exported_records: list[ProductRecord] = []
    unwritable_error: PathNotWritableError | None = None
    partial_files: list[str] = []
    nothing_done: NothingDone | None = None

    with tempfile.TemporaryDirectory(prefix="goodfetch-j166-") as tmp_dir:
        try:

            async def step_crawl() -> None:
                nonlocal foxhound, crawl_run, records, outcomes, saw_backoff
                foxhound = await AsyncFoxhound.connect(env=run.env)
                crawl_run = await foxhound.start_crawl(
                    crawl,
                    run_id=RUN_ID,
                    seeds=[
                        seed(
                            listing_url,
                            listing_label,
                            ListingPayload(category="catalog", page=1),
                        ),
                        seed(
                            url_500,
                            product_label,
                            ProductPayload(category="catalog", page=1),
                        ),
                        seed(url_429, backoff_label),
                        seed(url_after_429, backoff_label),
                    ],
                    settings=_settings_for(proving_ground),
                )
                async for step in crawl_run.progress():
                    for group in step.waiting or []:
                        if group.reason == "backoff" and any(
                            d.domain == EDGE_HOST and d.next_admitted_at is not None
                            for d in group.domains
                        ):
                            saw_backoff = True
                report = await crawl_run.finish()
                assert report.lifecycle == Lifecycle.finished
                records = [record async for record in crawl_run.records(products)]
                outcomes = [outcome async for outcome in crawl_run.outcomes()]

            await run.step(
                "Crawl Proving ground catalog listing and product pages into a "
                "typed, keyed Dataset while exercising 404, 500, 429 backoff, "
                "missing-field skip, invalid Payload, off-site link and duplicate "
                "checks",
                step_crawl,
            )

            async def step_export() -> None:
                nonlocal exported_records, unwritable_error, partial_files
                assert crawl_run is not None
                out_dir = Path(tmp_dir)
                json_path = out_dir / "products.json"
                dir_target = out_dir / "unwritable-dir"
                await anyio.to_thread.run_sync(
                    lambda: dir_target.mkdir(parents=True, exist_ok=True)
                )

                exported = await crawl_run.export(products, format="json")
                saved = await exported.save_as(json_path)
                assert saved.sha256 == exported.sha256
                assert saved.size == exported.size

                raw_text = await anyio.to_thread.run_sync(json_path.read_text, "utf-8")
                raw_items = json.loads(raw_text)
                assert isinstance(raw_items, list)
                items_list = cast("list[object]", raw_items)
                exported_records = [
                    ProductRecord.model_validate(item) for item in items_list
                ]

                try:
                    await exported.save_as(dir_target)
                except PathNotWritableError as error:
                    unwritable_error = error
                partial_files = await anyio.to_thread.run_sync(
                    lambda: [
                        entry.name
                        for entry in out_dir.iterdir()
                        if ".partial" in entry.name
                    ]
                )

            await run.step(
                "Export the Dataset to a valid file and attempt to save it to an "
                "unwritable path",
                step_export,
            )

            async def step_nothing_done() -> None:
                nonlocal nothing_done
                assert foxhound is not None
                empty_crawl = AsyncCrawl()
                page = empty_crawl.label("page")

                @empty_crawl.handle(page)
                async def _noop(ctx: AsyncCrawlContext[None]) -> None:
                    del ctx

                empty_run = await foxhound.start_crawl(
                    empty_crawl,
                    run_id=NOTHING_RUN_ID,
                    seeds=[seed("ftp://catalog.test/catalog/1", page)],
                    settings=_settings_for(proving_ground),
                )
                report = await empty_run.finish()
                nothing_done = report.nothing_done

            await run.step(
                "Run a crawl whose seed cannot be handled and read its report",
                step_nothing_done,
            )

            async def check_dataset() -> None:
                assert added_links == 10
                assert duplicate_reason == "duplicate"
                assert len(records) == 10
                ids = [record.value.id for record in records]
                assert ids.count("P-0001") == 1
                for i in range(1, 11):
                    assert f"P-{i:04d}" in ids
                assert all(record.value.category == "catalog" for record in records)

            await run.check(
                "All catalog listing products commit once into the typed, keyed "
                "Dataset with the duplicate link answered `duplicate` and "
                "producing a single Record",
                check_dataset,
            )

            async def check_404_and_500() -> None:
                outcome_404 = next(
                    (o for o in outcomes if o.root.request.url == url_404), None
                )
                assert outcome_404 is not None
                root_404 = outcome_404.root
                assert root_404.attempts == 1
                assert root_404.kind == "failed"
                assert root_404.error.code == "response_not_ok"
                assert root_404.error.details is not None
                assert root_404.error.details.get("status") == 404

                outcome_500 = next(
                    (o for o in outcomes if o.root.request.url == url_500), None
                )
                assert outcome_500 is not None
                root_500 = outcome_500.root
                assert root_500.attempts == 2
                assert root_500.kind == "failed"
                assert root_500.error.code == "response_unavailable"
                assert root_500.error.details is not None
                assert root_500.error.details.get("status") == 500

            await run.check(
                "The 404 page fails at once with `response_not_ok`, and the 500 "
                "page fails after its retries with `response_unavailable`",
                check_404_and_500,
            )

            async def check_429_backoff() -> None:
                assert saw_backoff is True

            await run.check(
                "The 429 page backs off its domain with `progress().waiting` "
                "naming `backoff`",
                check_429_backoff,
            )

            async def check_skip_payload_and_scope() -> None:
                outcome_missing = next(
                    (o for o in outcomes if o.root.request.url == url_missing_field),
                    None,
                )
                assert outcome_missing is not None
                root_missing = outcome_missing.root
                assert root_missing.kind == "skipped"
                assert root_missing.reason == "handler"
                assert bad_payload_refused is True
                assert offsite_reason == "out_of_scope"

            await run.check(
                "The missing-field page ends `skipped` with reason `handler`, the "
                "bad Payload is refused with `payload_invalid` at enqueue, and "
                "the off-site link is answered `out_of_scope`",
                check_skip_payload_and_scope,
            )

            async def check_export() -> None:
                assert exported_records == [record.value for record in records]
                assert unwritable_error is not None
                assert unwritable_error.retryable is False
                assert partial_files == []

            await run.check(
                "Export writes the Dataset whole to a valid path, and an "
                "unwritable Export path raises `path_not_writable` leaving no "
                "partial file",
                check_export,
            )

            async def check_nothing_done() -> None:
                assert nothing_done is not None
                root = nothing_done.root
                assert root.reason == "no_seed_handled"
                assert root.seeds is not None
                assert len(root.seeds) == 1
                assert root.seeds[0].reason == "unsupported_scheme"
                assert root.seeds[0].count == 1

            await run.check(
                "The crawl of nothing reports `nothingDone`",
                check_nothing_done,
            )
        finally:
            if foxhound is not None:
                await foxhound.close()

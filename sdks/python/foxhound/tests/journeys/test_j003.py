"""J-003 on the `sdk-python` surface (ADRs 0063, 0069 and 0085).

"Crawl a JavaScript-rendered site with browser rendering, with screenshots and
a PDF of each page": crawls the Proving ground's `rendered/1` infinite feed
through `goodfetch_foxhound` with browser rendering, scrolls the feed to its
end so all 24 AJAX items load, reads each item's `name` from its open shadow
root, its `price` loaded by AJAX, and its `description` from its same-origin
iframe, keeps a PNG screenshot and a PDF of every rendered page, exports the
Dataset through the Python SDK, and verifies the Records with the oracle.
"""

from __future__ import annotations

import base64
import contextlib
import datetime
import json
from typing import TYPE_CHECKING, Any, cast

import anyio.to_thread
import pytest
from goodfetch_collie_client.generated.models import Count, Lifecycle
from goodfetch_foxhound import (
    AsyncCrawl,
    AsyncCrawlContext,
    AsyncFoxhound,
    ExportFormat,
    seed,
)
from goodfetch_test_support import JourneyRun, journey
from pydantic import BaseModel

if TYPE_CHECKING:
    from pathlib import Path

    from goodfetch_collie_client.generated.handles import AsyncPage
    from goodfetch_foxhound import AsyncCrawlRun
    from goodfetch_foxhound.generated.settings import CrawlSettings
    from goodfetch_test_support import ProvingGround

RUN_ID = "rendered-feed-py"
TASK = "rendered/1"
EXPECTED_PAGES = 25
PNG_MAGIC = b"\x89PNG\r\n\x1a\n"
PDF_MAGIC = b"%PDF-"


class ItemRecord(BaseModel):
    """One item record matching `rendered/1`'s oracle schema."""

    id: str
    name: str
    price: str
    description: str


def _settings_for(proving_ground: ProvingGround) -> CrawlSettings:
    """Browser rendering settings resolving the Proving ground's hosts."""
    resolve = {host: [address] for host, address in proving_ground.resolve.items()}
    return {
        "fetch": {"tier": "browser"},
        "browser": {"viewport": {"width": 1280, "height": 800}},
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


async def _capture_artifacts(page: AsyncPage) -> tuple[bytes, bytes]:
    """Captures a PNG screenshot and a PDF of `page` via a CDP session."""
    cdp = await page.new_cdp_session()
    try:
        png_result = cast(
            "dict[str, Any]",
            await cdp.send("Page.captureScreenshot", params={"format": "png"}),
        )
        pdf_result = cast(
            "dict[str, Any]",
            await cdp.send("Page.printToPDF", params={}),
        )
        png_b64 = png_result.get("data")
        pdf_b64 = pdf_result.get("data")
        if not isinstance(png_b64, str) or not png_b64:
            msg = "Page.captureScreenshot returned no base64 data"
            raise RuntimeError(msg)
        if not isinstance(pdf_b64, str) or not pdf_b64:
            msg = "Page.printToPDF returned no base64 data"
            raise RuntimeError(msg)
        return base64.b64decode(png_b64), base64.b64decode(pdf_b64)
    finally:
        with contextlib.suppress(Exception):
            await cdp.close()


@pytest.mark.covers(
    "row:SA-05",
    "row:CO-15",
    "row:CO-20",
    "row:CO-21",
    "row:SA-09",
)
@journey("J-003", "sdk-python", browser=True)
async def test_j003(run: JourneyRun) -> None:
    """J-003 on `sdk-python`."""
    proving_ground = run.proving_ground
    assert proving_ground is not None, "J-003 has a Proving ground"

    captured_artifacts: dict[str, tuple[bytes, bytes]] = {}
    artifact_paths: dict[str, tuple[Path, Path]] = {}
    exported_records: list[dict[str, Any]] = []

    crawl = AsyncCrawl()
    feed_label = crawl.label("feed")
    item_label = crawl.label("item")
    items = crawl.dataset("items", schema=ItemRecord)

    @crawl.handle(feed_label)
    async def handle_feed(context: AsyncCrawlContext[None]) -> None:
        page = context.page
        await page.locator("li.item").wait_for_count(Count(min=1))
        collected = await page.locator("li.item").scroll_collect(
            """(el) => {
                const id = el.dataset.id;
                const link = el.querySelector('a');
                if (!id || !link) return null;
                return { key: id, value: link.href };
            }"""
        )
        if collected.ended != "end_of_list":
            msg = (
                f"expected scroll_collect to reach end_of_list, got {collected.ended!r}"
            )
            raise RuntimeError(msg)
        for row in collected.rows:
            if not isinstance(row, str):
                msg = f"scroll_collect row value was not a URL string: {row!r}"
                raise TypeError(msg)
            await context.enqueue(row, item_label)
        captured_artifacts["feed"] = await _capture_artifacts(page)

    @crawl.handle(item_label)
    async def handle_item(context: AsyncCrawlContext[None]) -> None:
        page = context.page
        item_id = context.request.url.rstrip("/").rsplit("/", 1)[-1]
        if not item_id:
            msg = f"item URL had no ID segment: {context.request.url}"
            raise ValueError(msg)

        await page.locator("h1.name").wait_for()
        await page.locator(".price[data-price]").wait_for()
        await page.wait_for_function(
            """() => {
                const desc = document.querySelector('iframe.details')
                    ?.contentDocument?.querySelector('.description')?.textContent;
                return Boolean(desc && desc.length > 0);
            }"""
        )

        name = await page.locator("h1.name").evaluate_all(
            "(els) => els[0]?.textContent ?? ''"
        )
        price = await page.locator(".price").evaluate_all(
            "(els) => els[0]?.dataset.price ?? ''"
        )
        description = await page.evaluate(
            """() => document.querySelector('iframe.details')
                ?.contentDocument?.querySelector('.description')?.textContent ?? ''"""
        )
        if not isinstance(name, str) or not name:
            msg = "shadow root h1.name was empty"
            raise RuntimeError(msg)
        if not isinstance(price, str) or not price:
            msg = ".price[data-price] was empty"
            raise RuntimeError(msg)
        if not isinstance(description, str) or not description:
            msg = "iframe .description was empty"
            raise RuntimeError(msg)

        await context.push(
            items,
            ItemRecord(id=item_id, name=name, price=price, description=description),
        )
        captured_artifacts[item_id] = await _capture_artifacts(page)

    foxhound: AsyncFoxhound | None = None
    crawl_run: AsyncCrawlRun | None = None

    try:

        async def crawl_step() -> None:
            nonlocal foxhound, crawl_run
            start = await anyio.to_thread.run_sync(proving_ground.start_url, TASK)
            foxhound = await AsyncFoxhound.connect(env=run.env)
            crawl_run = await foxhound.start_crawl(
                crawl,
                run_id=RUN_ID,
                seeds=[seed(start, feed_label)],
                settings=_settings_for(proving_ground),
            )
            report = await crawl_run.finish()
            assert report.lifecycle == Lifecycle.finished, report
            async with crawl_run.outcomes() as stream:
                failed = [
                    outcome async for outcome in stream if outcome.root.kind == "failed"
                ]
            assert failed == [], f"crawl had failed outcomes: {failed!r}"

            artifacts_dir = run.test_env.folder / "artifacts"
            artifacts_dir.mkdir(parents=True, exist_ok=True)
            for name, (png, pdf) in captured_artifacts.items():
                png_path = artifacts_dir / f"{name}.png"
                pdf_path = artifacts_dir / f"{name}.pdf"
                png_path.write_bytes(png)
                pdf_path.write_bytes(pdf)
                artifact_paths[name] = (png_path, pdf_path)

        await run.step(
            "Crawl the feed with browser rendering, scrolling each page to its end, "
            "keeping a screenshot and a PDF of each page",
            crawl_step,
        )

        async def export_step() -> None:
            assert crawl_run is not None, "crawl started"
            out = run.test_env.folder / "items.json"
            exported = await crawl_run.export(items, format=ExportFormat.json)
            await exported.save_as(out)
            raw = out.read_text("utf-8")
            exported_records.extend(cast("list[dict[str, Any]]", json.loads(raw)))

        await run.step("Export the crawl's Dataset", export_step)
    finally:
        if crawl_run is not None:
            await crawl_run.close()
        if foxhound is not None:
            await foxhound.close()

    await run.expect_task(
        "The oracle verifies the crawl's Records",
        {"status": "success", "records": exported_records},
    )

    async def check_artifacts() -> None:
        assert len(artifact_paths) == EXPECTED_PAGES, (
            f"expected {EXPECTED_PAGES} rendered pages with screenshot and PDF, "
            f"got {len(artifact_paths)}"
        )
        for name, (png_path, pdf_path) in artifact_paths.items():
            png = png_path.read_bytes()
            pdf = pdf_path.read_bytes()
            assert png.startswith(PNG_MAGIC), (
                f"screenshot for {name} is not a valid PNG ({len(png)} bytes)"
            )
            assert pdf.startswith(PDF_MAGIC), (
                f"PDF for {name} is not a valid PDF ({len(pdf)} bytes)"
            )

    await run.check(
        "Each page the crawl rendered has its screenshot and its PDF",
        check_artifacts,
    )

"""J-081 on the `adapter-llamaindex` surface (ADRs 0063, 0070 and 0095).

"Load a crawl's Records into a retrieval program" (spec #611, issue 1523):
uses real `FoxhoundReader` (subclassing `llama_index.core.readers.base.BaseReader`
and yielding `llama_index.core.schema.Document`), `anyio` (works on both
`asyncio` and `trio`), zero sleeps, and deterministic synchronization for `follow=True`.
"""

from __future__ import annotations

from typing import TYPE_CHECKING, Any

import anyio
import pytest
from goodfetch_foxhound import AsyncCrawl, AsyncFoxhound, seed
from goodfetch_foxhound.testing import async_connect_over
from goodfetch_foxhound_llamaindex import FoxhoundReader
from goodfetch_test_support import Finished, JourneyRun, journey, play_script
from llama_index.core.readers.base import BaseReader
from llama_index.core.schema import Document

if TYPE_CHECKING:
    from goodfetch_foxhound import AsyncCrawlContext
    from goodfetch_foxhound.generated.settings import CrawlSettings
    from goodfetch_test_support import ProvingGround

HOST = "shop.test"
RUN_ID = "j081-py-llamaindex-catalog"


def _site_settings(proving_ground: ProvingGround) -> CrawlSettings:
    ip = proving_ground.resolve[HOST]
    return {
        "crawl": {"keep_alive": True},
        "fetch": {"tier": "http"},
        "network": {"resolve": {HOST: [ip]}},
        "egress": {"private_ranges": [HOST]},
        "site_preferences": {"respect_robots_txt": False},
    }


@pytest.mark.covers("adapter:llamaindex", "story:11-1138")
@journey("J-081", "adapter-llamaindex")
async def test_j081(run: JourneyRun) -> None:
    """J-081 (`adapter-llamaindex`): lazy `FoxhoundReader` + live `follow=True`."""
    proving_ground = run.proving_ground
    assert proving_ground is not None, "J-081 requires a Proving ground"
    urls = [proving_ground.url(HOST, f"/{n}") for n in range(1, 5)]

    crawl = AsyncCrawl()
    item_label = crawl.label("item")
    catalog_ds = crawl.dataset("catalog")

    @crawl.handle(item_label)
    async def handle_item(context: AsyncCrawlContext[None]) -> None:
        slug = context.request.url.rsplit("/", 1)[-1]
        item: dict[str, Any] = {"body": f"Catalog page {slug}", "slug": slug}
        await context.push(catalog_ds, item)

    foxhound = await AsyncFoxhound.connect(env=run.env)
    crawl_run: Any = None
    lazy_numbers: list[int] = []
    lazy_script_ok = False
    full_docs: list[Document] = []
    followed_numbers: list[int] = []

    try:

        async def step_start_crawl() -> None:
            nonlocal crawl_run
            crawl_run = await foxhound.start_crawl(
                crawl,
                run_id=RUN_ID,
                seeds=[
                    seed(urls[0], item_label),
                    seed(urls[1], item_label),
                    seed(urls[2], item_label),
                ],
                settings=_site_settings(proving_ground),
            )
            async with crawl_run.records(catalog_ds) as stream:
                async for rec in stream:
                    if rec.number >= 3:
                        break

        await run.step(
            "Start a Foxhound crawl over the Proving ground's catalog pages, "
            "committing multiple Records into the `catalog` Dataset",
            step_start_crawl,
        )

        async def step_lazy_two() -> None:
            nonlocal lazy_script_ok
            reader = FoxhoundReader(
                foxhound,
                run_id=RUN_ID,
                dataset="catalog",
                content_field="body",
                metadata_fields=["slug"],
                follow=False,
            )
            assert isinstance(reader, BaseReader)
            async for doc in reader.aiter_data():
                assert isinstance(doc, Document)
                lazy_numbers.append(int(doc.metadata["number"]))
                if len(lazy_numbers) == 2:
                    break

            played = play_script("sdk-python/crawl/loader-lazy.json")
            scripted = await async_connect_over(played.transport)
            try:
                scripted_reader = FoxhoundReader(
                    scripted,
                    run_id="lazy-run",
                    dataset="catalog",
                    content_field="body",
                    metadata_fields=["category"],
                    follow=False,
                )
                seen = 0
                async for _doc in scripted_reader.aiter_data():
                    seen += 1
                    if seen == 2:
                        break
            finally:
                await scripted.close()
            lazy_script_ok = played.done() == Finished()

        await run.step(
            "Consume two Documents lazily from `FoxhoundDatasetLoader` (TypeScript "
            "and Python) and `FoxhoundReader` (Python) with `follow = false` and "
            "verify that the underlying stream stops after two Documents without "
            "reading the rest",
            step_lazy_two,
        )

        async def step_full_read() -> None:
            reader = FoxhoundReader(
                foxhound,
                run_id=RUN_ID,
                dataset="catalog",
                content_field="body",
                metadata_fields=["slug"],
                follow=False,
            )
            full_docs.extend(await reader.aload_data())

        await run.step(
            "Read the full `catalog` Dataset through each loader with `contentField` "
            "and `metadataFields` set, verifying every Document carries `run_id`, "
            "`dataset`, `number`, `url`, `request_id`, `committed_at`, and the "
            "requested metadata fields, matching the oracle",
            step_full_read,
        )

        async def step_follow_live() -> None:
            follow_reader = FoxhoundReader(
                foxhound,
                run_id=RUN_ID,
                dataset="catalog",
                content_field="body",
                metadata_fields=["slug"],
                after=2,
                follow=True,
            )
            saw_third = anyio.Event()
            saw_fourth = anyio.Event()

            async def consume() -> None:
                async for doc in follow_reader.aiter_data():
                    assert isinstance(doc, Document)
                    num = int(doc.metadata["number"])
                    followed_numbers.append(num)
                    if num == 3:
                        saw_third.set()
                    if num == 4:
                        saw_fourth.set()

            async with anyio.create_task_group() as tg:
                tg.start_soon(consume)
                await saw_third.wait()
                await crawl_run.add_seed(urls[3], item_label)
                await saw_fourth.wait()
                await crawl_run.finish()

        await run.step(
            "Start a live crawl with `crawl.keep_alive`, open a concurrent reader "
            "with `follow = true` while the crawl is still live (proving no writer "
            "lock is taken), commit additional Records, finish the Run, and verify "
            "the reader yields the newly committed Records and ends with the Run",
            step_follow_live,
        )

        async def check_lazy() -> None:
            assert lazy_numbers == [1, 2]
            assert lazy_script_ok is True

        await run.check(
            "Consuming two Documents from each loader reads only two Records from "
            "the stream and closes it cleanly",
            check_lazy,
        )

        async def check_metadata() -> None:
            assert len(full_docs) == 3
            for idx, doc in enumerate(full_docs, start=1):
                assert isinstance(doc, Document)
                assert doc.metadata["run_id"] == RUN_ID
                assert doc.metadata["dataset"] == "catalog"
                assert doc.metadata["number"] == idx
                assert isinstance(doc.metadata["url"], str)
                assert isinstance(doc.metadata["request_id"], str)
                assert isinstance(doc.metadata["committed_at"], str)
                assert isinstance(doc.metadata["slug"], str)
                assert doc.text == f"Catalog page {doc.metadata['slug']}"

        await run.check(
            "Every loaded Document carries the requested `pageContent`/`text` and "
            "metadata (`run_id`, `dataset`, `number`, `url`, `request_id`, "
            "`committed_at`, plus requested `metadataFields`)",
            check_metadata,
        )

        async def check_follow() -> None:
            assert followed_numbers == [3, 4]

        await run.check(
            "With `follow = true`, each loader reads concurrently without a writer "
            "lock, yields Records committed while the Run is live, and terminates "
            "cleanly when the Run ends",
            check_follow,
        )
    finally:
        if crawl_run is not None:
            await crawl_run.close()
        await foxhound.close()

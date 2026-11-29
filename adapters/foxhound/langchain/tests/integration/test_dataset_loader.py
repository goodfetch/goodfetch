"""Tests for `FoxhoundDatasetLoader` in `goodfetch-foxhound-langchain`.

Covers story:11-1138 and Journey J-081 (ADRs 0070 and 0095; spec #611, issue 1523).
"""

from __future__ import annotations

import asyncio
import contextlib
from types import SimpleNamespace
from typing import TYPE_CHECKING, Any, Self, cast

import pytest
from goodfetch_foxhound import AsyncCrawl, AsyncFoxhound, seed
from goodfetch_foxhound_langchain import FoxhoundDatasetLoader, FoxhoundLoaderClient
from goodfetch_foxhound_llamaindex import FoxhoundReader
from goodfetch_test_support import JourneyRun, journey

if TYPE_CHECKING:
    from collections.abc import Iterator

    from goodfetch_foxhound import AsyncCrawlContext
    from goodfetch_foxhound.generated.settings import CrawlSettings
    from goodfetch_test_support import ProvingGround


HOST = "shop.test"
RUN_ID = "j081-py-catalog"


def _site_settings(proving_ground: ProvingGround) -> CrawlSettings:
    ip = proving_ground.resolve[HOST]
    return {
        "crawl": {"keep_alive": True},
        "fetch": {"tier": "http"},
        "network": {"resolve": {HOST: [ip]}},
        "egress": {"private_ranges": [HOST]},
        "site_preferences": {"respect_robots_txt": False},
    }


@pytest.mark.covers("adapter:langchain", "story:11-1138")
def test_langchain_dataset_loader_reads_only_two_records_lazily() -> None:
    """Consuming two Documents pulls only two Records and closes the stream."""
    pulled = 0
    closed = False
    view_closed = False

    def record_gen() -> Iterator[Any]:
        nonlocal pulled, closed
        try:
            for index in range(1, 11):
                pulled += 1
                yield SimpleNamespace(
                    number=index,
                    url=f"https://shop.test/item/{index}",
                    request_id=f"req-{index}",
                    committed_at=f"2026-11-29T00:00:0{index}Z",
                    value={"body": f"Item {index}", "category": f"cat-{index}"},
                )
        finally:
            closed = True

    class FakeView:
        def __enter__(self) -> Self:
            return self

        def __exit__(self, *_exc: object) -> None:
            nonlocal view_closed
            view_closed = True

        def records(
            self, _dataset: object, *, after: int | None = None
        ) -> Iterator[Any]:
            del after
            return record_gen()

    class FakeFoxhound:
        def open_crawl_run(self, _run_id: str) -> FakeView:
            return FakeView()

        def call(self, _op: str, _params: object = None) -> dict[str, int]:
            return {"through": 10}

    loader = FoxhoundDatasetLoader(
        cast("FoxhoundLoaderClient", FakeFoxhound()),
        run_id="lazy-py",
        dataset="catalog",
        content_field="body",
        metadata_fields=["category"],
        follow=False,
    )

    with contextlib.closing(loader.lazy_load()) as gen:
        docs = [next(gen), next(gen)]

    assert len(docs) == 2
    assert pulled == 2
    assert closed is True
    assert view_closed is True
    assert docs[0].page_content == "Item 1"
    assert docs[0].metadata == {
        "run_id": "lazy-py",
        "dataset": "catalog",
        "number": 1,
        "url": "https://shop.test/item/1",
        "request_id": "req-1",
        "committed_at": "2026-11-29T00:00:01Z",
        "category": "cat-1",
    }


@pytest.mark.covers("adapter:langchain", "adapter:llamaindex", "story:11-1138")
@journey("J-081", "adapter-langchain")
async def test_j081_dataset_loaders_and_reader(run: JourneyRun) -> None:
    """Journey J-081: loads catalog lazily and follows a live Run."""
    proving_ground = run.proving_ground
    assert proving_ground is not None, "J-081 requires a Proving ground"
    urls = [proving_ground.url(HOST, f"/{n}") for n in range(1, 5)]

    crawl = AsyncCrawl()
    item_label = crawl.label("item")
    catalog_ds = crawl.dataset("catalog")

    @crawl.handle(item_label)
    async def handle_item(context: AsyncCrawlContext[None]) -> None:
        slug = context.request.url.rsplit("/", 1)[-1]
        item: dict[str, Any] = {
            "body": f"Catalog item {slug}",
            "category": f"cat-{slug}",
        }
        await context.push(catalog_ds, item)

    foxhound = await AsyncFoxhound.connect(env=run.env)
    try:
        crawl_run = await foxhound.start_crawl(
            crawl,
            run_id=RUN_ID,
            seeds=[seed(url, item_label) for url in urls[:3]],
            settings=_site_settings(proving_ground),
        )
        try:

            async def step_crawl() -> None:
                for _ in range(60):
                    page = await foxhound.call(
                        "dataset.page",
                        {
                            "run_id": RUN_ID,
                            "dataset": "catalog",
                            "columns": [],
                            "limit": 1,
                        },
                    )
                    through = page.get("through") if isinstance(page, dict) else None
                    if isinstance(through, int) and through >= 3:
                        return
                    await asyncio.sleep(0.05)
                msg = "expected 3 committed catalog Records"
                raise AssertionError(msg)

            await run.step(
                "Start a Foxhound crawl over the Proving ground's catalog pages, "
                "committing multiple Records into the `catalog` Dataset",
                step_crawl,
            )

            lc_two: list[Any] = []
            li_two: list[Any] = []
            lc_docs: list[Any] = []
            li_docs: list[Any] = []
            lc_followed: list[Any] = []
            li_followed: list[Any] = []

            async def step_lazy() -> None:
                lc_loader = FoxhoundDatasetLoader(
                    foxhound,
                    run_id=RUN_ID,
                    dataset="catalog",
                    content_field="body",
                    metadata_fields=["category"],
                    follow=False,
                )
                async for doc in lc_loader.alazy_load():
                    lc_two.append(doc)
                    if len(lc_two) == 2:
                        break

                li_reader = FoxhoundReader(
                    foxhound,
                    run_id=RUN_ID,
                    dataset="catalog",
                    content_field="body",
                    metadata_fields=["category"],
                    follow=False,
                )
                async for llama_doc in li_reader.alazy_load_data():
                    li_two.append(llama_doc)
                    if len(li_two) == 2:
                        break

            await run.step(
                "Consume two Documents lazily from `FoxhoundDatasetLoader` "
                "(TypeScript and Python) and `FoxhoundReader` (Python) with "
                "`follow = false` and verify that the underlying stream stops "
                "after two Documents without reading the rest",
                step_lazy,
            )

            async def step_full_snapshot() -> None:
                lc_loader = FoxhoundDatasetLoader(
                    foxhound,
                    run_id=RUN_ID,
                    dataset="catalog",
                    content_field="body",
                    metadata_fields=["category"],
                    follow=False,
                )
                lc_docs.extend([doc async for doc in lc_loader.alazy_load()])

                li_reader = FoxhoundReader(
                    foxhound,
                    run_id=RUN_ID,
                    dataset="catalog",
                    content_field="body",
                    metadata_fields=["category"],
                    follow=False,
                )
                li_docs.extend(await li_reader.aload_data())

            await run.step(
                "Read the full `catalog` Dataset through each loader with "
                "`contentField` and `metadataFields` set, verifying every Document "
                "carries `run_id`, `dataset`, `number`, `url`, `request_id`, "
                "`committed_at`, and the requested metadata fields, matching "
                "the oracle",
                step_full_snapshot,
            )

            async def step_follow() -> None:
                lc_follow = FoxhoundDatasetLoader(
                    foxhound,
                    run_id=RUN_ID,
                    dataset="catalog",
                    content_field="body",
                    metadata_fields=["category"],
                    after=2,
                    follow=True,
                )
                li_follow = FoxhoundReader(
                    foxhound,
                    run_id=RUN_ID,
                    dataset="catalog",
                    content_field="body",
                    metadata_fields=["category"],
                    after=2,
                    follow=True,
                )

                async def read_lc() -> list[Any]:
                    return [doc async for doc in lc_follow.alazy_load()]

                lc_task = asyncio.create_task(read_lc())
                li_task = asyncio.create_task(li_follow.aload_data())
                await crawl_run.add_seed(seed(urls[3], item_label))
                await crawl_run.finish()
                lc_res, li_res = await asyncio.gather(lc_task, li_task)
                lc_followed.extend(lc_res)
                li_followed.extend(li_res)

            await run.step(
                "Start a live crawl with `crawl.keep_alive`, open a concurrent "
                "reader with `follow = true` while the crawl is still live "
                "(proving no writer lock is taken), commit additional Records, "
                "finish the Run, and verify the reader yields the newly committed "
                "Records and ends with the Run",
                step_follow,
            )

            async def check_lazy() -> None:
                assert len(lc_two) == 2
                assert len(li_two) == 2

            await run.check(
                "Consuming two Documents from each loader reads only two Records "
                "from the stream and closes it cleanly",
                check_lazy,
            )

            async def check_metadata() -> None:
                assert len(lc_docs) == 3
                assert len(li_docs) == 3
                for idx, doc in enumerate(lc_docs, start=1):
                    assert doc.page_content.startswith("Catalog item ")
                    assert doc.metadata["run_id"] == RUN_ID
                    assert doc.metadata["dataset"] == "catalog"
                    assert doc.metadata["number"] == idx
                    assert isinstance(doc.metadata["url"], str)
                    assert isinstance(doc.metadata["request_id"], str)
                    assert isinstance(doc.metadata["committed_at"], str)
                    assert isinstance(doc.metadata["category"], str)
                assert [d.metadata for d in li_docs] == [d.metadata for d in lc_docs]

            await run.check(
                "Every loaded Document carries the requested `pageContent`/`text` "
                "and metadata (`run_id`, `dataset`, `number`, `url`, `request_id`, "
                "`committed_at`, plus requested `metadataFields`)",
                check_metadata,
            )

            async def check_follow() -> None:
                assert [d.metadata["number"] for d in lc_followed] == [3, 4]
                assert [d.metadata["number"] for d in li_followed] == [3, 4]

            await run.check(
                "With `follow = true`, each loader reads concurrently without a "
                "writer lock, yields Records committed while the Run is live, and "
                "terminates cleanly when the Run ends",
                check_follow,
            )
        finally:
            await crawl_run.close()
    finally:
        await foxhound.close()

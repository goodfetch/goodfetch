"""Tests for `FoxhoundReader` in `goodfetch-foxhound-llamaindex`.

Covers story:11-1138 and Journey J-081 (ADRs 0070 and 0095; spec #611, issue 1523).
"""

from __future__ import annotations

import contextlib
import threading
import time
from types import SimpleNamespace
from typing import TYPE_CHECKING, Any, Self, cast

import pytest
from goodfetch_foxhound import Crawl, Foxhound, seed
from goodfetch_foxhound_llamaindex import FoxhoundReader, FoxhoundReaderClient
from goodfetch_test_support import Product

if TYPE_CHECKING:
    from collections.abc import Iterator

    from goodfetch_foxhound import CrawlContext
    from goodfetch_test_support import ProvingGround


@pytest.fixture
def proving_ground_seed() -> int:
    """Seed for Journey J-081 Proving ground."""
    return 81


@pytest.mark.covers("adapter:llamaindex", "story:11-1138")
def test_llamaindex_reader_reads_only_two_records_lazily() -> None:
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

    reader = FoxhoundReader(
        cast("FoxhoundReaderClient", FakeFoxhound()),
        run_id="lazy-llama",
        dataset="catalog",
        content_field="body",
        metadata_fields=["category"],
        follow=False,
    )

    with contextlib.closing(reader.lazy_load_data()) as gen:
        docs = [next(gen), next(gen)]

    assert len(docs) == 2
    assert pulled == 2
    assert closed is True
    assert view_closed is True
    assert docs[0].text == "Item 1"
    assert docs[0].get_content() == "Item 1"
    assert docs[0].metadata == {
        "run_id": "lazy-llama",
        "dataset": "catalog",
        "number": 1,
        "url": "https://shop.test/item/1",
        "request_id": "req-1",
        "committed_at": "2026-11-29T00:00:01Z",
        "category": "cat-1",
    }


@pytest.mark.covers("adapter:llamaindex", "story:11-1138")
@pytest.mark.parametrize("product", [Product.FOXHOUND])
def test_j081_llamaindex_reader_sync_live_and_follow(
    env: dict[str, str],
    proving_ground: ProvingGround,
    product: Product,
) -> None:
    """Sync FoxhoundReader loads catalog lazily and follows a live Run."""
    assert product is Product.FOXHOUND
    host = "shop.test"
    ip = proving_ground.resolve[host]
    urls = [proving_ground.url(host, f"/{n}") for n in range(1, 5)]
    run_id = "j081-py-llama-catalog"

    crawl = Crawl()
    item_label = crawl.label("item")
    catalog_ds = crawl.dataset("catalog")

    @crawl.handle(item_label)
    def handle_item(context: CrawlContext[None]) -> None:
        slug = context.request.url.rsplit("/", 1)[-1]
        item: dict[str, Any] = {
            "body": f"Catalog item {slug}",
            "category": f"cat-{slug}",
        }
        context.push(catalog_ds, item)

    with Foxhound.connect(env=env) as foxhound:
        with foxhound.start_crawl(
            crawl,
            run_id=run_id,
            seeds=[seed(url, item_label) for url in urls[:3]],
            settings={
                "crawl": {"keep_alive": True},
                "fetch": {"tier": "http"},
                "network": {"resolve": {host: [ip]}},
                "egress": {"private_ranges": [host]},
                "site_preferences": {"respect_robots_txt": False},
            },
        ) as crawl_run:
            for _ in range(60):
                page = foxhound.call(
                    "dataset.page",
                    {
                        "run_id": run_id,
                        "dataset": "catalog",
                        "columns": [],
                        "limit": 1,
                    },
                )
                through = page.get("through") if isinstance(page, dict) else None
                if isinstance(through, int) and through >= 3:
                    break
                time.sleep(0.05)

            reader = FoxhoundReader(
                foxhound,
                run_id=run_id,
                dataset="catalog",
                content_field="body",
                metadata_fields=["category"],
                follow=False,
            )
            with contextlib.closing(reader.lazy_load_data()) as gen:
                first_two = [next(gen), next(gen)]
            assert len(first_two) == 2
            for idx, doc in enumerate(first_two, start=1):
                assert doc.text.startswith("Catalog item ")
                assert doc.metadata["run_id"] == run_id
                assert doc.metadata["dataset"] == "catalog"
                assert doc.metadata["number"] == idx
                assert isinstance(doc.metadata["url"], str)
                assert isinstance(doc.metadata["request_id"], str)
                assert isinstance(doc.metadata["committed_at"], str)
                assert isinstance(doc.metadata["category"], str)

            snapshot = reader.load_data()
            assert len(snapshot) == 3

            followed: list[Any] = []
            follow_reader = FoxhoundReader(
                foxhound,
                run_id=run_id,
                dataset="catalog",
                content_field="body",
                metadata_fields=["category"],
                after=2,
                follow=True,
            )

            def reader_thread() -> None:
                followed.extend(follow_reader.load_data())

            thread = threading.Thread(target=reader_thread)
            thread.start()
            crawl_run.add_seed(seed(urls[3], item_label))
            crawl_run.finish()
            thread.join(timeout=20)
            assert not thread.is_alive()
            assert [doc.metadata["number"] for doc in followed] == [3, 4]

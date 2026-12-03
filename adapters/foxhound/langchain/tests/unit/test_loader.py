"""Unit tests for `FoxhoundDatasetLoader` in `goodfetch-foxhound-langchain`.

Uses the Scripted engine (`sdk-python/crawl/loader-lazy.json`) with zero
hand-written SDK fakes to prove:
- 2-record laziness (`$/cancel` sent immediately after 2 Documents);
- authoritative provenance keys (`run_id`, `dataset`, `number`, `url`,
  `request_id`, `committed_at`) cannot be clobbered by `metadata_fields`;
- `alazy_load` offloads sync clients via `anyio.to_thread.run_sync` (works on
  both `asyncio` and `trio`);
- async client detection uses `open_crawl_run` rather than `.call`.
"""

from __future__ import annotations

import contextlib
import threading
from datetime import UTC, datetime
from typing import TYPE_CHECKING, Self, cast

import anyio
import pytest
from goodfetch_foxhound.crawl import DatasetRecord
from goodfetch_foxhound.generated.models import RecordProvenance
from goodfetch_foxhound.testing import async_connect_over, connect_over
from goodfetch_foxhound_langchain import FoxhoundDatasetLoader, FoxhoundLoaderClient
from goodfetch_test_support import Finished, play_script

if TYPE_CHECKING:
    from collections.abc import AsyncIterator, Iterator

    from langchain_core.documents import Document


@pytest.mark.covers("adapter:langchain", "story:11-1138")
def test_sync_loader_cancels_after_two_records_and_preserves_provenance() -> None:
    """Sync `lazy_load` sends `$/cancel` after 2 Documents and protects provenance."""
    played = play_script("sdk-python/crawl/loader-lazy.json")
    with connect_over(played.transport) as foxhound:
        loader = FoxhoundDatasetLoader(
            foxhound,
            run_id="lazy-run",
            dataset="catalog",
            content_field="body",
            metadata_fields=["category", "url", "number"],
            follow=False,
        )
        with contextlib.closing(loader.lazy_load()) as gen:
            docs = [next(gen), next(gen)]

    assert played.done() == Finished()
    assert len(docs) == 2
    assert docs[0].page_content == "Item 1 body"
    assert docs[0].metadata == {
        "run_id": "lazy-run",
        "dataset": "catalog",
        "number": 1,
        "url": "https://shop.test/item/1",
        "request_id": "req-1",
        "committed_at": "2026-11-29T00:00:01+00:00",
        "category": "cat-1",
    }
    assert docs[1].page_content == "Item 2 body"
    assert docs[1].metadata["number"] == 2
    assert docs[1].metadata["category"] == "cat-2"


@pytest.mark.covers("adapter:langchain", "story:11-1138")
@pytest.mark.anyio
async def test_async_loader_cancels_after_two_records_on_scripted_engine() -> None:
    """Async `alazy_load` sends `$/cancel` after 2 Documents on asyncio and trio."""
    played = play_script("sdk-python/crawl/loader-lazy.json")
    foxhound = await async_connect_over(played.transport)
    try:
        loader = FoxhoundDatasetLoader(
            foxhound,
            run_id="lazy-run",
            dataset="catalog",
            content_field="body",
            metadata_fields=["category", "url", "number"],
            follow=False,
        )
        docs: list[Document] = []
        async for doc in loader.alazy_load():
            docs.append(doc)
            if len(docs) == 2:
                break
    finally:
        await foxhound.close()

    assert played.done() == Finished()
    assert len(docs) == 2
    assert docs[0].metadata["url"] == "https://shop.test/item/1"
    assert docs[0].metadata["number"] == 1


@pytest.mark.covers("adapter:langchain", "story:11-1138")
@pytest.mark.anyio
async def test_alazy_load_offloads_sync_client_and_detects_async() -> None:
    """`alazy_load` offloads sync clients and detects async via `open_crawl_run`."""
    loop_thread = threading.get_ident()
    observed_threads: list[int] = []

    class _SyncView:
        def __enter__(self) -> Self:
            observed_threads.append(threading.get_ident())
            return self

        def __exit__(self, *_exc: object) -> None:
            return None

        def records(
            self,
            _dataset: object,
            *,
            after: int | None = None,
            through: int | None = None,
        ) -> Iterator[DatasetRecord[dict[str, object]]]:
            del after, through
            observed_threads.append(threading.get_ident())
            yield DatasetRecord(
                number=1,
                value={"body": "offloaded"},
                request_id="req-1",
                url="https://shop.test/1",
                committed_at=datetime(2026, 11, 29, tzinfo=UTC),
                provenance=RecordProvenance(request_id="req-1"),
            )

    class _SyncOnlyClient:
        def open_crawl_run(self, _run_id: str) -> _SyncView:
            return _SyncView()

    sync_loader = FoxhoundDatasetLoader(
        cast("FoxhoundLoaderClient", _SyncOnlyClient()),
        run_id="r-sync",
        dataset="catalog",
        content_field="body",
        follow=True,
    )
    sync_docs = [doc async for doc in sync_loader.alazy_load()]
    assert [d.page_content for d in sync_docs] == ["offloaded"]
    assert observed_threads and all(tid != loop_thread for tid in observed_threads)

    # Async client without `.call` must still be routed to the async path.
    class _AsyncViewNoCall:
        async def __aenter__(self) -> Self:
            return self

        async def __aexit__(self, *_exc: object) -> None:
            return None

        async def records(
            self,
            _dataset: object,
            *,
            after: int | None = None,
            through: int | None = None,
        ) -> AsyncIterator[DatasetRecord[dict[str, object]]]:
            del after, through
            await anyio.lowlevel.checkpoint()
            yield DatasetRecord(
                number=1,
                value={"body": "async-no-call"},
                request_id="req-a1",
                url="https://shop.test/a1",
                committed_at=datetime(2026, 11, 29, tzinfo=UTC),
                provenance=RecordProvenance(request_id="req-a1"),
            )

    class _AsyncNoCallClient:
        async def open_crawl_run(self, _run_id: str) -> _AsyncViewNoCall:
            return _AsyncViewNoCall()

    async_loader = FoxhoundDatasetLoader(
        cast("FoxhoundLoaderClient", _AsyncNoCallClient()),
        run_id="r-async",
        dataset="catalog",
        content_field="body",
        follow=False,
    )
    with pytest.raises(TypeError, match="alazy_load"):
        list(async_loader.lazy_load())
    async_docs = [doc async for doc in async_loader.alazy_load()]
    assert [d.page_content for d in async_docs] == ["async-no-call"]


@pytest.mark.covers("adapter:langchain", "story:11-1138")
@pytest.mark.anyio
async def test_loader_ignores_boolean_through_cursor() -> None:
    """Boolean `through` values from `dataset.page` are rejected as non-int."""
    observed_sync_through: list[int | None] = []
    observed_async_through: list[int | None] = []

    class _SyncBoolThroughView:
        def __enter__(self) -> Self:
            return self

        def __exit__(self, *_exc: object) -> None:
            return None

        def records(
            self,
            _dataset: object,
            *,
            after: int | None = None,
            through: int | None = None,
        ) -> Iterator[DatasetRecord[dict[str, object]]]:
            del after
            observed_sync_through.append(through)
            return iter(())

    class _SyncBoolThroughClient:
        def call(self, _method: str, _params: object) -> dict[str, object]:
            return {"through": True}

        def open_crawl_run(self, _run_id: str) -> _SyncBoolThroughView:
            return _SyncBoolThroughView()

    class _AsyncBoolThroughView:
        async def __aenter__(self) -> Self:
            return self

        async def __aexit__(self, *_exc: object) -> None:
            return None

        async def records(
            self,
            _dataset: object,
            *,
            after: int | None = None,
            through: int | None = None,
        ) -> AsyncIterator[DatasetRecord[dict[str, object]]]:
            del after
            observed_async_through.append(through)
            if False:
                yield cast("DatasetRecord[dict[str, object]]", None)

    class _AsyncBoolThroughClient:
        async def call(self, _method: str, _params: object) -> dict[str, object]:
            await anyio.lowlevel.checkpoint()
            return {"through": True}

        async def open_crawl_run(self, _run_id: str) -> _AsyncBoolThroughView:
            return _AsyncBoolThroughView()

    sync_loader = FoxhoundDatasetLoader(
        cast("FoxhoundLoaderClient", _SyncBoolThroughClient()),
        run_id="r-bool",
        dataset="catalog",
        follow=False,
    )
    assert list(sync_loader.lazy_load()) == []
    assert observed_sync_through == [None]

    async_loader = FoxhoundDatasetLoader(
        cast("FoxhoundLoaderClient", _AsyncBoolThroughClient()),
        run_id="r-bool",
        dataset="catalog",
        follow=False,
    )
    assert [doc async for doc in async_loader.alazy_load()] == []
    assert observed_async_through == [None]

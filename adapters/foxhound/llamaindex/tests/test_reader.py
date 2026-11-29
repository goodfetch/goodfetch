"""Unit tests for `FoxhoundReader` in `goodfetch-foxhound-llamaindex`.

Proves (ADRs 0069, 0070 and 0095; spec #611, issue 1523):
- `FoxhoundReader` subclasses real `llama_index.core.readers.base.BaseReader`
  and yields real `llama_index.core.schema.Document` instances;
- 2-record laziness over the Scripted engine (`$/cancel` sent immediately after
  2 Documents, with zero hand-written SDK fakes);
- authoritative provenance metadata cannot be clobbered by `metadata_fields`;
- `aiter_data` / `alazy_load_data` offload sync clients via
  `anyio.to_thread.run_sync` and detect async clients via `open_crawl_run`.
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
from goodfetch_foxhound_llamaindex import FoxhoundReader, FoxhoundReaderClient
from goodfetch_test_support import Finished, play_script
from llama_index.core.readers.base import BaseReader
from llama_index.core.schema import Document

if TYPE_CHECKING:
    from collections.abc import AsyncIterator, Iterator


@pytest.mark.covers("adapter:llamaindex", "story:11-1138")
def test_sync_reader_subclasses_base_reader_and_protects_provenance() -> None:
    """Sync `lazy_load_data` yields Documents, cancels after 2, keeps provenance."""
    played = play_script("sdk-python/crawl/loader-lazy.json")
    with connect_over(played.transport) as foxhound:
        reader = FoxhoundReader(
            foxhound,
            run_id="lazy-run",
            dataset="catalog",
            content_field="body",
            metadata_fields=["category", "url", "number"],
            follow=False,
        )
        assert isinstance(reader, BaseReader)
        with contextlib.closing(reader.lazy_load_data()) as gen:
            docs = [next(gen), next(gen)]

    assert played.done() == Finished()
    assert len(docs) == 2
    assert all(isinstance(d, Document) for d in docs)
    assert docs[0].text == "Item 1 body"
    assert docs[0].get_content() == "Item 1 body"
    assert docs[0].id_ == "lazy-run:catalog:1"
    assert docs[0].metadata == {
        "run_id": "lazy-run",
        "dataset": "catalog",
        "number": 1,
        "url": "https://shop.test/item/1",
        "request_id": "req-1",
        "committed_at": "2026-11-29T00:00:01+00:00",
        "category": "cat-1",
    }
    assert docs[1].text == "Item 2 body"
    assert docs[1].metadata["number"] == 2
    assert docs[1].metadata["category"] == "cat-2"


@pytest.mark.covers("adapter:llamaindex", "story:11-1138")
@pytest.mark.anyio
async def test_async_reader_cancels_after_two_records_on_scripted_engine() -> None:
    """Async `aiter_data` cancels after 2 Documents on both asyncio and trio."""
    played = play_script("sdk-python/crawl/loader-lazy.json")
    foxhound = await async_connect_over(played.transport)
    try:
        reader = FoxhoundReader(
            foxhound,
            run_id="lazy-run",
            dataset="catalog",
            content_field="body",
            metadata_fields=["category", "url", "number"],
            follow=False,
        )
        docs: list[Document] = []
        async for doc in reader.aiter_data():
            assert isinstance(doc, Document)
            docs.append(doc)
            if len(docs) == 2:
                break
    finally:
        await foxhound.close()

    assert played.done() == Finished()
    assert len(docs) == 2
    assert docs[0].metadata["url"] == "https://shop.test/item/1"
    assert docs[0].metadata["number"] == 1


@pytest.mark.covers("adapter:llamaindex", "story:11-1138")
@pytest.mark.anyio
async def test_aiter_data_offloads_sync_client_and_detects_async() -> None:
    """`aiter_data` offloads sync clients and detects async via `open_crawl_run`."""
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
                value={"body": "offloaded-llama"},
                request_id="req-1",
                url="https://shop.test/1",
                committed_at=datetime(2026, 11, 29, tzinfo=UTC),
                provenance=RecordProvenance(request_id="req-1"),
            )

    class _SyncOnlyClient:
        def open_crawl_run(self, _run_id: str) -> _SyncView:
            return _SyncView()

    sync_reader = FoxhoundReader(
        cast("FoxhoundReaderClient", _SyncOnlyClient()),
        run_id="r-sync",
        dataset="catalog",
        content_field="body",
        follow=True,
    )
    sync_docs = list(await sync_reader.alazy_load_data())
    assert [d.text for d in sync_docs] == ["offloaded-llama"]
    assert observed_threads and all(tid != loop_thread for tid in observed_threads)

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
                value={"body": "async-llama-no-call"},
                request_id="req-a1",
                url="https://shop.test/a1",
                committed_at=datetime(2026, 11, 29, tzinfo=UTC),
                provenance=RecordProvenance(request_id="req-a1"),
            )

    class _AsyncNoCallClient:
        async def open_crawl_run(self, _run_id: str) -> _AsyncViewNoCall:
            return _AsyncViewNoCall()

    async_reader = FoxhoundReader(
        cast("FoxhoundReaderClient", _AsyncNoCallClient()),
        run_id="r-async",
        dataset="catalog",
        content_field="body",
        follow=False,
    )
    with pytest.raises(TypeError, match="alazy_load_data"):
        list(async_reader.lazy_load_data())
    async_docs = [doc async for doc in async_reader.aiter_data()]
    assert [d.text for d in async_docs] == ["async-llama-no-call"]

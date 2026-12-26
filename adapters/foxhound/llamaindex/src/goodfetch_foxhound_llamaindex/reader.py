"""`FoxhoundReader` for `goodfetch-foxhound-llamaindex` (ADRs 0070, 0095).

Lazily reads committed Records from a Foxhound crawl's Dataset through
`open_crawl_run` without taking a writer lock, subclassing LlamaIndex's
`BaseReader` and returning real `llama_index.core.schema.Document` instances.
"""

from __future__ import annotations

from typing import TYPE_CHECKING, Any

from llama_index.core.readers.base import BaseReader
from llama_index.core.schema import Document

from .generated._dataset_page import (
    DatasetClient as FoxhoundReaderClient,
)
from .generated._dataset_page import (
    iter_dataset_documents_async,
    iter_dataset_documents_sync,
    record_content_and_metadata,
)

if TYPE_CHECKING:
    from collections.abc import AsyncIterator, Generator, Iterable, Sequence

    from goodfetch_foxhound.crawl import DatasetRecord

__all__ = ["FoxhoundReader", "FoxhoundReaderClient"]


class FoxhoundReader(BaseReader):
    """LlamaIndex `BaseReader` for lazily reading a Foxhound crawl's Dataset.

    Takes the same arguments as `FoxhoundDatasetLoader`: `run_id`, `dataset`,
    `content_field`, `metadata_fields`, `after`, and `follow`. Reads through
    `open_crawl_run` without taking a writer lock.
    """

    def __init__(
        self,
        foxhound: FoxhoundReaderClient,
        *,
        run_id: str,
        dataset: str,
        content_field: str | None = None,
        metadata_fields: Sequence[str] | None = None,
        after: int | None = None,
        follow: bool = False,
    ) -> None:
        """Initializes the reader for one Dataset of `run_id`."""
        super().__init__()
        self._foxhound = foxhound
        self.run_id = run_id
        self.dataset = dataset
        self.content_field = content_field
        self.metadata_fields = tuple(metadata_fields) if metadata_fields else None
        self.after = after
        self.follow = follow

    def _to_document(self, record: DatasetRecord[Any]) -> Document:
        content, metadata = record_content_and_metadata(
            self.run_id,
            self.dataset,
            record,
            self.content_field,
            self.metadata_fields,
        )
        doc_id = f"{self.run_id}:{self.dataset}:{record.number}"
        return Document(text=content, metadata=metadata, id_=doc_id)

    def lazy_load_data(
        self, *_args: object, **_load_kwargs: object
    ) -> Generator[Document, None, None]:
        """Lazily yields one LlamaIndex `Document` per committed Record."""
        yield from iter_dataset_documents_sync(
            self._foxhound,
            run_id=self.run_id,
            dataset=self.dataset,
            after=self.after,
            follow=self.follow,
            sync_error=(
                "FoxhoundReader.lazy_load_data requires a synchronous `Foxhound` "
                "client; use `alazy_load_data` with `AsyncFoxhound`"
            ),
            build_document=self._to_document,
        )

    def load_data(self, *_args: object, **_load_kwargs: object) -> list[Document]:
        """Loads all matching Records into a list of LlamaIndex `Document`s."""
        return list(self.lazy_load_data())

    async def aiter_data(self) -> AsyncIterator[Document]:
        """Asynchronously and lazily yields one LlamaIndex `Document` per Record."""
        async for doc in iter_dataset_documents_async(
            self._foxhound,
            run_id=self.run_id,
            dataset=self.dataset,
            after=self.after,
            follow=self.follow,
            sync_iter=self.lazy_load_data,
            build_document=self._to_document,
        ):
            yield doc

    async def alazy_load_data(
        self, *_args: object, **_load_kwargs: object
    ) -> Iterable[Document]:
        """Implements `BaseReader.alazy_load_data` without blocking the event loop."""
        return await self.aload_data()

    async def aload_data(
        self, *_args: object, **_load_kwargs: object
    ) -> list[Document]:
        """Asynchronously loads all matching Records into a list of Documents."""
        return [doc async for doc in self.aiter_data()]

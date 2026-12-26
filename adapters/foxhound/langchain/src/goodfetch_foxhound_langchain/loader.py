"""`FoxhoundDatasetLoader` for `goodfetch-foxhound-langchain` (ADRs 0070, 0095).

A lazy LangChain document loader (not a retriever) that reads a crawl's
Records through `open_crawl_run` without taking a writer lock.
"""

from __future__ import annotations

from typing import TYPE_CHECKING, Any

from langchain_core.document_loaders import BaseLoader
from langchain_core.documents import Document

from .generated._dataset_page import (
    DatasetClient as FoxhoundLoaderClient,
)
from .generated._dataset_page import (
    iter_dataset_documents_async,
    iter_dataset_documents_sync,
    record_content_and_metadata,
)

if TYPE_CHECKING:
    from collections.abc import AsyncIterator, Generator, Sequence

    from goodfetch_foxhound.crawl import DatasetRecord

__all__ = ["FoxhoundDatasetLoader", "FoxhoundLoaderClient"]


class FoxhoundDatasetLoader(BaseLoader):
    """Lazily loads committed Records from a Foxhound crawl's Dataset.

    Reads through `open_crawl_run` without taking a writer lock. Set
    `follow=False` (default) to yield what is committed now, or `follow=True`
    to yield Records committed while the Run is live until it ends.
    """

    def __init__(
        self,
        foxhound: FoxhoundLoaderClient,
        *,
        run_id: str,
        dataset: str,
        content_field: str | None = None,
        metadata_fields: Sequence[str] | None = None,
        after: int | None = None,
        follow: bool = False,
    ) -> None:
        """Initializes the loader for one Dataset of `run_id`."""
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
        return Document(page_content=content, metadata=metadata)

    def lazy_load(self) -> Generator[Document, None, None]:
        """Lazily yields one LangChain `Document` per committed Record."""
        yield from iter_dataset_documents_sync(
            self._foxhound,
            run_id=self.run_id,
            dataset=self.dataset,
            after=self.after,
            follow=self.follow,
            sync_error=(
                "FoxhoundDatasetLoader.lazy_load requires a synchronous `Foxhound` "
                "client; use `alazy_load` with `AsyncFoxhound`"
            ),
            build_document=self._to_document,
        )

    async def alazy_load(self) -> AsyncIterator[Document]:
        """Asynchronously and lazily yields one LangChain `Document` per Record."""
        async for doc in iter_dataset_documents_async(
            self._foxhound,
            run_id=self.run_id,
            dataset=self.dataset,
            after=self.after,
            follow=self.follow,
            sync_iter=self.lazy_load,
            build_document=self._to_document,
        ):
            yield doc

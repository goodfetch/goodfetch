"""`FoxhoundReader` for `goodfetch-foxhound-llamaindex` (ADRs 0070, 0095).

Lazily reads committed Records from a Foxhound crawl's Dataset through
`open_crawl_run` without taking a writer lock, subclassing LlamaIndex's
`BaseReader` and returning real `llama_index.core.schema.Document` instances.
"""

from __future__ import annotations

import inspect
import json
from datetime import datetime
from typing import TYPE_CHECKING, Any, Protocol, cast, runtime_checkable

import anyio.to_thread
from goodfetch_foxhound.crawl import Dataset
from llama_index.core.readers.base import BaseReader
from llama_index.core.schema import Document

if TYPE_CHECKING:
    from collections.abc import (
        AsyncIterator,
        Awaitable,
        Callable,
        Generator,
        Iterable,
        Mapping,
        Sequence,
    )

    from goodfetch_foxhound.crawl import DatasetRecord
    from goodfetch_foxhound.crawl_run_view import AsyncCrawlRunView, CrawlRunView
    from pydantic import JsonValue

__all__ = ["FoxhoundReader", "FoxhoundReaderClient"]


@runtime_checkable
class _SyncReaderClient(Protocol):
    def open_crawl_run(self, run_id: str) -> CrawlRunView: ...

    def call(
        self,
        operation: str,
        params: Mapping[str, JsonValue] | None = None,
    ) -> JsonValue: ...


@runtime_checkable
class _AsyncReaderClient(Protocol):
    async def open_crawl_run(self, run_id: str) -> AsyncCrawlRunView: ...

    async def call(
        self,
        operation: str,
        params: Mapping[str, JsonValue] | None = None,
    ) -> JsonValue: ...


FoxhoundReaderClient = _SyncReaderClient | _AsyncReaderClient


def _extract_content(value: object, content_field: str | None) -> str:
    if content_field is not None:
        if not isinstance(value, dict):
            return ""
        field_val = cast("dict[str, object]", value).get(content_field)
        if field_val is None:
            return ""
        return field_val if isinstance(field_val, str) else json.dumps(field_val)
    if isinstance(value, str):
        return value
    if isinstance(value, dict):
        mapping = cast("dict[str, object]", value)
        for default_key in ("markdown", "text"):
            candidate = mapping.get(default_key)
            if isinstance(candidate, str):
                return candidate
    return json.dumps(value)


def _format_committed_at(value: object) -> str:
    if isinstance(value, datetime):
        return value.isoformat()
    return str(value)


def _record_to_document(
    run_id: str,
    dataset_name: str,
    record: DatasetRecord[Any],
    content_field: str | None,
    metadata_fields: Sequence[str] | None,
) -> Document:
    metadata: dict[str, Any] = {}
    value: object = record.value
    content = _extract_content(value, content_field)
    if metadata_fields and isinstance(value, dict):
        mapping = cast("dict[str, object]", value)
        for key in metadata_fields:
            if key in mapping:
                metadata[key] = mapping[key]
    metadata.update(
        {
            "run_id": run_id,
            "dataset": dataset_name,
            "number": record.number,
            "url": record.url,
            "request_id": record.request_id,
            "committed_at": _format_committed_at(record.committed_at),
        }
    )
    doc_id = f"{run_id}:{dataset_name}:{record.number}"
    return Document(
        text=content,
        metadata=metadata,
        id_=doc_id,
    )


def _read_through_sync(
    foxhound: _SyncReaderClient, run_id: str, dataset: str
) -> int | None:
    if not hasattr(foxhound, "call"):
        return None
    page = foxhound.call(
        "dataset.page",
        {"run_id": run_id, "dataset": dataset, "columns": [], "limit": 1},
    )
    if isinstance(page, dict):
        through = page.get("through")
        if isinstance(through, int) and not isinstance(through, bool):
            return through
    return None


async def _read_through_async(
    foxhound: _AsyncReaderClient, run_id: str, dataset: str
) -> int | None:
    if not hasattr(foxhound, "call"):
        return None
    page = await foxhound.call(
        "dataset.page",
        {"run_id": run_id, "dataset": dataset, "columns": [], "limit": 1},
    )
    if isinstance(page, dict):
        through = page.get("through")
        if isinstance(through, int) and not isinstance(through, bool):
            return through
    return None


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

    def lazy_load_data(
        self, *_args: object, **_load_kwargs: object
    ) -> Generator[Document, None, None]:
        """Lazily yields one LlamaIndex `Document` per committed Record."""
        if inspect.iscoroutinefunction(self._foxhound.open_crawl_run):
            msg = (
                "FoxhoundReader.lazy_load_data requires a synchronous `Foxhound` "
                "client; use `alazy_load_data` with `AsyncFoxhound`"
            )
            raise TypeError(msg)
        client = cast("_SyncReaderClient", self._foxhound)
        through = (
            None
            if self.follow
            else _read_through_sync(client, self.run_id, self.dataset)
        )
        if through is not None and (
            through == 0 or (self.after is not None and self.after >= through)
        ):
            return

        with client.open_crawl_run(self.run_id) as view:
            stream = view.records(
                Dataset[Any](self.dataset), after=self.after, through=through
            )
            try:
                for record in stream:
                    if through is not None and record.number > through:
                        break
                    yield _record_to_document(
                        self.run_id,
                        self.dataset,
                        record,
                        self.content_field,
                        self.metadata_fields,
                    )
                    if through is not None and record.number >= through:
                        break
            finally:
                close_fn = getattr(stream, "close", None)
                if callable(close_fn):
                    close_fn()

    def load_data(self, *_args: object, **_load_kwargs: object) -> list[Document]:
        """Loads all matching Records into a list of LlamaIndex `Document`s."""
        return list(self.lazy_load_data())

    async def aiter_data(self) -> AsyncIterator[Document]:
        """Asynchronously and lazily yields one LlamaIndex `Document` per Record."""
        if not inspect.iscoroutinefunction(self._foxhound.open_crawl_run):
            gen = self.lazy_load_data()
            sentinel = object()
            try:
                while True:
                    item = await anyio.to_thread.run_sync(next, gen, sentinel)
                    if item is sentinel:
                        break
                    yield cast("Document", item)
            finally:
                await anyio.to_thread.run_sync(gen.close)
            return

        client = cast("_AsyncReaderClient", self._foxhound)
        through = (
            None
            if self.follow
            else await _read_through_async(client, self.run_id, self.dataset)
        )
        if through is not None and (
            through == 0 or (self.after is not None and self.after >= through)
        ):
            return

        async with await client.open_crawl_run(self.run_id) as view:
            stream = view.records(
                Dataset[Any](self.dataset), after=self.after, through=through
            )
            try:
                async for record in stream:
                    if through is not None and record.number > through:
                        break
                    yield _record_to_document(
                        self.run_id,
                        self.dataset,
                        record,
                        self.content_field,
                        self.metadata_fields,
                    )
                    if through is not None and record.number >= through:
                        break
            finally:
                aclose_fn = getattr(stream, "aclose", None)
                if callable(aclose_fn):
                    await cast("Callable[[], Awaitable[None]]", aclose_fn)()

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

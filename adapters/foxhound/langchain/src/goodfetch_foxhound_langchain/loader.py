"""`FoxhoundDatasetLoader` for `goodfetch-foxhound-langchain` (ADRs 0070, 0095).

A lazy LangChain document loader (not a retriever) that reads a crawl's
Records through `open_crawl_run` without taking a writer lock.
"""

from __future__ import annotations

import inspect
import json
from datetime import datetime
from typing import TYPE_CHECKING, Any, Protocol, cast, runtime_checkable

import anyio.to_thread
from goodfetch_foxhound.crawl import Dataset
from langchain_core.document_loaders import BaseLoader
from langchain_core.documents import Document

if TYPE_CHECKING:
    from collections.abc import (
        AsyncIterator,
        Awaitable,
        Callable,
        Generator,
        Mapping,
        Sequence,
    )

    from goodfetch_foxhound.crawl import DatasetRecord
    from goodfetch_foxhound.crawl_run_view import AsyncCrawlRunView, CrawlRunView
    from pydantic import JsonValue

__all__ = ["FoxhoundDatasetLoader"]


@runtime_checkable
class _SyncLoaderClient(Protocol):
    def open_crawl_run(self, run_id: str) -> CrawlRunView: ...

    def call(
        self,
        operation: str,
        params: Mapping[str, JsonValue] | None = None,
    ) -> JsonValue: ...


@runtime_checkable
class _AsyncLoaderClient(Protocol):
    async def open_crawl_run(self, run_id: str) -> AsyncCrawlRunView: ...

    async def call(
        self,
        operation: str,
        params: Mapping[str, JsonValue] | None = None,
    ) -> JsonValue: ...


FoxhoundLoaderClient = _SyncLoaderClient | _AsyncLoaderClient


def _extract_content(value: object, content_field: str | None) -> str:
    if content_field is not None:
        if not isinstance(value, dict):
            return ""
        field = cast("dict[str, object]", value).get(content_field)
        if field is None:
            return ""
        return field if isinstance(field, str) else json.dumps(field)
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
        for field in metadata_fields:
            if field in mapping:
                metadata[field] = mapping[field]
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
    return Document(
        page_content=content,
        metadata=metadata,
    )


def _read_through_sync(
    foxhound: _SyncLoaderClient, run_id: str, dataset: str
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
    foxhound: _AsyncLoaderClient, run_id: str, dataset: str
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

    def lazy_load(self) -> Generator[Document, None, None]:
        """Lazily yields one LangChain `Document` per committed Record."""
        if inspect.iscoroutinefunction(self._foxhound.open_crawl_run):
            msg = (
                "FoxhoundDatasetLoader.lazy_load requires a synchronous `Foxhound` "
                "client; use `alazy_load` with `AsyncFoxhound`"
            )
            raise TypeError(msg)
        client = cast("_SyncLoaderClient", self._foxhound)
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

    async def alazy_load(self) -> AsyncIterator[Document]:
        """Asynchronously and lazily yields one LangChain `Document` per Record."""
        if not inspect.iscoroutinefunction(self._foxhound.open_crawl_run):
            gen = self.lazy_load()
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

        client = cast("_AsyncLoaderClient", self._foxhound)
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
                    await cast("Callable[[], Awaitable[object]]", aclose_fn)()

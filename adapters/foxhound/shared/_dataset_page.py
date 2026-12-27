"""Bound a finite Dataset read without changing the live stream's behavior."""

from __future__ import annotations

import inspect
import json
from datetime import datetime
from typing import TYPE_CHECKING, Any, Protocol, TypeVar, cast, runtime_checkable

import anyio.to_thread
from goodfetch_foxhound.crawl import Dataset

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

_Reply = TypeVar("_Reply")
_DocT = TypeVar("_DocT")


@runtime_checkable
class SyncDatasetClient(Protocol):
    """Sync Foxhound client surface accepted by Dataset document loaders."""

    def open_crawl_run(self, run_id: str) -> CrawlRunView:
        """Opens a read-only view of a crawl Run."""
        ...

    def call(
        self,
        operation: str,
        params: Mapping[str, JsonValue] | None = None,
    ) -> JsonValue:
        """Sends one raw catalog call synchronously."""
        ...


@runtime_checkable
class AsyncDatasetClient(Protocol):
    """Async Foxhound client surface accepted by Dataset document loaders."""

    async def open_crawl_run(self, run_id: str) -> AsyncCrawlRunView:
        """Opens a read-only view of a crawl Run asynchronously."""
        ...

    async def call(
        self,
        operation: str,
        params: Mapping[str, JsonValue] | None = None,
    ) -> JsonValue:
        """Sends one raw catalog call asynchronously."""
        ...


DatasetClient = SyncDatasetClient | AsyncDatasetClient


def committed_page(
    call: Callable[[str, Mapping[str, JsonValue]], _Reply], run_id: str, dataset: str
) -> _Reply:
    """Request the committed ceiling once, preserving a sync or async caller."""
    return call(
        "dataset.page",
        {"run_id": run_id, "dataset": dataset, "columns": [], "limit": 1},
    )


def record_number(value: object) -> int | None:
    """Read an integer cursor without treating a JSON boolean as 0 or 1."""
    return value if isinstance(value, int) and not isinstance(value, bool) else None


def page_through(page: JsonValue) -> int | None:
    """Read the last committed Record number from a raw Dataset page."""
    return record_number(page.get("through")) if isinstance(page, dict) else None


def records_exhausted(after: int | None, through: int | None) -> bool:
    """An empty Dataset or a caught-up cursor needs no stream."""
    return through is not None and (
        through == 0 or (after is not None and after >= through)
    )


def extract_content(value: object, content_field: str | None) -> str:
    """Extracts document text from a Record value using `content_field` or defaults."""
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


def format_committed_at(value: object) -> str:
    """Formats a Record's `committed_at` timestamp as an ISO string."""
    if isinstance(value, datetime):
        return value.isoformat()
    return str(value)


def record_content_and_metadata(
    run_id: str,
    dataset_name: str,
    record: DatasetRecord[Any],
    content_field: str | None,
    metadata_fields: Sequence[str] | None,
) -> tuple[str, dict[str, Any]]:
    """Builds document text and provenance-protected metadata for one Record."""
    metadata: dict[str, Any] = {}
    value: object = record.value
    content = extract_content(value, content_field)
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
            "committed_at": format_committed_at(record.committed_at),
        }
    )
    return content, metadata


def iter_dataset_documents_sync(
    foxhound: DatasetClient,
    *,
    run_id: str,
    dataset: str,
    after: int | None,
    follow: bool,
    sync_error: str,
    build_document: Callable[[DatasetRecord[Any]], _DocT],
) -> Generator[_DocT, None, None]:
    """Lazily yields framework documents from a sync Foxhound client."""
    if inspect.iscoroutinefunction(foxhound.open_crawl_run):
        raise TypeError(sync_error)
    client = cast("SyncDatasetClient", foxhound)
    through = None
    if not follow and hasattr(client, "call"):
        through = page_through(committed_page(client.call, run_id, dataset))
    if records_exhausted(after, through):
        return

    with client.open_crawl_run(run_id) as view:
        stream = view.records(Dataset[Any](dataset), after=after, through=through)
        try:
            for record in stream:
                if through is not None and record.number > through:
                    break
                yield build_document(record)
                if through is not None and record.number >= through:
                    break
        finally:
            close_fn = getattr(stream, "close", None)
            if callable(close_fn):
                close_fn()


async def iter_dataset_documents_async(
    foxhound: DatasetClient,
    *,
    run_id: str,
    dataset: str,
    after: int | None,
    follow: bool,
    sync_iter: Callable[[], Generator[_DocT, None, None]],
    build_document: Callable[[DatasetRecord[Any]], _DocT],
) -> AsyncIterator[_DocT]:
    """Lazily yields framework documents asynchronously, offloading sync clients."""
    if not inspect.iscoroutinefunction(foxhound.open_crawl_run):
        gen = sync_iter()
        sentinel = object()
        try:
            while True:
                item = await anyio.to_thread.run_sync(next, gen, sentinel)
                if item is sentinel:
                    break
                yield cast("_DocT", item)
        finally:
            await anyio.to_thread.run_sync(gen.close)
        return

    client = cast("AsyncDatasetClient", foxhound)
    through = None
    if not follow and hasattr(client, "call"):
        through = page_through(await committed_page(client.call, run_id, dataset))
    if records_exhausted(after, through):
        return

    async with await client.open_crawl_run(run_id) as view:
        stream = view.records(Dataset[Any](dataset), after=after, through=through)
        try:
            async for record in stream:
                if through is not None and record.number > through:
                    break
                yield build_document(record)
                if through is not None and record.number >= through:
                    break
        finally:
            aclose_fn = getattr(stream, "aclose", None)
            if callable(aclose_fn):
                await cast("Callable[[], Awaitable[object]]", aclose_fn)()

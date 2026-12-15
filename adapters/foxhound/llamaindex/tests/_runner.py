"""Isolated LlamaIndex runner executed inside `adapters/foxhound/llamaindex/.venv`.

Keeps `llama-index-core` (whose transitive dependency `nltk` and non-SPDX
licenses sit outside the shipped workspace allowlist per ADR 0018) in its own
locked uv environment while exercising real `FoxhoundReader(BaseReader)` and
real `llama_index.core.schema.Document` against the Scripted engine and live
Foxhound Daemon.
"""

from __future__ import annotations

import contextlib
import json
import os
import sys
import threading
import traceback
from datetime import UTC, datetime
from functools import partial
from typing import TYPE_CHECKING, Any, Self, cast

import anyio
from goodfetch_foxhound import AsyncFoxhound
from goodfetch_foxhound.crawl import DatasetRecord
from goodfetch_foxhound.generated.models import RecordProvenance
from goodfetch_foxhound.testing import async_connect_over, connect_over
from goodfetch_foxhound_llamaindex import FoxhoundReader, FoxhoundReaderClient
from goodfetch_test_support import Finished, play_script
from llama_index.core.readers.base import BaseReader
from llama_index.core.schema import Document

if TYPE_CHECKING:
    from collections.abc import AsyncIterator, Iterator


def _cmd_unit_lazy_sync() -> dict[str, Any]:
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
    return {"ok": True}


async def _run_unit_lazy_async() -> None:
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


async def _run_unit_offload() -> None:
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
            wall: bool | None = None,
        ) -> Iterator[DatasetRecord[dict[str, object]]]:
            _ = (after, through, wall)
            observed_threads.append(threading.get_ident())
            yield DatasetRecord(
                number=1,
                value={"body": "offloaded", "url": "https://spoofed.invalid/"},
                request_id="req-offload",
                url="https://shop.test/real",
                committed_at=datetime(2026, 11, 29, 0, 0, 1, tzinfo=UTC),
                provenance=RecordProvenance(request_id="req-offload"),
            )

    class _SyncClientWithAsyncCall:
        async def call(self, _op: str, _params: object = None) -> object:
            return {}

        def open_crawl_run(self, _run_id: str) -> _SyncView:
            return _SyncView()

    class _AsyncView:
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
            wall: bool | None = None,
        ) -> AsyncIterator[DatasetRecord[dict[str, object]]]:
            _ = (after, through, wall)
            yield DatasetRecord(
                number=1,
                value={"body": "async-detected"},
                request_id="req-async",
                url="https://shop.test/async",
                committed_at=datetime(2026, 11, 29, 0, 0, 2, tzinfo=UTC),
                provenance=RecordProvenance(request_id="req-async"),
            )

    class _AsyncNoCallClient:
        async def open_crawl_run(self, _run_id: str) -> _AsyncView:
            return _AsyncView()

    sync_reader = FoxhoundReader(
        cast("FoxhoundReaderClient", _SyncClientWithAsyncCall()),
        run_id="r-sync",
        dataset="catalog",
        content_field="body",
        metadata_fields=["url"],
        follow=True,
    )
    sync_docs = [doc async for doc in sync_reader.aiter_data()]
    assert len(sync_docs) == 1
    assert isinstance(sync_docs[0], Document)
    assert sync_docs[0].text == "offloaded"
    assert sync_docs[0].metadata["url"] == "https://shop.test/real"
    assert observed_threads
    assert all(tid != loop_thread for tid in observed_threads)

    alazy_docs = list(await sync_reader.alazy_load_data())
    assert len(alazy_docs) == 1
    assert isinstance(alazy_docs[0], Document)

    async_reader = FoxhoundReader(
        cast("FoxhoundReaderClient", _AsyncNoCallClient()),
        run_id="r-async",
        dataset="catalog",
        content_field="body",
        follow=False,
    )
    async_docs = [doc async for doc in async_reader.aiter_data()]
    assert len(async_docs) == 1
    assert async_docs[0].text == "async-detected"


async def _cmd_j081_lazy_two(payload: dict[str, Any]) -> dict[str, Any]:
    run_id = str(payload["run_id"])
    foxhound = await AsyncFoxhound.connect(env=os.environ)
    lazy_numbers: list[int] = []
    try:
        lazy_reader = FoxhoundReader(
            foxhound,
            run_id=run_id,
            dataset="catalog",
            content_field="body",
            metadata_fields=["slug"],
            follow=False,
        )
        assert isinstance(lazy_reader, BaseReader)
        async for doc in lazy_reader.aiter_data():
            assert isinstance(doc, Document)
            lazy_numbers.append(int(doc.metadata["number"]))
            if len(lazy_numbers) == 2:
                break
    finally:
        await foxhound.close()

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
        async for doc in scripted_reader.aiter_data():
            assert isinstance(doc, Document)
            seen += 1
            if seen == 2:
                break
    finally:
        await scripted.close()
    assert played.done() == Finished()

    return {"ok": True, "lazy_numbers": lazy_numbers, "lazy_script_ok": True}


async def _cmd_j081_full_read(payload: dict[str, Any]) -> dict[str, Any]:
    run_id = str(payload["run_id"])
    foxhound = await AsyncFoxhound.connect(env=os.environ)
    try:
        full_reader = FoxhoundReader(
            foxhound,
            run_id=run_id,
            dataset="catalog",
            content_field="body",
            metadata_fields=["slug"],
            follow=False,
        )
        assert isinstance(full_reader, BaseReader)
        loaded = list(await full_reader.alazy_load_data())
        assert all(isinstance(d, Document) for d in loaded)
        docs = [
            {
                "id": d.id_,
                "text": d.text,
                "metadata": d.metadata,
            }
            for d in loaded
        ]
    finally:
        await foxhound.close()
    return {"ok": True, "docs": docs}


async def _cmd_j081_follow(payload: dict[str, Any]) -> dict[str, Any]:
    run_id = str(payload["run_id"])
    stop_at = int(payload["stop_at"])
    foxhound = await AsyncFoxhound.connect(env=os.environ)
    followed_numbers: list[int] = []
    try:
        follow_reader = FoxhoundReader(
            foxhound,
            run_id=run_id,
            dataset="catalog",
            content_field="body",
            metadata_fields=["slug"],
            follow=True,
        )
        async for doc in follow_reader.aiter_data():
            assert isinstance(doc, Document)
            num = int(doc.metadata["number"])
            followed_numbers.append(num)
            if num >= stop_at:
                break
    finally:
        await foxhound.close()
    return {"ok": True, "followed_numbers": followed_numbers}


def _unit_read(script: str, after: int | None, way: str) -> None:
    """Replay the same cursor scenarios as the LangChain loader."""
    played = play_script(f"sdk-python/crawl/loader-{script}.json")

    def reader(client: FoxhoundReaderClient) -> FoxhoundReader:
        return FoxhoundReader(
            client,
            run_id="read-run",
            dataset="catalog",
            after=after,
            follow=script == "follow",
        )

    async def read_async() -> list[Document]:
        async with async_connect_over(played.transport) as client:
            return await reader(client).aload_data()

    if script == "resume":
        with connect_over(played.transport) as sync_client:
            [document] = anyio.run(reader(sync_client).aload_data, backend=way)
        assert played.done() == Finished()
        assert document.text == "Item 3"
        assert document.metadata["number"] == 3
        assert document.metadata["committed_at"] == "2026-03-04T05:06:07.123000+00:00"
        return

    if way == "sync":
        with connect_over(played.transport) as sync_client:
            documents = reader(sync_client).load_data()
    else:
        documents = anyio.run(read_async, backend=way)

    assert played.done() == Finished()
    assert documents == []


def _cmd_unit_batch() -> dict[str, Any]:
    """Run the LlamaIndex unit cases in a single isolated Python process."""
    cases: list[tuple[str, Any]] = [
        ("unit-lazy-sync", _cmd_unit_lazy_sync),
        (
            "unit-lazy-async:asyncio",
            lambda: anyio.run(_run_unit_lazy_async, backend="asyncio"),
        ),
        (
            "unit-lazy-async:trio",
            lambda: anyio.run(_run_unit_lazy_async, backend="trio"),
        ),
        (
            "unit-offload:asyncio",
            lambda: anyio.run(_run_unit_offload, backend="asyncio"),
        ),
        (
            "unit-offload:trio",
            lambda: anyio.run(_run_unit_offload, backend="trio"),
        ),
    ]
    cases.extend(
        (f"unit-read-{case}:{way}", partial(_unit_read, script, after, way))
        for case, script, after in (
            ("empty", "empty", None),
            ("zero", "empty", 0),
            ("caught-up", "caught-up", 2),
            ("beyond", "caught-up", 3),
            ("follow", "follow", 2),
        )
        for way in ("sync", "asyncio", "trio")
    )
    cases.extend(
        (f"unit-resume:{way}", partial(_unit_read, "resume", 2, way))
        for way in ("asyncio", "trio")
    )
    results: dict[str, dict[str, Any]] = {}
    for key, fn in cases:
        try:
            fn()
            results[key] = {"ok": True}
        except Exception:
            results[key] = {"ok": False, "error": traceback.format_exc()}
    return {"ok": True, "results": results}


def main() -> None:
    """Dispatch one JSON command over stdin/stdout."""
    if len(sys.argv) < 2:
        raise SystemExit("usage: _runner.py <command>")
    cmd = sys.argv[1]
    raw_in = sys.stdin.read().strip()
    payload: dict[str, Any] = json.loads(raw_in) if raw_in else {}
    backend = str(payload.get("backend", "asyncio"))

    if cmd == "unit-batch":
        result = _cmd_unit_batch()
    elif cmd == "unit-lazy-sync":
        result = _cmd_unit_lazy_sync()
    elif cmd == "unit-lazy-async":
        anyio.run(_run_unit_lazy_async, backend=backend)
        result = {"ok": True}
    elif cmd == "unit-offload":
        anyio.run(_run_unit_offload, backend=backend)
        result = {"ok": True}
    elif cmd == "j081-lazy-two":
        result = anyio.run(_cmd_j081_lazy_two, payload, backend="asyncio")
    elif cmd == "j081-full-read":
        result = anyio.run(_cmd_j081_full_read, payload, backend="asyncio")
    elif cmd == "j081-follow":
        result = anyio.run(_cmd_j081_follow, payload, backend="asyncio")
    else:
        raise SystemExit(f"unknown command: {cmd}")
    sys.stdout.write(json.dumps(result) + "\n")


if __name__ == "__main__":
    main()

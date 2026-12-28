"""Expanded table grids, locate_text, suggest_related, errors, and cancel."""

from __future__ import annotations

import json
import math
from typing import TYPE_CHECKING, Generic, TypeVar, cast

import anyio
import anyio.lowlevel
import pytest
from anyio.abc import ByteStream
from goodfetch_collie_client.connection import ClientConnection
from goodfetch_collie_client.generated import models
from goodfetch_collie_client.generated.errors import (
    ERROR_CLASSES,
    PageError,
    ProgramError,
    SnapshotStaleError,
    SuggestionExampleInvalidError,
    TextPatternInvalidError,
)
from goodfetch_collie_client.generated.handles import Page, Session

if TYPE_CHECKING:
    from collections.abc import Mapping

    from goodfetch_collie_client.handle import HandleHost
    from pydantic import BaseModel

_Id = TypeVar("_Id")
_ChildId = TypeVar("_ChildId")


class _ScriptedPeer(ByteStream):
    """In-memory JSON-RPC peer recording frames written by the Python SDK."""

    def __init__(self) -> None:
        self.written: list[dict[str, object]] = []
        self._in_send, self._in_recv = anyio.create_memory_object_stream[
            dict[str, object]
        ](math.inf)
        self._out_send, self._out_recv = anyio.create_memory_object_stream[bytes](
            math.inf
        )

    async def receive(self, max_bytes: int = 65536) -> bytes:
        del max_bytes
        try:
            return await self._out_recv.receive()
        except anyio.ClosedResourceError:
            raise anyio.EndOfStream from None

    async def send(self, item: bytes) -> None:
        await anyio.lowlevel.checkpoint()
        for line in item.decode().splitlines():
            frame = cast("dict[str, object]", json.loads(line))
            self.written.append(frame)
            self._in_send.send_nowait(frame)

    async def next_frame(self) -> dict[str, object]:
        return await self._in_recv.receive()

    def reply(self, payload: Mapping[str, object]) -> None:
        encoded = (json.dumps(payload) + "\n").encode()
        self._out_send.send_nowait(encoded)

    async def send_eof(self) -> None:
        self._out_send.close()

    async def aclose(self) -> None:
        self._out_send.close()
        self._in_send.close()


_FORMATS_RESULT: dict[str, object] = {
    "url": "https://example.test/prices",
    "base_url": "https://example.test/prices",
    "tables": [
        {
            "caption": "European Prices",
            "header_rows": [["Country", "Price"]],
            "body_rows": [["France", "100 EUR"]],
            "table_index": 0,
            "grid": {
                "status": "expanded",
                "grid": {
                    "row_count": 2,
                    "col_count": 2,
                    "sections": [
                        {"kind": "head", "start_row": 0, "row_count": 1},
                        {"kind": "body", "start_row": 1, "row_count": 1},
                    ],
                    "cells": [
                        {
                            "id": 0,
                            "section": "head",
                            "section_row_index": 0,
                            "source_row_index": 0,
                            "source_cell_index": 0,
                            "kind": "header",
                            "text": "Country",
                            "colspan": 1,
                            "rowspan": 1,
                            "scope": "col",
                            "origin": {"row": 0, "col": 0},
                        }
                    ],
                    "rows": [
                        [
                            {
                                "kind": "occupied",
                                "cell_id": 0,
                                "is_origin": True,
                                "row_offset": 0,
                                "col_offset": 0,
                                "headers": [{"cell_id": 0, "text": "Country"}],
                                "column_headers": [{"cell_id": 0, "text": "Country"}],
                            },
                            {"kind": "hole"},
                        ]
                    ],
                    "anomalies": [{"kind": "hole", "row": 0, "col": 1}],
                },
            },
        },
        {
            "caption": "Huge",
            "header_rows": [],
            "body_rows": [],
            "table_index": 1,
            "grid": {
                "status": "refused",
                "refusal": {
                    "kind": "excessive_area",
                    "required_rows": 500,
                    "required_cols": 50,
                    "required_area": 25_000,
                    "max_rows": 64,
                    "max_cols": 16,
                    "max_area": 1024,
                },
            },
        },
    ],
}

_LOCATE_RESULT: dict[str, object] = {
    "revision": "rev-1",
    "matches": [
        {
            "element_index": 7,
            "tag": "span",
            "text": "$19.99",
            "matched_text": "$19.99",
            "selector": {
                "kind": "unique",
                "selector": "#catalog > article:nth-of-type(1) > span.price",
            },
        },
        {
            "element_index": 12,
            "tag": "span",
            "text": "$29.50",
            "matched_text": "$29.50",
            "selector": {
                "kind": "not_unique",
                "reason": "ambiguous_within_bounds",
                "smallest_match_count": 2,
                "candidates_tried": 4,
            },
        },
    ],
    "nodes_visited": 42,
    "truncation": {"kind": "max_matches", "limit": 2},
    "limits": {
        "max_nodes_visited": 20_000,
        "max_depth": 64,
        "max_matches": 5,
        "max_node_text_bytes": 16_384,
        "max_selector_depth": 8,
        "max_selector_candidates": 32,
        "allow_positional_selectors": False,
    },
}

_SUGGEST_RESULT: dict[str, object] = {
    "revision": "rev-1",
    "example": {
        "element_index": 7,
        "tag": "span",
        "text": "$19.99",
        "is_example": True,
    },
    "suggestions": [
        {
            "selector": "#catalog > article.card > span.price",
            "total_matched": 3,
            "members": [
                {
                    "element_index": 7,
                    "tag": "span",
                    "text": "$19.99",
                    "is_example": True,
                },
                {
                    "element_index": 11,
                    "tag": "span",
                    "text": "$29.50",
                    "is_example": False,
                },
            ],
            "members_truncated": True,
            "heterogeneous_parents": False,
            "container_signatures": ["article.card"],
        }
    ],
    "ambiguity": {
        "is_ambiguous": False,
        "distinct_group_count": 1,
    },
    "candidates_evaluated": 9,
    "omitted_unreproducible": 1,
    "limits": {
        "max_nodes_visited": 20_000,
        "max_suggestions": 3,
        "max_members_per_suggestion": 2,
        "max_candidates_evaluated": 64,
        "max_ancestor_depth": 8,
        "max_node_text_bytes": 16_384,
        "include_singleton": False,
    },
}


async def _open_page(peer: _ScriptedPeer) -> tuple[ClientConnection, object]:
    """Opens a ClientConnection, Run, Session, and AsyncPage over `_ScriptedPeer`."""
    conn: ClientConnection | None = None
    page: object | None = None

    async def server() -> None:
        hello = await peer.next_frame()
        assert hello["method"] == "hello"
        peer.reply(
            {
                "jsonrpc": "2.0",
                "id": hello["id"],
                "result": {
                    "protocol_version": "0.1",
                    "product": "collie",
                    "product_version": "0.0.0",
                    "engine_instance": "0123456789abcdef",
                },
            }
        )
        start = await peer.next_frame()
        assert start["method"] == "run.start"
        peer.reply(
            {
                "jsonrpc": "2.0",
                "id": start["id"],
                "result": {
                    "run_id": "run-4756",
                    "lifecycle": "running",
                    "started_as": "new",
                    "needs": "collie",
                },
            }
        )
        new_sess = await peer.next_frame()
        assert new_sess["method"] == "run.new_session"
        peer.reply(
            {
                "jsonrpc": "2.0",
                "id": new_sess["id"],
                "result": {"session_id": "sess-1"},
            }
        )
        new_page = await peer.next_frame()
        assert new_page["method"] == "session.new_page"
        peer.reply(
            {
                "jsonrpc": "2.0",
                "id": new_page["id"],
                "result": {"page_id": "page-1", "session_id": "sess-1"},
            }
        )

    async def client() -> None:
        nonlocal conn, page
        conn = await ClientConnection.open(
            peer, needs="collie", error_classes=ERROR_CLASSES
        )
        run = await conn.start()
        session = await run.new_session()
        page = await session.new_page()

    async with anyio.create_task_group() as group:
        group.start_soon(server)
        group.start_soon(client)
    assert conn is not None
    assert page is not None
    return conn, page


async def _close(peer: _ScriptedPeer, conn: ClientConnection) -> None:
    async def answer_abort() -> None:
        req = await peer.next_frame()
        peer.reply(
            {
                "jsonrpc": "2.0",
                "id": req["id"],
                "result": {
                    "run_id": "run-4756",
                    "lifecycle": "stopped",
                    "verdict": "verified",
                    "completeness": "complete",
                    "started_at": "2026-01-01T00:00:00Z",
                    "ended_at": "2026-01-01T00:00:00Z",
                    "usage": {
                        "model": {
                            "calls": 0,
                            "tokens": 0,
                            "input_tokens": 0,
                            "cache_read_tokens": 0,
                            "cache_write_tokens": 0,
                            "output_tokens": 0,
                            "reasoning_tokens": 0,
                            "price": None,
                        },
                        "browser_time": 0,
                        "proxy_bytes": 0,
                        "requests": 0,
                    },
                },
            }
        )

    async with anyio.create_task_group() as group:
        group.start_soon(answer_abort)
        group.start_soon(conn.close)


@pytest.mark.anyio
async def test_async_page_formats_locate_text_and_suggest_related_wire_roundtrip() -> (
    None
):
    """AsyncPage frames table grid options and selector queries and decodes models."""
    from goodfetch_collie_client.generated.handles import AsyncPage

    peer = _ScriptedPeer()
    conn, raw_page = await _open_page(peer)
    page = cast("AsyncPage", raw_page)

    formats_out: list[models.PageFormats] = []
    locate_out: list[models.LocateTextResult] = []
    suggest_out: list[models.SuggestRelatedResult] = []

    async def server() -> None:
        req1 = await peer.next_frame()
        assert req1["method"] == "page.formats"
        assert req1["params"] == {
            "page_id": "page-1",
            "formats": {
                "tables": {
                    "expand_grid": True,
                    "max_rows": 64,
                    "max_cols": 16,
                    "max_area": 1024,
                    "overflow_policy": "truncate",
                }
            },
        }
        peer.reply({"jsonrpc": "2.0", "id": req1["id"], "result": _FORMATS_RESULT})

        req2 = await peer.next_frame()
        assert req2["method"] == "page.locate_text"
        assert req2["params"] == {
            "page_id": "page-1",
            "query": {"kind": "regex", "pattern": r"\$[0-9]+\.[0-9]{2}"},
            "scope": "#catalog",
            "expected_revision": "rev-1",
            "max_matches": 5,
            "allow_positional_selectors": False,
        }
        peer.reply({"jsonrpc": "2.0", "id": req2["id"], "result": _LOCATE_RESULT})

        req3 = await peer.next_frame()
        assert req3["method"] == "page.suggest_related"
        assert req3["params"] == {
            "page_id": "page-1",
            "example": {
                "revision": "rev-1",
                "locator": {
                    "kind": "selector",
                    "selector": "#catalog > article:nth-of-type(1) > span.price",
                },
            },
            "subtree_scope": "#catalog",
            "max_suggestions": 3,
            "max_members_per_suggestion": 2,
            "include_singleton": False,
        }
        peer.reply({"jsonrpc": "2.0", "id": req3["id"], "result": _SUGGEST_RESULT})

    async def client() -> None:
        formats_out.append(
            await page.formats(
                models.FormatsRequest(
                    tables=models.TablesFormat(
                        models.TablesOptions(
                            expand_grid=True,
                            max_rows=64,
                            max_cols=16,
                            max_area=1024,
                            overflow_policy=models.GridOverflowPolicy.truncate,
                        )
                    )
                )
            )
        )
        locate_out.append(
            await page.locate_text(
                models.TextQuery(
                    models.TextQuery2(kind="regex", pattern=r"\$[0-9]+\.[0-9]{2}")
                ),
                scope="#catalog",
                expected_revision="rev-1",
                max_matches=5,
                allow_positional_selectors=False,
            )
        )
        suggest_out.append(
            await page.suggest_related(
                models.ExampleTarget(
                    revision="rev-1",
                    locator=models.ExampleLocator(
                        models.ExampleLocator1(
                            kind="selector",
                            selector="#catalog > article:nth-of-type(1) > span.price",
                        )
                    ),
                ),
                subtree_scope="#catalog",
                max_suggestions=3,
                max_members_per_suggestion=2,
                include_singleton=False,
            )
        )

    try:
        async with anyio.create_task_group() as group:
            group.start_soon(server)
            group.start_soon(client)
    finally:
        await _close(peer, conn)

    tables = formats_out[0].tables
    assert tables is not None
    assert len(tables) == 2
    assert tables[0].grid is not None
    assert isinstance(tables[0].grid.root, models.TableGridOutcome1)
    assert tables[0].grid.root.grid.row_count == 2
    assert tables[1].grid is not None
    assert isinstance(tables[1].grid.root, models.TableGridOutcome2)
    assert isinstance(tables[1].grid.root.refusal.root, models.TableGridRefusal1)
    assert tables[1].grid.root.refusal.root.required_area == 25_000

    located = locate_out[0]
    assert located.revision == "rev-1"
    assert len(located.matches) == 2
    assert isinstance(located.matches[0], models.TextLocationMatch)
    assert isinstance(located.matches[0].selector.root, models.MatchSelector1)
    assert isinstance(located.matches[1].selector.root, models.MatchSelector2)
    assert (
        located.matches[1].selector.root.reason
        == models.UniqueSelectorFailureReason.ambiguous_within_bounds
    )

    suggested = suggest_out[0]
    assert suggested.example.is_example is True
    assert suggested.suggestions[0].total_matched == 3
    assert suggested.suggestions[0].members_truncated is True
    assert suggested.omitted_unreproducible == 1


@pytest.mark.anyio
async def test_async_page_maps_selector_errors_and_cancellation() -> None:
    """Typed selector errors decode with engine fields; CancelScope emits $/cancel."""
    from goodfetch_collie_client.generated.handles import AsyncPage

    peer = _ScriptedPeer()
    conn, raw_page = await _open_page(peer)
    page = cast("AsyncPage", raw_page)

    cancel_frames: list[dict[str, object]] = []
    locate_seen = anyio.Event()
    suggest_seen = anyio.Event()

    async def server() -> None:
        # 1. snapshot_stale
        req1 = await peer.next_frame()
        peer.reply(
            {
                "jsonrpc": "2.0",
                "id": req1["id"],
                "error": {
                    "code": -32003,
                    "message": "snapshot revision changed",
                    "data": {
                        "code": "snapshot_stale",
                        "retryable": True,
                        "operation": "page.locate_text",
                        "expected": "rev-old",
                        "actual": "rev-new",
                        "fix": "Re-run page.locate_text.",
                    },
                },
            }
        )
        # 2. text_pattern_invalid
        req2 = await peer.next_frame()
        peer.reply(
            {
                "jsonrpc": "2.0",
                "id": req2["id"],
                "error": {
                    "code": -32001,
                    "message": "invalid regex",
                    "data": {
                        "code": "text_pattern_invalid",
                        "retryable": False,
                        "operation": "page.locate_text",
                        "pattern": "[unterminated",
                        "reason": "unclosed character class",
                        "fix": "Supply a valid regex.",
                    },
                },
            }
        )
        # 3. suggestion_example_invalid
        req3 = await peer.next_frame()
        peer.reply(
            {
                "jsonrpc": "2.0",
                "id": req3["id"],
                "error": {
                    "code": -32003,
                    "message": "ambiguous example",
                    "data": {
                        "code": "suggestion_example_invalid",
                        "retryable": False,
                        "operation": "page.suggest_related",
                        "reason": "ambiguous_example",
                        "selector": "span.price",
                        "scope": "#catalog",
                        "match_count": 4,
                        "fix": "Pin a unique example.",
                    },
                },
            }
        )
        # 4. Cancelled page.locate_text
        req4 = await peer.next_frame()
        assert req4["method"] == "page.locate_text"
        locate_seen.set()
        cancel4 = await peer.next_frame()
        assert cancel4 == {
            "jsonrpc": "2.0",
            "method": "$/cancel",
            "params": {"id": req4["id"]},
        }
        cancel_frames.append(cancel4)

        # 5. Cancelled page.suggest_related
        req5 = await peer.next_frame()
        assert req5["method"] == "page.suggest_related"
        suggest_seen.set()
        cancel5 = await peer.next_frame()
        assert cancel5 == {
            "jsonrpc": "2.0",
            "method": "$/cancel",
            "params": {"id": req5["id"]},
        }
        cancel_frames.append(cancel5)

    async def client() -> None:
        with pytest.raises(SnapshotStaleError) as stale_exc:
            await page.locate_text(
                models.TextQuery(models.TextQuery1(kind="literal", needle="Alpha")),
                expected_revision="rev-old",
            )
        stale = stale_exc.value
        assert isinstance(stale, PageError)
        assert stale.retryable is True
        assert stale.fix == "Re-run page.locate_text."
        assert stale.typed_details is not None
        assert (stale.typed_details.expected, stale.typed_details.actual) == (
            "rev-old",
            "rev-new",
        )

        with pytest.raises(TextPatternInvalidError) as pat_exc:
            await page.locate_text(
                models.TextQuery(
                    models.TextQuery2(kind="regex", pattern="[unterminated")
                )
            )
        pat = pat_exc.value
        assert isinstance(pat, ProgramError)
        assert pat.retryable is False
        assert pat.typed_details is not None
        assert (pat.typed_details.pattern, pat.typed_details.reason) == (
            "[unterminated",
            "unclosed character class",
        )

        with pytest.raises(SuggestionExampleInvalidError) as ex_exc:
            await page.suggest_related(
                models.ExampleTarget(
                    revision="rev-new",
                    locator=models.ExampleLocator(
                        models.ExampleLocator1(kind="selector", selector="span.price")
                    ),
                ),
                subtree_scope="#catalog",
            )
        ex = ex_exc.value
        assert isinstance(ex, PageError)
        assert ex.retryable is False
        assert ex.typed_details is not None
        assert (
            ex.typed_details.reason,
            ex.typed_details.selector,
            ex.typed_details.scope,
            ex.typed_details.match_count,
        ) == (
            models.SuggestionExampleInvalidReason.ambiguous_example,
            "span.price",
            "#catalog",
            4,
        )

        with anyio.CancelScope() as scope:

            async def cancel_locate() -> None:
                await locate_seen.wait()
                scope.cancel()

            async with anyio.create_task_group() as inner:
                inner.start_soon(cancel_locate)
                await page.locate_text(
                    models.TextQuery(models.TextQuery1(kind="literal", needle="Alpha"))
                )

        with anyio.CancelScope() as scope2:

            async def cancel_suggest() -> None:
                await suggest_seen.wait()
                scope2.cancel()

            async with anyio.create_task_group() as inner2:
                inner2.start_soon(cancel_suggest)
                await page.suggest_related(
                    models.ExampleTarget(
                        revision="rev-1",
                        locator=models.ExampleLocator(
                            models.ExampleLocator2(kind="element", element_index=7)
                        ),
                    )
                )

    try:
        async with anyio.create_task_group() as group:
            group.start_soon(server)
            group.start_soon(client)
    finally:
        await _close(peer, conn)

    assert len(cancel_frames) == 2


class _FakeSyncHost(Generic[_Id]):
    def __init__(self, value_id: _Id, calls: list[tuple[str, BaseModel]]) -> None:
        self.id = value_id
        self._calls = calls

    def child(self, child_id: _ChildId) -> _FakeSyncHost[_ChildId]:
        return _FakeSyncHost(child_id, self._calls)

    def call(
        self, operation: str, params: BaseModel, *, timeout_setting: str | None = None
    ) -> object:
        del timeout_setting
        self._calls.append((operation, params))
        if operation == "page.formats":
            return _FORMATS_RESULT
        if operation == "page.locate_text":
            return _LOCATE_RESULT
        if operation == "page.suggest_related":
            return _SUGGEST_RESULT
        raise AssertionError(f"unexpected operation: {operation}")


def test_sync_page_formats_locate_text_and_suggest_related_parity() -> None:
    """Sync `Page` twin frames identical params and decodes the same models."""
    calls: list[tuple[str, BaseModel]] = []
    session = Session(
        cast(
            "HandleHost[models.SessionId]",
            _FakeSyncHost(models.SessionId("sess-1"), calls),
        )
    )
    page = Page(
        cast(
            "HandleHost[models.PageId]",
            _FakeSyncHost(models.PageId("page-1"), calls),
        ),
        session,
    )

    formats = page.formats(
        models.FormatsRequest(
            tables=models.TablesFormat(models.TablesOptions(expand_grid=True))
        )
    )
    located = page.locate_text(
        models.TextQuery(models.TextQuery1(kind="literal", needle="$19.99")),
        scope="#catalog",
    )
    suggested = page.suggest_related(
        models.ExampleTarget(
            revision="rev-1",
            locator=models.ExampleLocator(
                models.ExampleLocator2(kind="element", element_index=7)
            ),
        ),
        subtree_scope="#catalog",
    )

    assert [op for op, _ in calls] == [
        "page.formats",
        "page.locate_text",
        "page.suggest_related",
    ]
    assert formats.tables is not None
    assert located.revision == "rev-1"
    assert suggested.suggestions[0].selector == "#catalog > article.card > span.price"

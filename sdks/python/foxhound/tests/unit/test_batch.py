"""Indexed batch execution (`batch.*`, spec #4753, #4819, #4820) unit tests."""

from __future__ import annotations

import json
from datetime import timedelta
from typing import TYPE_CHECKING

import anyio
import pytest
from anyio.abc import ByteStream
from goodfetch_collie_client.generated.errors import ClosedError, SettingInvalidError
from goodfetch_foxhound import (
    BatchAppended,
    BatchDeliveriesPage,
    BatchInput,
    BatchRetried,
    BatchSnapshotPage,
)
from goodfetch_foxhound.generated.errors import CursorInvalidError
from goodfetch_foxhound.testing import async_connect_over, connect_over

if TYPE_CHECKING:
    from collections.abc import Callable


class _BatchFakeEngine(ByteStream):
    """In-memory fake engine answering `hello`, `batch.*`, `run.abort`, and `bye`."""

    def __init__(
        self,
        handler: Callable[[str, dict[str, object]], dict[str, object]],
    ) -> None:
        self._handler = handler
        self._tx, self._rx = anyio.create_memory_object_stream[bytes](64)
        self._pending = bytearray()
        self.calls: list[tuple[str, dict[str, object]]] = []

    async def _reply(self, payload: dict[str, object]) -> None:
        await self._tx.send((json.dumps(payload) + "\n").encode("utf-8"))

    async def receive(self, max_bytes: int = 65536) -> bytes:
        del max_bytes
        return await self._rx.receive()

    async def send(self, item: bytes) -> None:
        self._pending.extend(item)
        while b"\n" in self._pending:
            newline = self._pending.index(b"\n")
            line = bytes(self._pending[:newline])
            del self._pending[: newline + 1]
            if not line.strip():
                continue
            frame = json.loads(line.decode("utf-8"))
            method = str(frame.get("method", ""))
            req_id = frame.get("id")
            if method == "hello":
                await self._reply(
                    {
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": {
                            "protocol_version": "0.1",
                            "product": "foxhound",
                            "product_version": "0.0.0",
                            "engine_instance": "01J0000000000000000000002",
                            "resolved_settings": [],
                        },
                    }
                )
            elif method == "bye":
                await self._reply({"jsonrpc": "2.0", "id": req_id, "result": {}})
                await self._tx.aclose()
            elif method == "run.abort":
                await self._reply(
                    {
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": {
                            "run_id": "batch-py-1",
                            "lifecycle": "stopped",
                            "verdict": "stopped",
                        },
                    }
                )
            else:
                params = frame.get("params", {})
                self.calls.append((method, params))
                reply = self._handler(method, params)
                await self._reply({"jsonrpc": "2.0", "id": req_id, **reply})

    async def send_eof(self) -> None:
        await self._tx.aclose()

    async def aclose(self) -> None:
        await self._tx.aclose()
        await self._rx.aclose()


def _batch_handler(method: str, params: dict[str, object]) -> dict[str, object]:
    if method == "batch.start":
        return {
            "result": {
                "run_id": "batch-py-1",
                "run_epoch": 1,
                "accepted_positions": 2,
                "initial_upper_bound": 1,
                "positions": [
                    {
                        "position": 0,
                        "input_url": "https://example.test/a",
                        "correlation": {
                            "kind": "admitted",
                            "crawl_request_id": "req-a",
                        },
                    },
                    {
                        "position": 1,
                        "input_url": "https://example.test/a",
                        "correlation": {
                            "kind": "duplicate_of",
                            "original_crawl_request_id": "req-a",
                            "original_position": 0,
                            "proof": {"matched_identity": "GET https://example.test/a"},
                        },
                    },
                ],
            }
        }
    if method == "batch.append":
        return {
            "result": {
                "run_id": "batch-py-1",
                "first_position": 2,
                "accepted_positions": 1,
                "positions": [
                    {
                        "position": 2,
                        "input_url": "bad-url",
                        "correlation": {
                            "kind": "invalid_input",
                            "reason": "relative URL",
                        },
                    }
                ],
            }
        }
    if method == "batch.deliver":
        return {
            "result": {
                "run_id": "batch-py-1",
                "items": [
                    {
                        "delivery_seq": 1,
                        "cursor": "cur-1",
                        "position": 0,
                        "input_url": "https://example.test/a",
                        "kind": "outcome",
                        "correlation": {
                            "kind": "admitted",
                            "crawl_request_id": "req-a",
                        },
                        "record_refs": [{"dataset": "pages", "sequence": 1}],
                    }
                ],
                "next": "cur-1",
                "ended": False,
            }
        }
    if method == "batch.snapshot":
        if "after_position" not in params:
            return {
                "result": {
                    "run_id": "batch-py-1",
                    "through_delivery": 2,
                    "through_digest": "cafebabe",
                    "total_positions": 3,
                    "entries": [
                        {
                            "position": 0,
                            "input_url": "https://example.test/a",
                            "correlation": {
                                "kind": "admitted",
                                "crawl_request_id": "req-a",
                            },
                            "delivery_seq": 1,
                            "kind": "outcome",
                            "record_refs": [{"dataset": "pages", "sequence": 1}],
                        }
                    ],
                    "next_after_position": 0,
                    "complete": False,
                }
            }
        return {
            "result": {
                "run_id": "batch-py-1",
                "through_delivery": 2,
                "through_digest": "cafebabe",
                "total_positions": 3,
                "entries": [
                    {
                        "position": 1,
                        "input_url": "https://example.test/a",
                        "correlation": {
                            "kind": "duplicate_of",
                            "original_crawl_request_id": "req-a",
                            "original_position": 0,
                            "proof": {"matched_identity": "GET https://example.test/a"},
                        },
                        "delivery_seq": 2,
                        "kind": "outcome",
                    }
                ],
                "complete": True,
            }
        }
    if method == "batch.retry":
        return {
            "result": {
                "run_id": "batch-py-1",
                "retried_requests": 1,
                "retried_positions": [0],
            }
        }
    return {"error": {"code": -32601, "message": f"unexpected {method}"}}


def test_async_batch_lifecycle_and_pinned_snapshot() -> None:
    """Frames start_batch, append, deliveries, pinned snapshot, and retry."""

    async def run() -> None:
        engine = _BatchFakeEngine(_batch_handler)
        async with async_connect_over(engine) as foxhound:
            async with await foxhound.start_batch(
                [BatchInput(url="https://example.test/a"), "https://example.test/a"],
                run_id="batch-py-1",
                timeout=timedelta(seconds=5),
                detached=True,
            ) as batch:
                assert batch.id == "batch-py-1"
                assert batch.run_epoch == 1
                assert batch.accepted_positions == 2
                assert batch.initial_upper_bound == 1
                assert len(batch.positions) == 2

                appended = await batch.append(["bad-url"])
                assert isinstance(appended, BatchAppended)
                assert appended.first_position.root == 2
                assert appended.accepted_positions == 1

                page = await batch.deliveries(
                    after="cur-0", limit=10, max_bytes=4096, wait=True
                )
                assert isinstance(page, BatchDeliveriesPage)
                assert len(page.items) == 1
                assert page.next is not None
                assert page.next.root == "cur-1"

                snap1 = await batch.snapshot(limit=1)
                assert isinstance(snap1, BatchSnapshotPage)
                assert snap1.through_delivery == 2
                assert snap1.through_digest == "cafebabe"
                assert snap1.next_after_position is not None

                snap2 = await batch.snapshot(
                    continue_from=snap1, limit=1, max_bytes=2048
                )
                assert snap2.complete is True
                assert snap2.entries[0].position.root == 1

                retried = await batch.retry(positions=[0], blocked=True)
                assert isinstance(retried, BatchRetried)
                assert retried.retried_requests == 1
                assert [p.root for p in retried.retried_positions] == [0]

            assert [m for m, _ in engine.calls] == [
                "batch.start",
                "batch.append",
                "batch.deliver",
                "batch.snapshot",
                "batch.snapshot",
                "batch.retry",
            ]
            assert engine.calls[0][1]["timeout"] == 5000
            assert engine.calls[0][1]["detached"] is True
            assert engine.calls[2][1]["after"] == "cur-0"
            assert engine.calls[2][1]["wait"] is True
            assert engine.calls[4][1]["through_delivery"] == 2
            assert engine.calls[4][1]["through_digest"] == "cafebabe"
            assert engine.calls[4][1]["through_positions"] == 3
            assert engine.calls[4][1]["after_position"] == 0
            assert engine.calls[5][1]["positions"] == [0]
            assert engine.calls[5][1]["blocked"] is True

    anyio.run(run)


def test_sync_batch_view_cursor_invalid_and_zero_timeout() -> None:
    """Opens a read-only sync BatchView, maps cursor_invalid, refuses zero timeout."""

    def handler(method: str, _params: dict[str, object]) -> dict[str, object]:
        if method == "batch.deliver":
            return {
                "error": {
                    "code": -32000,
                    "message": "cursor digest mismatch",
                    "data": {
                        "code": "cursor_invalid",
                        "group": "program",
                        "retryable": False,
                        "details": {
                            "run_id": "batch-view-py",
                            "reason": "digest_mismatch",
                        },
                    },
                }
            }
        return {
            "result": {
                "run_id": "batch-view-py",
                "through_delivery": 0,
                "total_positions": 0,
                "entries": [],
                "complete": True,
            }
        }

    engine = _BatchFakeEngine(handler)
    with connect_over(engine) as foxhound:
        view = foxhound.open_batch("batch-view-py")
        assert len(engine.calls) == 0
        assert view.id == "batch-view-py"

        with pytest.raises(CursorInvalidError):
            view.deliveries(after="stale-cursor")

        snap = view.snapshot()
        assert snap.complete is True

        view.close()
        with pytest.raises(ClosedError):
            view.snapshot()

        with pytest.raises(SettingInvalidError):
            foxhound.start_batch(["https://example.test/"], timeout=timedelta(0))

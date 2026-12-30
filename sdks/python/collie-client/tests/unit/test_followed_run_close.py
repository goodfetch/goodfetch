"""Followed streams (`session.control`) receive `last=True` across `run.close()`."""

from __future__ import annotations

from typing import TYPE_CHECKING, cast

import pytest
from goodfetch_collie_client.generated.models import (
    Lifecycle,
    Product,
    RunId,
    RunStarted,
    StartedAs,
)
from goodfetch_collie_client.run import AsyncRun, RunHost

if TYPE_CHECKING:
    from collections.abc import Mapping

    from pydantic import BaseModel


class _FakeRunHost:
    """Minimal RunHost for `run.new_session`, `run.abort`, and `session.control`."""

    def __init__(self) -> None:
        self.control_calls: list[int | None] = []

    async def call(
        self,
        operation: str,
        params: BaseModel,
        *,
        timeout_setting: str | None = None,
    ) -> object:
        del timeout_setting
        dumped = params.model_dump(mode="json")
        if operation == "run.new_session":
            return {"session_id": "s-b3-py"}
        if operation == "run.abort":
            return {
                "run_id": dumped["run_id"],
                "kind": "collie",
                "lifecycle": "stopped",
                "verdict": "verified",
                "completeness": "complete",
                "started_at": "2026-10-22T06:00:00Z",
                "ended_at": "2026-10-22T06:00:01Z",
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
            }
        if operation == "session.control":
            after = dumped.get("after")
            assert after is None or isinstance(after, int)
            self.control_calls.append(after)
            if after is None:
                return {
                    "session_id": dumped["session_id"],
                    "position": 1,
                    "acting": "waiting",
                    "stopping": 0,
                    "pauses": 0,
                    "watchers": [],
                    "last": False,
                }
            return {
                "session_id": dumped["session_id"],
                "position": 2,
                "acting": "waiting",
                "stopping": 0,
                "pauses": 0,
                "watchers": [],
                "last": True,
            }
        raise AssertionError(f"unexpected operation: {operation}")

    async def raw(self, operation: str, params: Mapping[str, object]) -> object:
        raise AssertionError(f"unexpected raw: {operation} {params}")

    def ensure_owner(self, operation: str | None = None) -> None:
        del operation

    def reachable(self) -> bool:
        return True

    def forget(self, run: object) -> None:
        del run


@pytest.mark.anyio
async def test_followed_stream_receives_terminal_last_true_after_run_closes() -> None:
    """An already-open follower keeps polling `after` across local `run.close()`."""
    conn = _FakeRunHost()
    started = RunStarted(
        run_id=RunId("run-b3-py"),
        lifecycle=Lifecycle.running,
        needs=Product.collie,
        started_as=StartedAs.new,
    )
    run = AsyncRun(cast("RunHost", conn), started)
    session = await run.new_session()
    seq = session.control()

    first = await anext(seq)
    assert first.position == 1
    assert first.last is False

    # Close the Run locally between polls (`run.close()` marks Run closed).
    await run.close()

    terminal = await anext(seq)
    assert terminal.position == 2
    assert terminal.last is True

    with pytest.raises(StopAsyncIteration):
        await anext(seq)

    assert conn.control_calls == [None, 1]

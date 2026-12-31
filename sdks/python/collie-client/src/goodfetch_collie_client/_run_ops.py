"""Shared internal Run operation helpers for `AsyncRun` and `AsyncRunView`.

Deduplicates `save_recording` and `progress` wire-parameter construction and
response decoding without changing any public signatures or AST-visible
docstrings.
"""

from __future__ import annotations

import os
from typing import TYPE_CHECKING, TypeVar

from goodfetch_collie_client._file_saving import save_file
from goodfetch_collie_client._followed import PagedReading
from goodfetch_collie_client.caller import result_of
from goodfetch_collie_client.listeners import spawner
from goodfetch_collie_client.sequence import AsyncSequence

if TYPE_CHECKING:
    from collections.abc import Awaitable, Callable

    from pydantic import BaseModel

    from goodfetch_collie_client.connection import ClientConnection
    from goodfetch_collie_client.generated.models import (
        RecordingSaved,
        RunId,
        RunProgress,
    )

_Progress = TypeVar("_Progress", bound="RunProgress")


async def save_run_recording(
    connection: ClientConnection,
    run_id: str,
    path: str | os.PathLike[str],
) -> RecordingSaved:
    """Saves `run_id`'s recorded Response recording to `path`."""
    from goodfetch_collie_client.generated.models import RecordingSaved

    target = os.fspath(path)
    raw = await save_file(
        connection,
        "recording.save_as",
        {"run_id": run_id, "filename": os.path.basename(target)},
        target,
        call="save_recording",
    )
    return result_of(RecordingSaved, raw)


def open_run_progress(
    call: Callable[[str, BaseModel], Awaitable[object]],
    run_id: RunId,
    model: type[_Progress],
) -> AsyncSequence[_Progress]:
    """Starts a followed `run.progress` sequence decoded into `model`."""

    async def read(after: int | None) -> _Progress:
        from goodfetch_collie_client.generated.models import RunProgressParams

        params = RunProgressParams(run_id=run_id)
        if after is not None:
            params.after = after
        return result_of(model, await call("run.progress", params))

    reading = PagedReading(
        read,
        items=lambda value: (value,),
        position=lambda value: value.position,
        last=lambda value: value.last,
        credits=1,
        regrant=1,
    )
    spawner()(reading.run)
    return AsyncSequence(reading)

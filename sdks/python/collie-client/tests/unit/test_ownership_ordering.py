"""Ownership checks win over closed-state, save-path and recording-prep errors.

An async `ClientConnection` or `AsyncRun` belongs to the event loop and OS
process that opened it (ADRs 0078 and 0081). Calling `save_recording`,
`start_recipe` or `start_catalog_run` from another event loop or a forked child
must fail with `EventLoopMismatchError` or `ConnectionForkedError` before
checking run closure, save-path validity or reading a replay recording file.
"""

from __future__ import annotations

import os
from typing import TYPE_CHECKING

import anyio
import anyio.to_thread
import pytest
from goodfetch_collie_client.connection import ClientConnection
from goodfetch_collie_client.generated.errors import (
    ERROR_CLASSES,
    EventLoopMismatchError,
)
from goodfetch_collie_client.generated.models import Product, Recording, RecordingMode
from goodfetch_collie_client.handlerless import PlanReplayTarget
from goodfetch_test_support import play_script, run_in_forked_child
from goodfetch_test_support.ways import ASYNC_BACKENDS

if TYPE_CHECKING:
    from collections.abc import Awaitable, Callable
    from pathlib import Path

pytestmark = pytest.mark.anyio


def _from_another_loop(backend: str, call: Callable[[], Awaitable[object]]) -> object:
    """Runs `call` in a fresh `backend` event loop on its own thread."""

    async def awaited() -> object:
        with anyio.fail_after(15.0):
            return await call()

    return anyio.run(awaited, backend=backend)


async def _assert_loop_mismatch(
    call: Callable[[], Awaitable[object]],
    expected_operation: str,
) -> None:
    """Asserts `call` raises `EventLoopMismatchError` from every other loop."""
    for backend in ASYNC_BACKENDS:
        with pytest.raises(EventLoopMismatchError) as raised:
            await anyio.to_thread.run_sync(_from_another_loop, backend, call)
        err = raised.value
        assert (err.code, err.group, err.retryable, err.operation) == (
            "event_loop_mismatch",
            "program",
            False,
            expected_operation,
        )


async def test_save_recording_checks_owner_before_closed_and_path_validation() -> None:
    """Ownership wins over `ClosedError` and invalid path on `save_recording`."""
    played = play_script("sdk-python/run/started-and-finished.json")
    connection = await ClientConnection.open(
        played.transport,
        needs=Product.collie,
        error_classes=ERROR_CLASSES,
    )
    try:
        run = await connection.start()
        # Open run + invalid save path (empty string): ownership must win over
        # `PathNotWritableError`.
        await _assert_loop_mismatch(
            lambda: run.save_recording(""),
            "recording.save_as",
        )

        # Finish and close the run: ownership must win over `ClosedError`.
        await run.finish()
        await run.close()
        await _assert_loop_mismatch(
            lambda: run.save_recording(""),
            "recording.save_as",
        )
    finally:
        await connection.close()


async def test_start_recipe_and_catalog_run_check_owner_before_recording_prep(
    tmp_path: Path,
) -> None:
    """Ownership wins over missing replay recording in `_prepare_recording`."""
    played = play_script("sdk-python/run/started-and-finished.json")
    connection = await ClientConnection.open(
        played.transport,
        needs=Product.collie,
        error_classes=ERROR_CLASSES,
    )
    missing = Recording(
        mode=RecordingMode.replay,
        path=str(tmp_path / "does-not-exist.warc"),
    )
    target = PlanReplayTarget(plan="plan.json")
    try:
        await _assert_loop_mismatch(
            lambda: connection.start_recipe("demo", recording=missing),
            "recipe.start",
        )
        await _assert_loop_mismatch(
            lambda: connection.start_catalog_run(target, recording=missing),
            "catalog_run.start",
        )
    finally:
        await connection.close()


async def test_forked_child_wins_over_closed_invalid_path_and_recording_prep(
    tmp_path: Path,
) -> None:
    """`ConnectionForkedError` wins over closure, path and recording-prep errors."""
    if not hasattr(os, "fork"):
        pytest.skip("Windows has no fork: no child process inherits a Connection")

    played = play_script("sdk-python/run/started-and-finished.json")
    connection = await ClientConnection.open(
        played.transport,
        needs=Product.collie,
        error_classes=ERROR_CLASSES,
    )
    missing = Recording(
        mode=RecordingMode.replay,
        path=str(tmp_path / "does-not-exist.warc"),
    )
    target = PlanReplayTarget(plan="plan.json")
    try:
        run = await connection.start()
        await run.finish()
        await run.close()

        def _in_child() -> dict[str, object]:
            async def _probe() -> dict[str, object]:
                async def _err(
                    call: Callable[[], Awaitable[object]],
                ) -> tuple[str, str | None, str | None] | None:
                    try:
                        await call()
                    except Exception as error:
                        return (
                            type(error).__name__,
                            getattr(error, "code", None),
                            getattr(error, "operation", None),
                        )
                    return None

                return {
                    "save_recording": await _err(lambda: run.save_recording("")),
                    "start_recipe": await _err(
                        lambda: connection.start_recipe("demo", recording=missing)
                    ),
                    "start_catalog_run": await _err(
                        lambda: connection.start_catalog_run(target, recording=missing)
                    ),
                }

            return anyio.run(_probe, backend="asyncio")

        seen = await anyio.to_thread.run_sync(run_in_forked_child, _in_child)
        assert seen == {
            "save_recording": [
                "ConnectionForkedError",
                "connection_forked",
                "recording.save_as",
            ],
            "start_recipe": [
                "ConnectionForkedError",
                "connection_forked",
                "recipe.start",
            ],
            "start_catalog_run": [
                "ConnectionForkedError",
                "connection_forked",
                "catalog_run.start",
            ],
        }
    finally:
        await connection.close()

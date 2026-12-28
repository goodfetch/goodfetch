"""A view of a Run another program started (ADR 0102), such as a detached one.

A Connection's `open_run()` opens it by the Run's ID with no round trip. It
takes no writer role, reads `progress()`, `report()`, `trace()` and the
Key-value store's reads (`get`, `get_bytes`, `keys`), and closing it frees only
the view: the Run goes on. TypeScript's `run-view.ts` is its twin.
"""

from __future__ import annotations

import functools
import os
from typing import TYPE_CHECKING, TypeVar, overload

from goodfetch_collie_client._file_saving import save_file
from goodfetch_collie_client._followed import PagedReading
from goodfetch_collie_client.caller import result_of
from goodfetch_collie_client.generated.errors import ClosedError
from goodfetch_collie_client.generated.operations import (
    DEPRECATED_OPERATIONS,
    EXPERIMENTAL_OPERATIONS,
)
from goodfetch_collie_client.goodfetch_error import runtime_message
from goodfetch_collie_client.key_value_store import (
    AsyncKeyValueStore,
    AsyncKeyValueStoreView,
    KeyValueStoreView,
    StoredBytes,
)
from goodfetch_collie_client.listeners import Order, spawner
from goodfetch_collie_client.markers import warn_entry
from goodfetch_collie_client.portal import LoopStopped
from goodfetch_collie_client.run_copies import AsyncRunTrace, RunTrace, closed_error
from goodfetch_collie_client.sequence import AsyncSequence, Reading, Sequence

if TYPE_CHECKING:
    from collections.abc import Awaitable, Callable, Mapping
    from typing import Self

    from pydantic import BaseModel
    from typing_extensions import TypeForm

    from goodfetch_collie_client.connection import ClientConnection
    from goodfetch_collie_client.generated.models import (
        RecordingSaved,
        RunId,
        RunProgress,
        RunReport,
        RunTimelineResult,
    )
    from goodfetch_collie_client.generated.open_values import TimelineKind
    from goodfetch_collie_client.json_values import JSONValue
    from goodfetch_collie_client.portal import PrivateLoop
    from goodfetch_collie_client.schema import JSONSchema

__all__ = ["AsyncRunView", "RunView"]

_T = TypeVar("_T")
_Progress = TypeVar("_Progress", bound="RunProgress")
_Report = TypeVar("_Report", bound="RunReport")


class _AsyncViewStoreHost:
    """Routes an `AsyncRunView`'s Key-value store reads through its Connection."""

    def __init__(
        self,
        connection: ClientConnection,
        run_id: str,
        ensure_open: Callable[[str], None],
    ) -> None:
        self._connection = connection
        self._run_id_str = run_id
        self._ensure_open = ensure_open

    @property
    def id(self) -> RunId:
        from goodfetch_collie_client.generated.models import RunId

        return RunId(self._run_id_str)

    async def call(self, operation: str, params: BaseModel) -> object:
        self._ensure_open(operation)
        return await self._connection.call(operation, params)

    def read(
        self,
        operation: str,
        params: Mapping[str, object],
        item_of: Callable[[str, object], str | None],
    ) -> AsyncSequence[str]:
        self._ensure_open(operation)
        spawn = spawner()
        reading = Reading(self._connection, operation, params, item_of, Order())
        spawn(reading.run)
        return AsyncSequence(reading)


class _SyncViewStore:
    """Bridges a sync `RunView`'s Key-value store reads to `AsyncKeyValueStoreView`."""

    def __init__(self, loop: PrivateLoop, store: AsyncKeyValueStoreView) -> None:
        self._loop = loop
        self._store = store

    @overload
    def get(self, key: str) -> JSONValue: ...
    @overload
    def get(self, key: str, schema: JSONSchema) -> JSONValue: ...
    @overload
    def get(self, key: str, schema: TypeForm[_T]) -> _T | None: ...
    def get(
        self, key: str, schema: JSONSchema | TypeForm[_T] | None = None
    ) -> JSONValue | _T:
        async def _reading() -> JSONValue | _T:
            if schema is None:
                return await self._store.get(key)
            return await self._store.get(key, schema)

        try:
            return self._loop.call(_reading)
        except LoopStopped:
            raise closed_error("key_value_store.get") from None

    def get_bytes(self, key: str) -> StoredBytes | None:
        try:
            return self._loop.call(functools.partial(self._store.get_bytes, key))
        except LoopStopped:
            raise closed_error("key_value_store.get_bytes") from None

    def keys(self, *, prefix: str | None = None) -> Sequence[str]:
        store = self._store

        async def opening() -> AsyncSequence[str]:
            return store.keys(prefix=prefix)

        try:
            sequence = self._loop.call(opening)
        except LoopStopped:
            raise closed_error("key_value_store.keys") from None
        return Sequence(
            self._loop, sequence, lambda: closed_error("key_value_store.keys")
        )


class AsyncRunView:
    """A Run named by its Run ID, opened as a view of the async API."""

    def __init__(self, connection: ClientConnection, run_id: str) -> None:
        """Takes the Connection and the Run ID `open_run()` was given."""
        self._connection = connection
        self._id = run_id
        self._closed = False
        store_host = _AsyncViewStoreHost(connection, run_id, self._ensure_open)
        self._key_value_store = AsyncKeyValueStoreView(AsyncKeyValueStore(store_host))

    def _ensure_open(self, operation: str) -> None:
        self._connection.ensure_owner(operation)
        if self._closed:
            fix = "Open a new RunView with `open_run()` and make the call on it."
            raise ClosedError(
                runtime_message(
                    f"the RunView {self._id} is closed", operation=operation, fix=fix
                ),
                operation=operation,
                fix=fix,
            )

    @property
    def id(self) -> str:
        """The Run's ID, which names it for good. Read without a round trip."""
        return self._id

    @property
    def key_value_store(self) -> AsyncKeyValueStoreView:
        """Read-only view of the Run's Key-value store (ADRs 0102 and 0103)."""
        return self._key_value_store

    def _progress(self, model: type[_Progress]) -> AsyncSequence[_Progress]:
        """Follows `run.progress`, decoding each value as `model`."""
        self._ensure_open("run.progress")
        from goodfetch_collie_client.generated.models import (
            RunId,
            RunProgressParams,
        )

        run_id = RunId(self._id)

        async def read(after: int | None) -> _Progress:
            self._ensure_open("run.progress")
            params = RunProgressParams(run_id=run_id)
            if after is not None:
                params.after = after
            return result_of(model, await self._connection.call("run.progress", params))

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

    async def _report(self, model: type[_Report]) -> _Report:
        """Reads `run.report`, decoding the result as `model`."""
        self._ensure_open("run.report")
        from goodfetch_collie_client.generated.models import (
            RunId,
            RunParams,
        )

        raw = await self._connection.call(
            "run.report", RunParams(run_id=RunId(self._id))
        )
        return result_of(model, raw)

    def progress(self) -> AsyncSequence[RunProgress]:
        """The Run's progress (`run.progress`, ADR 0102), read with `async for`.

        Reads a Run's progress: what it does and why it waits. Without `after`,
        it answers at once; given `after`, the position of the value the reader
        last read, it waits for a change and answers the latest value, so values
        in between are coalesced. The value whose `last` is true ends the
        sequence: the Run ended, and its `lifecycle` and `stop_reason` say how,
        or no engine works it (`writer: none`) until a start with its Run ID
        resumes it. A Run another engine works is read through that engine, the
        owner the Run index names, and one no engine works from its committed
        state; a read never takes the Run's writer lock. A Run ID the Run index
        does not list fails with `run_not_found`.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_entry("run.progress", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
        from goodfetch_collie_client.generated.models import RunProgress

        return self._progress(RunProgress)

    async def report(self) -> RunReport:
        """Reads the Run's report (`run.report`, ADR 0102).

        Reads a Run's report: at once for a Run that ended, and at its end for
        a live one, which the read never ends. A Run another engine works is
        read through that engine, and one no engine works from its committed
        state, never taking its writer lock. A Run that has no live writer and
        has not ended fails with `run_interrupted`, whose `fix` names a start
        with its Run ID, and a Run ID the Run index does not list with
        `run_not_found`.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_entry("run.report", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
        from goodfetch_collie_client.generated.models import RunReport

        return await self._report(RunReport)

    async def stop(
        self,
        *,
        timeout: int | None = None,
        expected_instance: str | None = None,
        resend: bool = True,
    ) -> RunReport:
        """Stops the Run at its next safe point (`run.stop`, ADR 0081).

        Stops a Run at its next safe point with a Checkpoint, `stopped` and
        `incomplete` as an abort by its program, resumable by its Run ID, and
        answers its Run report; an ended Run's report is answered as it is. By
        default, waiting for the safe point is bounded by `timeout.close` and
        the safe point then waits up to `timeout.close` for any running Effect
        bodies to settle; an explicit `timeout` bounds the whole wait (or
        `null` for no bound). Past the bound, the call fails with
        `deadline_exceeded` and the Run still stops. A Run that ended `failed`
        fails the call as `run.finish` does.

        Does not take the Run's writer lock. When `expected_instance` is set,
        the applying owner verifies continuity atomically with the stop so
        discard-and-reuse leaves any replacement Run untouched (ADR 0081).

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_entry("run.stop", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
        self._ensure_open("run.stop")
        from goodfetch_collie_client.generated.models import (
            RunId,
            RunInstance,
            RunReport,
            RunStopParams,
        )

        params = RunStopParams(run_id=RunId(self._id))
        if timeout is not None:
            params.timeout = timeout
        if expected_instance is not None:
            params.expected_instance = RunInstance(expected_instance)
        raw = await self._connection.call(
            "run.stop",
            params,
            timeout_setting="timeout.close" if timeout is not None else None,
            resend=resend,
        )
        return result_of(RunReport, raw)

    async def timeline(
        self,
        *,
        after: int | None = None,
        kinds: list[TimelineKind] | None = None,
        limit: int | None = None,
    ) -> RunTimelineResult:
        """Reads paged Run trace Timeline steps.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_entry("run.timeline", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
        self._ensure_open("run.timeline")
        from goodfetch_collie_client.generated.models import (
            RunId,
            RunTimelineParams,
            RunTimelineResult,
        )

        params = RunTimelineParams(run_id=RunId(self._id))
        if after is not None:
            params.after = after
        if kinds is not None:
            params.kinds = kinds
        if limit is not None:
            params.limit = limit
        raw = await self._connection.call("run.timeline", params)
        return result_of(RunTimelineResult, raw)

    async def trace(self) -> AsyncRunTrace | None:
        """Reads the Run's trace copy (`run.trace`, ADRs 0102 and 0116).

        Reads a Run's trace copy as recorded so far, or null when the Run keeps
        no trace (ADRs 0102 and 0116). Returns only once the copy is whole,
        with its size and SHA-256 digest; a write the engine cannot make fails
        with `file_write_failed`, side `engine`, and leaves no unfinished file.
        Takes no writer lock, so a view reads a Run no program holds without
        resuming it. A Run ID the Run index does not list fails with
        `run_not_found`.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_entry("run.trace", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
        self._ensure_open("run.trace")
        from goodfetch_collie_client.generated.models import (
            RunId,
            RunParams,
            RunTraceResult,
        )

        raw = await self._connection.call(
            "run.trace", RunParams(run_id=RunId(self._id))
        )
        descriptor = result_of(RunTraceResult, raw).trace
        if descriptor is None:
            return None
        return AsyncRunTrace(self._connection, descriptor)

    async def save_recording(self, path: str | os.PathLike[str]) -> RecordingSaved:
        """Saves a Run's recorded Response recording to `path`.

        Saves a Run's recorded Response recording as a WARC 1.1 file, whole or
        not at all (ADRs 0105 and 0116). An Attached engine given the program's
        path writes it through a hidden temporary file beside it, synced and
        renamed over it, creating missing folders and replacing a file there;
        any other engine writes nothing on its own machine and sends the file in
        `$/chunk` notifications of at most 64 KiB, one per credit granted with
        `$/credit`, for the SDK to write. A Run that recorded no responses
        raises `recording_invalid`. Before replacement, a path that cannot be
        written raises `path_not_writable` and full or failing storage
        `file_write_failed`, leaving the path as it was; if folder
        synchronization fails after replacement, raises `file_write_failed`
        with `replaced: true` and `durability: "uncertain"`.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_entry("recording.save_as", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
        self._ensure_open("recording.save_as")
        target = os.fspath(path)
        raw = await save_file(
            self._connection,
            "recording.save_as",
            {"run_id": self._id, "filename": os.path.basename(target)},
            target,
            call="save_recording",
        )
        from goodfetch_collie_client.generated.models import RecordingSaved

        return result_of(RecordingSaved, raw)

    async def close(self) -> None:
        """Closes the view; idempotent. Frees only the view: the Run goes on."""
        self._connection.ensure_owner()
        self._closed = True

    async def __aenter__(self) -> Self:
        """Holds the view for an `async with` block, which closes it."""
        return self

    async def __aexit__(self, *_: object) -> None:
        """Closes the view."""
        await self.close()


class RunView:
    """A Run named by its Run ID, opened as a view of the sync API."""

    def __init__(self, loop: PrivateLoop, view: AsyncRunView) -> None:
        """Takes the Connection's private loop and the view it opened there."""
        self._loop = loop
        self._view = view
        self._key_value_store = KeyValueStoreView(
            _SyncViewStore(loop, view.key_value_store)
        )

    @property
    def id(self) -> str:
        """The Run's ID, which names it for good. Read without a round trip."""
        return self._view.id

    @property
    def key_value_store(self) -> KeyValueStoreView:
        """Read-only view of the Run's Key-value store (ADRs 0102 and 0103)."""
        return self._key_value_store

    def _progress(
        self, read: Callable[[], AsyncSequence[_Progress]]
    ) -> Sequence[_Progress]:
        async def reading() -> AsyncSequence[_Progress]:
            return read()

        try:
            sequence = self._loop.call(reading)
        except LoopStopped:
            raise closed_error("run.progress") from None
        return Sequence(self._loop, sequence, lambda: closed_error("run.progress"))

    def _report(self, read: Callable[[], Awaitable[_Report]]) -> _Report:
        try:
            return self._loop.call(read)
        except LoopStopped:
            raise closed_error("run.report") from None

    def progress(self) -> Sequence[RunProgress]:
        """The Run's progress (`run.progress`, ADR 0102), read with `for`.

        Reads a Run's progress: what it does and why it waits. Without `after`,
        it answers at once; given `after`, the position of the value the reader
        last read, it waits for a change and answers the latest value, so values
        in between are coalesced. The value whose `last` is true ends the
        sequence: the Run ended, and its `lifecycle` and `stop_reason` say how,
        or no engine works it (`writer: none`) until a start with its Run ID
        resumes it. A Run another engine works is read through that engine, the
        owner the Run index names, and one no engine works from its committed
        state; a read never takes the Run's writer lock. A Run ID the Run index
        does not list fails with `run_not_found`.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        return self._progress(self._view.progress)

    def report(self) -> RunReport:
        """Reads the Run's report (`run.report`, ADR 0102).

        Reads a Run's report: at once for a Run that ended, and at its end for
        a live one, which the read never ends. A Run another engine works is
        read through that engine, and one no engine works from its committed
        state, never taking its writer lock. A Run that has no live writer and
        has not ended fails with `run_interrupted`, whose `fix` names a start
        with its Run ID, and a Run ID the Run index does not list with
        `run_not_found`.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        return self._report(self._view.report)

    def stop(
        self,
        *,
        timeout: int | None = None,
        expected_instance: str | None = None,
        resend: bool = True,
    ) -> RunReport:
        """Stops the Run at its next safe point (`run.stop`, ADR 0081).

        Stops a Run at its next safe point with a Checkpoint, `stopped` and
        `incomplete` as an abort by its program, resumable by its Run ID, and
        answers its Run report; an ended Run's report is answered as it is. By
        default, waiting for the safe point is bounded by `timeout.close` and
        the safe point then waits up to `timeout.close` for any running Effect
        bodies to settle; an explicit `timeout` bounds the whole wait (or
        `null` for no bound). Past the bound, the call fails with
        `deadline_exceeded` and the Run still stops. A Run that ended `failed`
        fails the call as `run.finish` does.

        Does not take the Run's writer lock. When `expected_instance` is set,
        the applying owner verifies continuity atomically with the stop so
        discard-and-reuse leaves any replacement Run untouched (ADR 0081).

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        try:
            return self._loop.call(
                functools.partial(
                    self._view.stop,
                    timeout=timeout,
                    expected_instance=expected_instance,
                    resend=resend,
                )
            )
        except LoopStopped:
            raise closed_error("run.stop") from None

    def timeline(
        self,
        *,
        after: int | None = None,
        kinds: list[TimelineKind] | None = None,
        limit: int | None = None,
    ) -> RunTimelineResult:
        """Reads paged Run trace Timeline steps.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        try:
            return self._loop.call(
                functools.partial(
                    self._view.timeline,
                    after=after,
                    kinds=kinds,
                    limit=limit,
                )
            )
        except LoopStopped:
            raise closed_error("run.timeline") from None

    def trace(self) -> RunTrace | None:
        """Reads the Run's trace copy (`run.trace`, ADRs 0102 and 0116).

        Reads a Run's trace copy as recorded so far, or null when the Run keeps
        no trace (ADRs 0102 and 0116). Returns only once the copy is whole,
        with its size and SHA-256 digest; a write the engine cannot make fails
        with `file_write_failed`, side `engine`, and leaves no unfinished file.
        Takes no writer lock, so a view reads a Run no program holds without
        resuming it. A Run ID the Run index does not list fails with
        `run_not_found`.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        try:
            trace = self._loop.call(self._view.trace)
        except LoopStopped:
            raise closed_error("run.trace") from None
        return None if trace is None else RunTrace(self._loop, trace)

    def save_recording(self, path: str | os.PathLike[str]) -> RecordingSaved:
        """Saves a Run's recorded Response recording to `path`.

        Saves a Run's recorded Response recording as a WARC 1.1 file, whole or
        not at all (ADRs 0105 and 0116). An Attached engine given the program's
        path writes it through a hidden temporary file beside it, synced and
        renamed over it, creating missing folders and replacing a file there;
        any other engine writes nothing on its own machine and sends the file in
        `$/chunk` notifications of at most 64 KiB, one per credit granted with
        `$/credit`, for the SDK to write. A Run that recorded no responses
        raises `recording_invalid`. Before replacement, a path that cannot be
        written raises `path_not_writable` and full or failing storage
        `file_write_failed`, leaving the path as it was; if folder
        synchronization fails after replacement, raises `file_write_failed`
        with `replaced: true` and `durability: "uncertain"`.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        try:
            return self._loop.call(functools.partial(self._view.save_recording, path))
        except LoopStopped:
            raise closed_error("recording.save_as") from None

    def close(self) -> None:
        """Closes the view; idempotent. Frees only the view: the Run goes on."""
        try:
            self._loop.call(self._view.close)
        except LoopStopped:
            return

    def __enter__(self) -> Self:
        """Holds the view for a `with` block, which closes it."""
        return self

    def __exit__(self, *_: object) -> None:
        """Closes the view."""
        self.close()

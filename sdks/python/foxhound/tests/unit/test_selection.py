"""Foxhound AsyncCrawlSelection and CrawlSelection unit tests (#4832)."""

from __future__ import annotations

import contextlib
import gc
import json
import math
import queue
import subprocess
import sys
import threading
import warnings
from typing import TYPE_CHECKING, cast

import anyio
import anyio.from_thread
import anyio.lowlevel
import pytest
from anyio.abc import ByteStream
from goodfetch_collie_client.generated.errors import (
    CallCancelledError,
    ClosedError,
    ProgramError,
    SchemaValidatorFailedError,
)
from goodfetch_collie_client.generated.models import (
    Asked,
    FormatsRequest,
    MarkdownFormat,
)
from goodfetch_collie_client.goodfetch_error import is_local_validation_error
from goodfetch_collie_client.selection import (
    DispatchDecision,
    SelectionCancel,
    UnsentReason,
    classify_start_error,
)
from goodfetch_foxhound._crawl_core import DatasetRecord, check_startable, read_record
from goodfetch_foxhound.crawl import (
    AsyncCrawl,
    AsyncCrawlContext,
    Crawl,
    CrawlContext,
    seed,
)
from goodfetch_foxhound.crawl_run import CrawlRun
from goodfetch_foxhound.generated.errors import (
    CrawlNotImportableError,
    LabelUnhandledError,
    LabelUnknownError,
    RecordInvalidError,
)
from goodfetch_foxhound.generated.models import (
    CrawlExtraction,
    RequestSeed,
)
from goodfetch_foxhound.selection import (
    AsyncCrawlSelection,
    CrawlSelection,
    PlannedCrawl,
    SelectedCrawlSpec,
    StartCrawlSelectionOptions,
)
from goodfetch_foxhound.testing import connect_over
from goodfetch_foxhound.workers import prepare_workers
from pydantic import BaseModel, field_validator

if TYPE_CHECKING:
    from collections.abc import Callable, Generator, Mapping

    from goodfetch_collie_client.selection import StartRunOutcome
    from goodfetch_foxhound.crawl_run import AsyncCrawlRun


def _wire_crawl_started(run_id: str) -> dict[str, object]:
    return {
        "run_id": run_id,
        "lifecycle": "running",
        "started_at": "2026-12-01T09:00:00Z",
        "started_as": "new",
        "needs": "foxhound",
        "seeds": [],
    }


def _wire_crawl_report(run_id: str, lifecycle: str) -> dict[str, object]:
    return {
        "run_id": run_id,
        "lifecycle": lifecycle,
        "verdict": "verified",
        "verdict_reasons": [],
        "completeness": "complete" if lifecycle == "finished" else "incomplete",
        "completeness_reasons": [],
        "started_at": "2026-12-01T09:00:00Z",
        "ended_at": "2026-12-01T09:05:00Z",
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
        "weakened": [],
        "warnings": [],
    }


class _SyncFoxhoundPeer(ByteStream):
    """Thread-safe scripted ByteStream driving sync `Foxhound` via `connect_over`."""

    def __init__(self, *, max_calls_in_flight: int | None = None) -> None:
        self._max_calls_in_flight = max_calls_in_flight
        self._lock = threading.Lock()
        self.written: list[dict[str, object]] = []
        self._frames: queue.Queue[dict[str, object]] = queue.Queue()
        self._out_send, self._out_recv = anyio.create_memory_object_stream[bytes](
            math.inf
        )
        self._token: anyio.lowlevel.EventLoopToken | None = None
        self._closed = False

    def _enqueue_reply_on_loop(self, payload: Mapping[str, object]) -> None:
        if self._closed:
            return
        encoded = (json.dumps(payload) + "\n").encode()
        with contextlib.suppress(anyio.ClosedResourceError, anyio.BrokenResourceError):
            self._out_send.send_nowait(encoded)

    async def receive(self, max_bytes: int = 65536) -> bytes:
        del max_bytes
        if self._token is None:
            self._token = anyio.lowlevel.current_token()
        try:
            return await self._out_recv.receive()
        except anyio.ClosedResourceError:
            raise anyio.EndOfStream from None

    async def send(self, item: bytes) -> None:
        if self._token is None:
            self._token = anyio.lowlevel.current_token()
        await anyio.lowlevel.checkpoint()
        for line in item.decode().splitlines():
            frame = cast("dict[str, object]", json.loads(line))
            with self._lock:
                self.written.append(frame)
            method = frame.get("method")
            if method == "hello":
                result: dict[str, object] = {
                    "protocol_version": "0.1",
                    "product": "foxhound",
                    "product_version": "0.0.0",
                    "engine_instance": "0123456789abcdef",
                }
                if self._max_calls_in_flight is not None:
                    result["max_calls_in_flight"] = self._max_calls_in_flight
                self._enqueue_reply_on_loop(
                    {"jsonrpc": "2.0", "id": frame["id"], "result": result}
                )
            elif method == "bye":
                self._enqueue_reply_on_loop(
                    {"jsonrpc": "2.0", "id": frame["id"], "result": {}}
                )
                self._closed = True
                self._out_send.close()
            elif method == "run.abort":
                params = cast("dict[str, object]", frame.get("params", {}))
                run_id = str(params.get("run_id", ""))
                self._enqueue_reply_on_loop(
                    {
                        "jsonrpc": "2.0",
                        "id": frame["id"],
                        "result": _wire_crawl_report(run_id, "stopped"),
                    }
                )
            else:
                self._frames.put(frame)

    def next_frame(self, *, timeout: float = 5.0) -> dict[str, object]:
        return self._frames.get(timeout=timeout)

    def reply(self, payload: Mapping[str, object]) -> None:
        assert self._token is not None
        anyio.from_thread.run_sync(
            self._enqueue_reply_on_loop, payload, token=self._token
        )

    def settle_loop(self, turns: int = 10) -> None:
        assert self._token is not None

        async def _spin() -> None:
            for _ in range(turns):
                await anyio.lowlevel.checkpoint()

        anyio.from_thread.run(_spin, token=self._token)

    def written_methods(self) -> list[object]:
        with self._lock:
            return [frame.get("method") for frame in self.written]

    def close_from_thread(self) -> None:
        if self._token is None:
            return
        with contextlib.suppress(RuntimeError, anyio.EndOfStream):
            anyio.from_thread.run_sync(self._close_on_loop, token=self._token)

    def _close_on_loop(self) -> None:
        self._closed = True
        self._out_send.close()

    async def send_eof(self) -> None:
        self._closed = True
        self._out_send.close()

    async def aclose(self) -> None:
        self._closed = True
        self._out_send.close()
        self._out_recv.close()


@contextlib.contextmanager
def _drive_in_thread(
    peer: _SyncFoxhoundPeer,
    target: Callable[[], None],
) -> Generator[None, None, None]:
    errors: list[BaseException] = []

    def _runner() -> None:
        try:
            target()
        except BaseException as err:
            errors.append(err)
            peer.close_from_thread()

    thread = threading.Thread(target=_runner, daemon=True)
    thread.start()
    try:
        yield
    finally:
        thread.join(timeout=5.0)
    assert not thread.is_alive()
    assert errors == []


def _code_free_spec(
    url: str = "https://example.test/b", *, detached: bool = True
) -> SelectedCrawlSpec:
    return SelectedCrawlSpec.create(
        CrawlExtraction(formats=FormatsRequest(markdown=MarkdownFormat(Asked(True)))),
        seeds=[RequestSeed(url=url, label="page")],
        detached=detached,
    )


def _sync_crawl() -> Crawl:
    crawl = Crawl()
    page = crawl.label("page")

    @crawl.handle(page)
    def handle_page(context: CrawlContext[None]) -> None:
        del context

    return crawl


def _async_crawl() -> AsyncCrawl:
    crawl = AsyncCrawl()
    page = crawl.label("page")

    @crawl.handle(page)
    async def handle_page(context: AsyncCrawlContext[None]) -> None:
        del context

    return crawl


@pytest.mark.anyio
async def test_async_crawl_selection_review_stale_and_detached_resend_false() -> None:
    """AsyncCrawlSelection enforces revision freshness, detached, and resend=False."""
    calls: list[dict[str, object]] = []

    class _FakeFoxhound:
        async def start_crawl(self, crawl: object, **kwargs: object) -> str:
            del crawl
            assert kwargs.get("resend") is False
            assert kwargs.get("detached") is True
            on_dispatch = kwargs.get("on_dispatch")
            if callable(on_dispatch):
                on_dispatch()
            calls.append(dict(kwargs))
            return f"crawl:{kwargs['run_id']}"

    selection = AsyncCrawlSelection()
    p0 = selection.add(
        SelectedCrawlSpec.create(
            CrawlExtraction(
                formats=FormatsRequest(markdown=MarkdownFormat(Asked(True)))
            ),
            seeds=[RequestSeed(url="https://example.test/a", label="page")],
            detached=True,
            tags=["nightly"],
            session_name="crawl-a",
            credentials={"token": "tok-a"},
            effect_approvals=["sink-write"],
        )
    )
    stale = selection.review()
    selection.set_session_name(p0, "crawl-a-v2")

    with pytest.raises(ProgramError) as exc_info:
        await selection.start(stale, _FakeFoxhound())  # type: ignore[arg-type]
    assert exc_info.value.code == "invalid_params"
    assert calls == []

    review = selection.review()
    outcomes = await selection.start(review, _FakeFoxhound())  # type: ignore[arg-type]
    assert len(outcomes) == 1
    assert outcomes[0].kind == "started"
    assert outcomes[0].run_id == review.planned[0].run_id
    assert len(calls) == 1


def test_sync_crawl_selection_parity() -> None:
    """Sync CrawlSelection drives `Foxhound`, returns `CrawlRun`, validates crawl."""
    peer = _SyncFoxhoundPeer()
    with connect_over(peer) as foxhound:
        selection = CrawlSelection()
        p0 = selection.add(_code_free_spec("https://example.test/b", detached=True))
        p1 = selection.add(
            SelectedCrawlSpec.create(
                _sync_crawl(),
                seeds=[RequestSeed(url="https://example.test/sync", label="page")],
            )
        )
        p2 = selection.add(
            SelectedCrawlSpec.create(
                _async_crawl(),
                seeds=[RequestSeed(url="https://example.test/bad", label="page")],
            )
        )
        stale = selection.review()
        selection.set_session_name(p0, "crawl-sync")
        with pytest.raises(ProgramError) as stale_exc:
            selection.start(stale, foxhound)
        assert stale_exc.value.code == "invalid_params"
        assert peer.written_methods() == ["hello"]

        review = selection.review()
        seen_params: list[dict[str, object]] = []

        def drive_starts() -> None:
            for _ in range(2):
                req = peer.next_frame()
                assert req["method"] == "crawl.start"
                params = cast("dict[str, object]", req["params"])
                seen_params.append(params)
                run_id = str(params["run_id"])
                peer.reply(
                    {
                        "jsonrpc": "2.0",
                        "id": req["id"],
                        "result": _wire_crawl_started(run_id),
                    }
                )

        with _drive_in_thread(peer, drive_starts):
            outcomes = selection.start(review, foxhound)

        assert [(o.position, o.kind) for o in outcomes] == [
            (p0, "started"),
            (p1, "started"),
            (p2, "unsent"),
        ]
        assert isinstance(outcomes[0].run, CrawlRun)
        assert isinstance(outcomes[1].run, CrawlRun)
        assert outcomes[0].run.id == review.planned[0].run_id
        assert outcomes[1].run.id == review.planned[1].run_id
        assert seen_params[0]["detached"] is True
        assert "detached" not in seen_params[1]
        assert outcomes[2].reason == UnsentReason.invalid_input()
        assert isinstance(outcomes[2].error, ProgramError)
        assert outcomes[2].error.code == "invalid_params"
        outcomes[0].run.close()
        outcomes[1].run.close()


@pytest.mark.anyio
async def test_async_crawl_selection_cancel_aborts_in_flight_and_waiting() -> None:
    """SelectionCancel cancels in-flight and concurrency-waiting crawl starts."""
    dispatched_event = anyio.Event()
    started_ids: list[str] = []

    class _BlockingFoxhound:
        async def start_crawl(self, crawl: object, **kwargs: object) -> str:
            del crawl
            run_id = str(kwargs["run_id"])
            on_dispatch = kwargs.get("on_dispatch")
            if len(started_ids) == 0:
                if callable(on_dispatch):
                    on_dispatch()
                started_ids.append(run_id)
                dispatched_event.set()
                await anyio.sleep_forever()
            started_ids.append(run_id)
            return f"crawl:{run_id}"

    selection = AsyncCrawlSelection()
    spec = SelectedCrawlSpec.create(
        CrawlExtraction(formats=FormatsRequest(markdown=MarkdownFormat(Asked(True)))),
        seeds=[RequestSeed(url="https://example.test/c", label="page")],
        detached=True,
    )
    selection.add(spec)
    selection.add(spec)
    review = selection.review()
    cancel = SelectionCancel()
    outcomes: list[StartRunOutcome[AsyncCrawlRun]] = []

    async def run_start() -> None:
        outcomes.extend(
            await selection.start(
                review,
                _BlockingFoxhound(),  # type: ignore[arg-type]
                StartCrawlSelectionOptions(max_concurrency=1, cancel=cancel),
            )
        )

    async def trigger_cancel() -> None:
        await dispatched_event.wait()
        cancel.cancel()

    async with anyio.create_task_group() as group:
        group.start_soon(run_start)
        group.start_soon(trigger_cancel)

    assert [o.kind for o in outcomes] == ["uncertain", "unsent"]
    assert isinstance(outcomes[0].error, CallCancelledError)
    assert outcomes[1].reason == UnsentReason.cancelled()
    assert len(started_ids) == 1


def test_sync_crawl_selection_cross_thread_cancel_queued_and_in_flight() -> None:
    """Sync CrawlSelection aborts in-flight and queued crawl.start calls on cancel."""
    # 1. Queued behind `max_calls_in_flight=1` with `max_concurrency=2`.
    peer1 = _SyncFoxhoundPeer(max_calls_in_flight=1)
    with connect_over(peer1) as foxhound1:
        sel1 = CrawlSelection()
        sel1.add(_code_free_spec("https://example.test/1"))
        sel1.add(_code_free_spec("https://example.test/2"))
        sel1.add(_code_free_spec("https://example.test/3"))
        review1 = sel1.review()
        cancel1 = SelectionCancel()

        def drive_cap_cancel() -> None:
            first = peer1.next_frame()
            assert first["method"] == "crawl.start"
            first_id = str(cast("dict[str, object]", first["params"])["run_id"])
            peer1.reply(
                {
                    "jsonrpc": "2.0",
                    "id": first["id"],
                    "result": _wire_crawl_started(first_id),
                }
            )
            second = peer1.next_frame()
            assert second["method"] == "crawl.start"
            peer1.settle_loop(10)
            cancel1.cancel()
            cancel_frame = peer1.next_frame()
            assert cancel_frame["method"] == "$/cancel"
            peer1.reply(
                {
                    "jsonrpc": "2.0",
                    "id": second["id"],
                    "error": {
                        "code": -32000,
                        "message": "cancelled",
                        "data": {
                            "code": "call_cancelled",
                            "group": "cancelled",
                            "retryable": False,
                            "by": "client",
                        },
                    },
                }
            )

        with _drive_in_thread(peer1, drive_cap_cancel):
            outcomes1 = sel1.start(
                review1,
                foxhound1,
                StartCrawlSelectionOptions(max_concurrency=2, cancel=cancel1),
            )

        assert len(outcomes1) == 3
        started1 = [o for o in outcomes1 if o.kind == "started"]
        uncertain1 = [o for o in outcomes1 if o.kind == "uncertain"]
        unsent1 = [o for o in outcomes1 if o.kind == "unsent"]
        assert len(started1) == 1
        assert isinstance(started1[0].run, CrawlRun)
        assert len(uncertain1) == 1
        assert isinstance(uncertain1[0].error, CallCancelledError)
        assert len(unsent1) == 1
        assert unsent1[0].reason == UnsentReason.cancelled()
        assert peer1.written_methods().count("crawl.start") == 2

    # 2. Queued behind `max_concurrency=1`.
    peer2 = _SyncFoxhoundPeer()
    with connect_over(peer2) as foxhound2:
        sel2 = CrawlSelection()
        sel2.add(_code_free_spec("https://example.test/a"))
        sel2.add(_code_free_spec("https://example.test/b"))
        review2 = sel2.review()
        cancel2 = SelectionCancel()

        def drive_slot_cancel() -> None:
            first = peer2.next_frame()
            assert first["method"] == "crawl.start"
            cancel2.cancel()
            cancel_frame = peer2.next_frame()
            assert cancel_frame["method"] == "$/cancel"

        with _drive_in_thread(peer2, drive_slot_cancel):
            outcomes2 = sel2.start(
                review2,
                foxhound2,
                StartCrawlSelectionOptions(max_concurrency=1, cancel=cancel2),
            )

        assert [o.kind for o in outcomes2] == ["uncertain", "unsent"]
        assert isinstance(outcomes2[0].error, CallCancelledError)
        assert outcomes2[1].reason == UnsentReason.cancelled()
        assert peer2.written_methods().count("crawl.start") == 1


def test_sync_crawl_selection_authorize_calls_foxhound() -> None:
    """Sync authorize runs off PrivateLoop cleanly without deadlocking Foxhound."""
    peer = _SyncFoxhoundPeer()
    with connect_over(peer) as foxhound:
        sel = CrawlSelection()
        p0 = sel.add(_code_free_spec("https://example.test/allow"))
        p1 = sel.add(_code_free_spec("https://example.test/deny"))
        review = sel.review()

        def drive_auth() -> None:
            check1 = peer.next_frame()
            assert check1["method"] == "config.explain"
            peer.reply(
                {"jsonrpc": "2.0", "id": check1["id"], "result": {"allow": True}}
            )
            start0 = peer.next_frame()
            assert start0["method"] == "crawl.start"
            id0 = str(cast("dict[str, object]", start0["params"])["run_id"])
            peer.reply(
                {
                    "jsonrpc": "2.0",
                    "id": start0["id"],
                    "result": _wire_crawl_started(id0),
                }
            )
            check2 = peer.next_frame()
            assert check2["method"] == "config.explain"
            peer.reply(
                {"jsonrpc": "2.0", "id": check2["id"], "result": {"allow": False}}
            )

        def authorize_with_foxhound(entry: PlannedCrawl) -> DispatchDecision:
            raw = cast(
                "dict[str, object]",
                foxhound.call("config.explain", {"run_id": entry.run_id}),
            )
            if raw.get("allow") is True:
                return DispatchDecision.allow()
            return DispatchDecision.permission_revoked("crawl denied")

        with _drive_in_thread(peer, drive_auth):
            outcomes = sel.start(
                review,
                foxhound,
                StartCrawlSelectionOptions(
                    max_concurrency=1,
                    authorize=authorize_with_foxhound,
                ),
            )

        assert [(o.position, o.kind) for o in outcomes] == [
            (p0, "started"),
            (p1, "unsent"),
        ]
        assert isinstance(outcomes[0].run, CrawlRun)
        assert outcomes[1].reason == UnsentReason.permission_revoked("crawl denied")
        assert peer.written_methods().count("crawl.start") == 1


@pytest.mark.parametrize("max_concurrency", [1, 2], ids=["sequential", "concurrent"])
def test_sync_crawl_selection_rejects_async_and_awaitable_authorize_cleanly(
    max_concurrency: int,
) -> None:
    """Async or awaitable authorize raises invalid_params with zero leaked warnings."""
    peer = _SyncFoxhoundPeer()
    with connect_over(peer) as foxhound:
        sel = CrawlSelection()
        sel.add(_code_free_spec("https://example.test/a"))
        sel.add(_code_free_spec("https://example.test/b"))
        review = sel.review()

        async def async_auth(entry: PlannedCrawl) -> DispatchDecision:
            del entry
            return DispatchDecision.allow()

        with warnings.catch_warnings(record=True) as caught:
            warnings.simplefilter("always")
            with pytest.raises(ProgramError) as exc1:
                sel.start(
                    review,
                    foxhound,
                    StartCrawlSelectionOptions(
                        max_concurrency=max_concurrency,
                        authorize=async_auth,
                    ),
                )
            with pytest.raises(ProgramError) as exc2:
                sel.start(
                    review,
                    foxhound,
                    StartCrawlSelectionOptions(
                        max_concurrency=max_concurrency,
                        authorize=lambda entry: async_auth(entry),
                    ),
                )
            gc.collect()
        assert exc1.value.code == "invalid_params"
        assert exc2.value.code == "invalid_params"
        assert [
            w
            for w in caught
            if issubclass(w.category, RuntimeWarning)
            and "was never awaited" in str(w.message)
        ] == []
        assert peer.written_methods() == ["hello"]


def test_sync_crawl_selection_closed_foxhound_translates_loop_stopped() -> None:
    """Closed sync Foxhound honors cancellation and translates LoopStopped."""
    peer = _SyncFoxhoundPeer()
    foxhound = connect_over(peer)
    foxhound.close()

    sel = CrawlSelection()
    sel.add(_code_free_spec("https://example.test/closed"))
    review = sel.review()

    pre_cancel = SelectionCancel()
    pre_cancel.cancel()
    pre_cancelled = sel.start(
        review, foxhound, StartCrawlSelectionOptions(cancel=pre_cancel)
    )
    assert [o.kind for o in pre_cancelled] == ["unsent"]
    assert pre_cancelled[0].reason == UnsentReason.cancelled()
    assert pre_cancelled[0].error is None

    callable_cancelled = sel.start(
        review, foxhound, StartCrawlSelectionOptions(cancelled=lambda: True)
    )
    assert [o.kind for o in callable_cancelled] == ["unsent"]
    assert callable_cancelled[0].reason == UnsentReason.cancelled()
    assert callable_cancelled[0].error is None

    outcomes = sel.start(review, foxhound)
    assert [o.kind for o in outcomes] == ["unsent"]
    assert outcomes[0].reason is None
    assert isinstance(outcomes[0].error, ClosedError)
    assert outcomes[0].error.operation == "crawl.start"
    assert peer.written_methods() == ["hello"]


def _run_crawl_selection_warning_probe(
    settings_json: str | None = None,
) -> dict[str, object]:
    """Starts one sync CrawlSelection in a fresh process and reports warnings."""
    settings_arg = "None" if settings_json is None else settings_json
    script = f"""
import json, math, warnings
import anyio
from anyio.abc import ByteStream
from goodfetch_collie_client.generated.models import (
    Asked,
    FormatsRequest,
    MarkdownFormat,
)
from goodfetch_collie_client.markers import ExperimentalWarning
from goodfetch_foxhound.generated.models import CrawlExtraction, RequestSeed
from goodfetch_foxhound.selection import CrawlSelection, SelectedCrawlSpec
from goodfetch_foxhound.testing import connect_over

class Peer(ByteStream):
    def __init__(self):
        self._s, self._r = anyio.create_memory_object_stream(math.inf)
    def _reply(self, req_id, result):
        line = json.dumps({{"jsonrpc": "2.0", "id": req_id, "result": result}}) + "\\n"
        self._s.send_nowait(line.encode())
    async def receive(self, max_bytes=65536):
        try:
            return await self._r.receive()
        except anyio.ClosedResourceError:
            raise anyio.EndOfStream from None
    async def send(self, item):
        for line in item.decode().splitlines():
            f = json.loads(line)
            m = f.get("method")
            if m == "hello":
                self._reply(f["id"], {{
                    "protocol_version": "0.1",
                    "product": "foxhound",
                    "product_version": "0.0.0",
                    "engine_instance": "0123456789abcdef",
                }})
            elif m == "crawl.start":
                self._reply(f["id"], {{
                    "run_id": f["params"]["run_id"],
                    "lifecycle": "running",
                    "started_at": "2026-12-01T09:00:00Z",
                    "started_as": "new",
                    "needs": "foxhound",
                    "seeds": [],
                }})
            elif m == "bye":
                self._reply(f["id"], {{}})
                self._s.close()
    async def send_eof(self):
        self._s.close()
    async def aclose(self):
        self._s.close()
        self._r.close()

sel = CrawlSelection()
sel.add(SelectedCrawlSpec.create(
    CrawlExtraction(formats=FormatsRequest(markdown=MarkdownFormat(Asked(True)))),
    seeds=[RequestSeed(url="https://example.test/warn", label="page")],
    detached=True,
    settings={settings_arg},
))
review = sel.review()
with warnings.catch_warnings(record=True) as heard:
    warnings.simplefilter("always")
    with connect_over(Peer()) as fh:
        outcomes = sel.start(review, fh)
exp = [str(w.message) for w in heard if issubclass(w.category, ExperimentalWarning)]
dep = [str(w.message) for w in heard if issubclass(w.category, DeprecationWarning)]
print(json.dumps({{
    "kinds": [o.kind for o in outcomes],
    "experimental": exp,
    "deprecated": dep,
}}))
"""
    completed = subprocess.run(
        [sys.executable, "-c", script],
        capture_output=True,
        text=True,
        check=True,
        timeout=30,
    )
    return cast("dict[str, object]", json.loads(completed.stdout))


def test_sync_crawl_selection_emits_crawl_start_experimental_warning() -> None:
    """Sync CrawlSelection preserves `crawl.start` ExperimentalWarning via markers."""
    payload = _run_crawl_selection_warning_probe()
    assert payload["kinds"] == ["started"]
    warn_msgs = cast("list[str]", payload["experimental"])
    assert any("`crawl.start`" in msg for msg in warn_msgs)


def test_sync_crawl_selection_emits_deprecated_settings_warning() -> None:
    """Sync CrawlSelection preserves deprecated-Settings DeprecationWarning."""
    payload = _run_crawl_selection_warning_probe('{"sample": {"echo_repeats": 3}}')
    assert payload["kinds"] == ["started"]
    dep_msgs = cast("list[str]", payload["deprecated"])
    assert any("`sample.echo_repeats`" in msg for msg in dep_msgs)


def test_foxhound_pre_send_validation_errors_classify_as_unsent_invalid_input() -> None:
    """Foxhound pre-send errors carry origin marker -> unsent(invalid_input)."""
    # 1. `label_unhandled`
    unhandled_crawl = Crawl()
    unhandled_crawl.label("unhandled")
    with pytest.raises(LabelUnhandledError) as unhandled_exc:
        check_startable(
            unhandled_crawl,
            [RequestSeed(url="https://example.test/", label="unhandled")],
        )
    assert is_local_validation_error(unhandled_exc.value) is True
    assert classify_start_error(
        unhandled_exc.value, dispatched=False, cancelled=False
    ) == ("unsent", UnsentReason.invalid_input())

    # 2. `label_unknown`
    handled_crawl = _sync_crawl()
    with pytest.raises(LabelUnknownError) as unknown_exc:
        check_startable(
            handled_crawl,
            [RequestSeed(url="https://example.test/", label="missing")],
        )
    assert is_local_validation_error(unknown_exc.value) is True
    assert classify_start_error(
        unknown_exc.value, dispatched=False, cancelled=False
    ) == ("unsent", UnsentReason.invalid_input())

    # 3. `crawl_not_importable` (both code-free and local-scope Crawl)
    with pytest.raises(CrawlNotImportableError) as code_free_exc:
        prepare_workers(None, 2)
    assert is_local_validation_error(code_free_exc.value) is True
    assert classify_start_error(
        code_free_exc.value, dispatched=False, cancelled=False
    ) == ("unsent", UnsentReason.invalid_input())

    with pytest.raises(CrawlNotImportableError) as local_exc:
        prepare_workers(handled_crawl, 2)
    assert is_local_validation_error(local_exc.value) is True
    assert classify_start_error(local_exc.value, dispatched=False, cancelled=False) == (
        "unsent",
        UnsentReason.invalid_input(),
    )

    # 4. Post-read record decode (`read_record`) is NOT marked as pre-send validation.
    class _Item(BaseModel):
        count: int

    schema_crawl = Crawl()
    items = schema_crawl.dataset("items", schema=_Item)
    bad_record = DatasetRecord[object].model_construct(
        number=1,
        value={"count": "not-an-int"},
    )
    with pytest.raises(RecordInvalidError) as read_exc:
        read_record(items, bad_record)
    assert is_local_validation_error(read_exc.value) is False

    # 5. Throwing Seed Payload schema validator -> pre-send `unsent(invalid_input)`,
    #    while post-read Record decode with a throwing validator stays unmarked.
    class _ThrowingPayload(BaseModel):
        value: str

        @field_validator("value")
        @classmethod
        def _explode(cls, value: str) -> str:
            message = f"validator bug on {value}"
            raise RuntimeError(message)

    payload_crawl = Crawl()
    payload_label = payload_crawl.label("payload_page", payload=_ThrowingPayload)
    with pytest.raises(SchemaValidatorFailedError) as payload_exc:
        seed(
            "https://example.test/seed",
            payload_label,
            payload=_ThrowingPayload.model_construct(value="boom"),
        )
    assert is_local_validation_error(payload_exc.value) is True
    assert classify_start_error(
        payload_exc.value, dispatched=False, cancelled=False
    ) == ("unsent", UnsentReason.invalid_input())

    throwing_items = payload_crawl.dataset("throwing_items", schema=_ThrowingPayload)
    raw_throwing = DatasetRecord[object].model_construct(
        number=1,
        value={"value": "boom"},
    )
    with pytest.raises(SchemaValidatorFailedError) as decode_exc:
        read_record(throwing_items, raw_throwing)
    assert is_local_validation_error(decode_exc.value) is False
    assert classify_start_error(
        decode_exc.value, dispatched=False, cancelled=False
    ) == ("uncertain", None)

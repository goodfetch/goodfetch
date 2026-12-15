"""Foxhound's testing kit (ADRs 0069, 0090 and 0105).

Where the main types live (ADR 0117): `goodfetch_collie` holds
`AsyncCollie` and the sync `Collie`; the Collie client package,
`goodfetch_collie_client`, holds `AsyncRun` and `Run`, `AsyncSession` and
`Session`, `AsyncPage` and `Page`, `AsyncLocator` and `Locator`;
`goodfetch_foxhound` holds `AsyncFoxhound` and `Foxhound`, `Crawl`,
`Label`, `Dataset` and `CrawlContext`.

`AsyncTestEngine` and `TestEngine` start a real Foxhound engine for a test, an
Attached engine in a temporary Goodfetch home with empty replay by default,
whose connection is an `AsyncFoxhound` or a `Foxhound`, plus `run_handler` to
unit-test one Label's handler on a saved document or Response recording.
`async_connect_over` and `connect_over` open Foxhound's Connection over a
transport the test holds, such as the Scripted engine's in-memory player, so a
program's tests run its code with no engine process. Importing it reads,
patches and logs nothing (ADR 0078). `goodfetch_collie.testing` and
TypeScript's `@goodfetch/foxhound/testing` are its twins.
"""

from __future__ import annotations

import base64
import functools
import os
from dataclasses import dataclass
from pathlib import Path
from typing import TYPE_CHECKING, Any, TypeAlias, TypeVar, cast

import anyio
import anyio.to_thread
from goodfetch_collie_client.connection import closed_error, prepare_recording_sync
from goodfetch_collie_client.generated.errors import ValueInvalidError
from goodfetch_collie_client.generated.models import (
    Recording,
    RecordingMode,
    RunUsage,
    SecretHeader,
)
from goodfetch_collie_client.portal import LoopStopped
from goodfetch_collie_client.settings import settings_on_wire
from goodfetch_collie_client.testing import (
    ReconciliationAnswer,
    TestEngineOptions,
    fake_error,
    make_home,
    parts_of,
    reconcile_run_effect,
    remove_home,
)
from pydantic import BaseModel

from goodfetch_foxhound._internal import foxhound_internals
from goodfetch_foxhound.crawl import (
    AsyncCrawl,
    Crawl,
    Dataset,
    Label,
    dataset_unknown_error,
    encode_handler_payload,
    parse_staged_record,
    run_handler_declaration,
    run_hook_declaration,
)
from goodfetch_foxhound.foxhound import (
    AsyncFoxhound,
    Foxhound,
    async_connect_over,
    connect_over,
)
from goodfetch_foxhound.generated.connection import FOXHOUND_ENGINE_PATH_VARIABLE
from goodfetch_foxhound.generated.models import (
    AttemptEffect,
    AttemptEnd,
    AttemptEnd1,
    AttemptEnd2,
    AttemptEnd3,
    AttemptEnd4,
    AttemptEnd5,
    AttemptEnd6,
    AttemptEnd7,
    AttemptEndError,
    AttemptError,
    CrawlRunHandlerParams,
    CrawlRunHandlerResult,
    CrawlRunHookParams,
    CrawlRunHookResult,
    HookEnd,
    HookEnd1,
    HookEnd2,
    HookEnd3,
    HookEnd4,
    HookEnd5,
    HookEnd6,
    HookEnd7,
    HookEnd8,
    HttpBody,
    HttpMethod,
    PriorEffectAnswer,
    StagedEnqueue,
    StagedKeyValueWrite,
    StagedSeed,
)
from goodfetch_foxhound.generated.models import (
    SavedResponse as WireSavedResponse,
)

if TYPE_CHECKING:
    from collections.abc import Generator, Mapping
    from typing import Self, Unpack

    from goodfetch_foxhound.generated.open_values import (
        CrawlHookStage,
        FetchTier,
    )
    from goodfetch_foxhound.generated.settings import CrawlSettings, FoxhoundSettings

__all__ = [
    "AsyncTestEngine",
    "AttemptEffect",
    "AttemptEnd",
    "AttemptEndError",
    "AttemptResult",
    "HookEnd",
    "HookResult",
    "PriorEffectAnswer",
    "ReconciliationAnswer",
    "SavedResponse",
    "StagedEnqueue",
    "StagedKeyValueWrite",
    "StagedSeed",
    "StartingTestEngine",
    "TestEngine",
    "TestEngineOptions",
    "async_connect_over",
    "connect_over",
    "fake_error",
]

R = TypeVar("R")

AttemptEndValue: TypeAlias = (
    AttemptEnd1
    | AttemptEnd2
    | AttemptEnd3
    | AttemptEnd4
    | AttemptEnd5
    | AttemptEnd6
    | AttemptEnd7
)

HookEndValue: TypeAlias = (
    HookEnd1
    | HookEnd2
    | HookEnd3
    | HookEnd4
    | HookEnd5
    | HookEnd6
    | HookEnd7
    | HookEnd8
)


@dataclass(frozen=True)
class SavedResponse:
    """A saved HTTP response handed to `run_handler` (ADR 0105).

    Either inline (`status`, `headers`, `content_type`, `body` as `str` or
    `bytes`), or read from a file on the program's machine (`path`).
    """

    status: int = 200
    """HTTP status code; 200 when omitted."""
    headers: Mapping[str, str] | None = None
    """Response headers as name-value pairs."""
    content_type: str | None = None
    """Convenience `Content-Type` header value when not already in `headers`."""
    body: str | bytes | None = None
    """Inline response body text or raw bytes."""
    path: str | os.PathLike[str] | None = None
    """Path to a saved document file on the program's machine."""


class AttemptResult:
    """What `run_handler` returns: how the attempt ended and what it staged."""

    def __init__(
        self,
        raw: CrawlRunHandlerResult,
        datasets: Mapping[str, Dataset[Any]],
    ) -> None:
        """Wraps a `crawl.run_handler` wire result and parses staged Records."""
        self._ended: AttemptEndValue = raw.ended.root
        self._tier: FetchTier = raw.tier
        self._enqueued: list[StagedEnqueue] = list(raw.enqueued or [])
        self._seeds: list[StagedSeed] = list(raw.seeds or [])
        self._key_value_writes: list[StagedKeyValueWrite] = list(
            raw.key_value_writes or []
        )
        self._effects: list[AttemptEffect] = list(raw.effects or [])
        self._usage: RunUsage = raw.usage
        self._declared: tuple[str, ...] = tuple(datasets.keys())
        raw_records = raw.records or {}
        self._records: dict[Dataset[Any], list[Any]] = {}
        for name, dataset in datasets.items():
            items = raw_records.get(name, [])
            self._records[dataset] = [
                parse_staged_record(dataset, item, index)
                for index, item in enumerate(items)
            ]

    @property
    def ended(self) -> AttemptEndValue:
        """How the attempt ended (`returned`, `skipped`, `retry_requested`, etc.)."""
        return self._ended

    @property
    def tier(self) -> FetchTier:
        """The fetch tier the attempt ran on."""
        return self._tier

    def records(self, dataset: Dataset[R]) -> list[R]:
        """Records staged into `dataset`, parsed by its schema even if ended early."""
        items = self._records.get(dataset)
        if items is None:
            raise dataset_unknown_error(dataset, self._declared)
        return list(cast("list[R]", items))

    @property
    def enqueued(self) -> list[StagedEnqueue]:
        """Every enqueue and `enqueue_links` answer recorded during the attempt."""
        return list(self._enqueued)

    @property
    def seeds(self) -> list[StagedSeed]:
        """Every live seed (`add_seed`/`add_seeds`) answer recorded."""
        return list(self._seeds)

    @property
    def key_value_writes(self) -> list[StagedKeyValueWrite]:
        """Every Key-value store write staged during the attempt."""
        return list(self._key_value_writes)

    @property
    def effects(self) -> list[AttemptEffect]:
        """Every Effect declared during the attempt."""
        return list(self._effects)

    @property
    def usage(self) -> RunUsage:
        """Resource and model usage of the attempt's Run."""
        return self._usage


class HookResult:
    """What `run_hook` returns: how the Hook ended, change, stage, tier and usage."""

    def __init__(self, raw: CrawlRunHookResult) -> None:
        """Wraps a `crawl.run_hook` wire result."""
        self._ended: HookEndValue = raw.ended.root
        self._stage: CrawlHookStage = raw.stage
        self._tier: FetchTier = raw.tier
        self._usage: RunUsage = raw.usage

    @property
    def ended(self) -> HookEndValue:
        """How the Hook ended (`answered`, `skipped`, `blocked`, `failed`, etc.)."""
        return self._ended

    @property
    def stage(self) -> CrawlHookStage:
        """The stage the Hook ran at."""
        return self._stage

    @property
    def tier(self) -> FetchTier:
        """The fetch tier the Hook ran on."""
        return self._tier

    @property
    def usage(self) -> RunUsage:
        """Resource and model usage of the ephemeral Run."""
        return self._usage


class AsyncTestEngine:
    """A real Foxhound engine for a test, in the async API (ADR 0105).

    An Attached engine in a temporary Goodfetch home, removed when it closes,
    with a cleared environment, `egress.offline` on, short durations, empty
    recording replay by default and no project file unless the test names one.
    Opened by `start()`; `async with` closes it.
    """

    __test__ = False
    """Not a test class, though a test module imports it: pytest never collects it."""

    def __init__(self, connection: AsyncFoxhound, home: str) -> None:
        """Takes the open connection and the temporary home it removes on close."""
        self._connection = connection
        self._home = home

    @staticmethod
    def start(**options: Unpack[TestEngineOptions]) -> StartingTestEngine:
        """Starts a Foxhound test engine: await it, or open it with `async with`.

        It raises what `AsyncFoxhound.connect()` raises, such as
        `setting_invalid` for a project file that is not there, leaving no
        temporary home behind.
        """
        return StartingTestEngine(options)

    @property
    def connection(self) -> AsyncFoxhound:
        """The connection to the engine, on which the code under test runs unchanged."""
        return self._connection

    async def reconcile(
        self, run_id: str, key: str, answer: ReconciliationAnswer
    ) -> None:
        """Answers (`happened` or `did_not_happen`) an uncertain Effect.

        Exists in the testing kit only (ADRs 0029 and 0106).
        """
        await anyio.to_thread.run_sync(
            reconcile_run_effect,
            self._home,
            self._connection.engine.version,
            run_id,
            key,
            answer,
        )

    async def run_handler(
        self,
        crawl: AsyncCrawl,
        label: Label[Any],
        *,
        url: str,
        payload: object = None,
        response: SavedResponse | WireSavedResponse | None = None,
        recording: str | os.PathLike[str] | None = None,
        tier: FetchTier | None = None,
        attempt: int | None = None,
        depth: int | None = None,
        effects: Mapping[str, PriorEffectAnswer] | None = None,
        settings: CrawlSettings | None = None,
    ) -> AttemptResult:
        """Runs `label`'s handler as `crawl` wired it on one saved document.

        Runs one Label's handler as the crawl wired it on one saved document or
        Response recording, in a Run of its own with one attempt, no Frontier,
        no Hooks, no commit and no fetch (ADR 0105). Applies ADR 0093's status
        rules and Label tier rules, serves `crawl_request.handle` to the calling
        Connection, and returns how the attempt ended together with every
        Record, enqueue, seed, Key-value store write, Effect and Usage the
        attempt staged, kept even when it ended early.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        params, dataset_handles = await anyio.to_thread.run_sync(
            functools.partial(
                _build_run_handler_params,
                crawl,
                label,
                url=url,
                payload=payload,
                response=response,
                recording=recording,
                tier=tier,
                attempt=attempt,
                depth=depth,
                effects=effects,
                settings=settings,
            )
        )
        raw = await foxhound_internals(self._connection).crawls.run_handler(
            crawl, params
        )
        return AttemptResult(raw, dataset_handles)

    async def run_hook(
        self,
        crawl: AsyncCrawl,
        name: str,
        *,
        url: str,
        label: Label[Any] | None = None,
        payload: object = None,
        attempt: int | None = None,
        depth: int | None = None,
        method: HttpMethod | None = None,
        headers: Mapping[str, str] | None = None,
        body: str | bytes | HttpBody | None = None,
        secret_headers: Mapping[str, SecretHeader] | None = None,
        tier: FetchTier | None = None,
        previous_error: AttemptError | None = None,
        response: SavedResponse | WireSavedResponse | None = None,
        recording: str | os.PathLike[str] | None = None,
        dataset: Dataset[Any] | None = None,
        record: object = None,
        settings: CrawlSettings | None = None,
    ) -> HookResult:
        """Builds one Hook's stage context, runs it by `name`, and returns how it ended.

        Builds one Hook's stage context from its input (request fields, `tier`,
        `previous_error`, `response`, `recording`, and `dataset` with `record`
        for the Record stage), serves one `crawl_hook.handle` call to the
        calling Connection in an ephemeral Run, and returns how the Hook ended
        (`answered` with its change, `skipped`, `retry_requested`, `dropped`,
        `rejected`, `blocked`, or `failed`). An unknown Hook name fails with
        `hook_unknown` naming the closest (ADRs 0104 and 0105).

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        params = await anyio.to_thread.run_sync(
            functools.partial(
                _build_run_hook_params,
                crawl,
                name,
                url=url,
                label=label,
                payload=payload,
                attempt=attempt,
                depth=depth,
                method=method,
                headers=headers,
                body=body,
                secret_headers=secret_headers,
                tier=tier,
                previous_error=previous_error,
                response=response,
                recording=recording,
                dataset=dataset,
                record=record,
                settings=settings,
            )
        )
        raw = await foxhound_internals(self._connection).crawls.run_hook(crawl, params)
        return HookResult(raw)

    async def close(self) -> None:
        """Closes the connection, then removes the temporary Goodfetch home.

        The home is removed even when closing the connection raises.
        """
        try:
            await self._connection.close()
        finally:
            with anyio.CancelScope(shield=True):
                await anyio.to_thread.run_sync(remove_home, self._home)

    async def __aenter__(self) -> Self:
        """The test engine, for an `async with` block that closes it."""
        return self

    async def __aexit__(self, *_: object) -> None:
        """Closes the test engine."""
        await self.close()


class StartingTestEngine:
    """An `AsyncTestEngine` being started: await it, or open it with `async with`."""

    def __init__(self, options: TestEngineOptions) -> None:
        """Takes the options it starts the engine with, once awaited or entered."""
        self._options = options
        self._engine: AsyncTestEngine | None = None

    def __await__(self) -> Generator[object, None, AsyncTestEngine]:
        """Starts the test engine."""
        return self._start().__await__()

    async def __aenter__(self) -> AsyncTestEngine:
        """Starts the test engine for an `async with` block."""
        self._engine = await self._start()
        return self._engine

    async def __aexit__(self, *_: object) -> None:
        """Closes the test engine the block started."""
        if self._engine is not None:
            await self._engine.close()

    async def _start(self) -> AsyncTestEngine:
        home = await anyio.to_thread.run_sync(make_home)
        parts = parts_of(self._options, home, FOXHOUND_ENGINE_PATH_VARIABLE)
        try:
            connection = await AsyncFoxhound.connect(
                env=parts.env,
                engine="attached",
                settings=cast("FoxhoundSettings", parts.settings),
                project=parts.project,
            )
            foxhound_internals(connection).connection.enable_empty_replay_by_default()
        except BaseException:
            with anyio.CancelScope(shield=True):
                await anyio.to_thread.run_sync(remove_home, home)
            raise
        return AsyncTestEngine(connection, home)


class TestEngine:
    """A real Foxhound engine for a test, in the sync API, as `AsyncTestEngine` is.

    Opened by `start()`; `with` closes it.
    """

    __test__ = False
    """Not a test class, though a test module imports it: pytest never collects it."""

    def __init__(self, connection: Foxhound, home: str) -> None:
        """Takes the open connection and the temporary home it removes on close."""
        self._connection = connection
        self._home = home

    @staticmethod
    def start(**options: Unpack[TestEngineOptions]) -> TestEngine:
        """Starts a Foxhound test engine, as `AsyncTestEngine.start()` does."""
        home = make_home()
        parts = parts_of(options, home, FOXHOUND_ENGINE_PATH_VARIABLE)
        try:
            connection = Foxhound.connect(
                env=parts.env,
                engine="attached",
                settings=cast("FoxhoundSettings", parts.settings),
                project=parts.project,
            )
            foxhound_internals(connection).connection.enable_empty_replay_by_default()
        except BaseException:
            remove_home(home)
            raise
        return TestEngine(connection, home)

    @property
    def connection(self) -> Foxhound:
        """The connection to the engine, on which the code under test runs unchanged."""
        return self._connection

    def reconcile(self, run_id: str, key: str, answer: ReconciliationAnswer) -> None:
        """Answers (`happened` or `did_not_happen`) an uncertain Effect.

        Exists in the testing kit only (ADRs 0029 and 0106).
        """
        reconcile_run_effect(
            self._home,
            self._connection.engine.version,
            run_id,
            key,
            answer,
        )

    def run_handler(
        self,
        crawl: Crawl,
        label: Label[Any],
        *,
        url: str,
        payload: object = None,
        response: SavedResponse | WireSavedResponse | None = None,
        recording: str | os.PathLike[str] | None = None,
        tier: FetchTier | None = None,
        attempt: int | None = None,
        depth: int | None = None,
        effects: Mapping[str, PriorEffectAnswer] | None = None,
        settings: CrawlSettings | None = None,
    ) -> AttemptResult:
        """Runs `label`'s handler as `crawl` wired it on one saved document.

        Runs one Label's handler as the crawl wired it on one saved document or
        Response recording, in a Run of its own with one attempt, no Frontier,
        no Hooks, no commit and no fetch (ADR 0105). Applies ADR 0093's status
        rules and Label tier rules, serves `crawl_request.handle` to the calling
        Connection, and returns how the attempt ended together with every
        Record, enqueue, seed, Key-value store write, Effect and Usage the
        attempt staged, kept even when it ended early.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        params, dataset_handles = _build_run_handler_params(
            crawl,
            label,
            url=url,
            payload=payload,
            response=response,
            recording=recording,
            tier=tier,
            attempt=attempt,
            depth=depth,
            effects=effects,
            settings=settings,
        )
        internals = foxhound_internals(self._connection)
        loop = internals.loop
        if loop is None:
            msg = "sync Foxhound connection missing private loop"
            raise RuntimeError(msg)
        running = functools.partial(
            internals.crawls.run_handler,
            crawl,
            params,
            loop=loop,
        )
        try:
            raw = loop.call(running)
        except LoopStopped:
            raise closed_error("crawl.run_handler") from None
        return AttemptResult(raw, dataset_handles)

    def run_hook(
        self,
        crawl: Crawl,
        name: str,
        *,
        url: str,
        label: Label[Any] | None = None,
        payload: object = None,
        attempt: int | None = None,
        depth: int | None = None,
        method: HttpMethod | None = None,
        headers: Mapping[str, str] | None = None,
        body: str | bytes | HttpBody | None = None,
        secret_headers: Mapping[str, SecretHeader] | None = None,
        tier: FetchTier | None = None,
        previous_error: AttemptError | None = None,
        response: SavedResponse | WireSavedResponse | None = None,
        recording: str | os.PathLike[str] | None = None,
        dataset: Dataset[Any] | None = None,
        record: object = None,
        settings: CrawlSettings | None = None,
    ) -> HookResult:
        """Builds one Hook's stage context, runs it by `name`, and returns how it ended.

        Builds one Hook's stage context from its input (request fields, `tier`,
        `previous_error`, `response`, `recording`, and `dataset` with `record`
        for the Record stage), serves one `crawl_hook.handle` call to the
        calling Connection in an ephemeral Run, and returns how the Hook ended
        (`answered` with its change, `skipped`, `retry_requested`, `dropped`,
        `rejected`, `blocked`, or `failed`). An unknown Hook name fails with
        `hook_unknown` naming the closest (ADRs 0104 and 0105).

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        params = _build_run_hook_params(
            crawl,
            name,
            url=url,
            label=label,
            payload=payload,
            attempt=attempt,
            depth=depth,
            method=method,
            headers=headers,
            body=body,
            secret_headers=secret_headers,
            tier=tier,
            previous_error=previous_error,
            response=response,
            recording=recording,
            dataset=dataset,
            record=record,
            settings=settings,
        )
        internals = foxhound_internals(self._connection)
        loop = internals.loop
        if loop is None:
            msg = "sync Foxhound connection missing private loop"
            raise RuntimeError(msg)
        running = functools.partial(
            internals.crawls.run_hook,
            crawl,
            params,
            loop=loop,
        )
        try:
            raw = loop.call(running)
        except LoopStopped:
            raise closed_error("crawl.run_hook") from None
        return HookResult(raw)

    def close(self) -> None:
        """Closes the connection, then removes the temporary Goodfetch home.

        The home is removed even when closing the connection raises.
        """
        try:
            self._connection.close()
        finally:
            remove_home(self._home)

    def __enter__(self) -> Self:
        """The test engine, for a `with` block that closes it."""
        return self

    def __exit__(self, *_: object) -> None:
        """Closes the test engine."""
        self.close()


def _build_run_handler_params(
    crawl: AsyncCrawl | Crawl,
    label: Label[Any],
    *,
    url: str,
    payload: object,
    response: SavedResponse | WireSavedResponse | None,
    recording: str | os.PathLike[str] | None,
    tier: FetchTier | None,
    attempt: int | None,
    depth: int | None,
    effects: Mapping[str, PriorEffectAnswer] | None,
    settings: CrawlSettings | None,
) -> tuple[CrawlRunHandlerParams, dict[str, Dataset[Any]]]:
    label_name, labels, datasets, dataset_handles = run_handler_declaration(
        crawl, label
    )
    encoded_payload = encode_handler_payload(label, label_name, payload)
    wire_response = None if response is None else _prepare_saved_response(response)
    recording_input = (
        None
        if recording is None
        else Recording(mode=RecordingMode.replay, path=os.fspath(recording))
    )
    wire_recording, recording_bytes = prepare_recording_sync(
        recording_input, default_empty_replay=True
    )
    fields: dict[str, Any] = {
        "labels": labels,
        "datasets": datasets,
        "label": label_name,
        "url": url,
    }
    if wire_recording is not None:
        fields["recording"] = wire_recording
    if recording_bytes is not None:
        fields["recording_bytes"] = recording_bytes
    if encoded_payload is not None:
        fields["payload"] = encoded_payload
    if wire_response is not None:
        fields["response"] = wire_response
    if tier is not None:
        fields["tier"] = tier
    if attempt is not None:
        fields["attempt"] = attempt
    if depth is not None:
        fields["depth"] = depth
    if effects:
        fields["effects"] = dict(effects)
    if settings is not None:
        fields["settings"] = settings_on_wire(settings)
    return CrawlRunHandlerParams.model_construct(None, **fields), dataset_handles


def _build_run_hook_params(
    crawl: AsyncCrawl | Crawl,
    name: str,
    *,
    url: str,
    label: Label[Any] | None,
    payload: object,
    attempt: int | None,
    depth: int | None,
    method: HttpMethod | None,
    headers: Mapping[str, str] | None,
    body: str | bytes | HttpBody | None,
    secret_headers: Mapping[str, SecretHeader] | None,
    tier: FetchTier | None,
    previous_error: AttemptError | None,
    response: SavedResponse | WireSavedResponse | None,
    recording: str | os.PathLike[str] | None,
    dataset: Dataset[Any] | None,
    record: object,
    settings: CrawlSettings | None,
) -> CrawlRunHookParams:
    (
        resolved_label,
        label_name,
        dataset_name,
        labels,
        datasets,
        hooks,
        _,
    ) = run_hook_declaration(crawl, name, label, dataset)
    encoded_payload = encode_handler_payload(resolved_label, label_name, payload)
    wire_response = None if response is None else _prepare_saved_response(response)
    recording_input = (
        None
        if recording is None
        else Recording(mode=RecordingMode.replay, path=os.fspath(recording))
    )
    wire_recording, recording_bytes = prepare_recording_sync(
        recording_input, default_empty_replay=True
    )
    fields: dict[str, Any] = {
        "labels": labels,
        "datasets": datasets,
        "hooks": hooks,
        "hook": name,
        "label": label_name,
        "url": url,
    }
    if wire_recording is not None:
        fields["recording"] = wire_recording
    if recording_bytes is not None:
        fields["recording_bytes"] = recording_bytes
    if encoded_payload is not None:
        fields["payload"] = encoded_payload
    if attempt is not None:
        fields["attempt"] = attempt
    if depth is not None:
        fields["depth"] = depth
    if method is not None:
        fields["method"] = method
    if headers:
        fields["headers"] = dict(headers)
    if body is not None:
        fields["body"] = _prepare_hook_body(body)
    if secret_headers:
        fields["secret_headers"] = dict(secret_headers)
    if tier is not None:
        fields["tier"] = tier
    if previous_error is not None:
        fields["previous_error"] = previous_error
    if wire_response is not None:
        fields["response"] = wire_response
    if dataset_name is not None:
        fields["dataset"] = dataset_name
    if record is not None:
        if isinstance(record, BaseModel):
            fields["record"] = record.model_dump(mode="json", by_alias=True)
        elif isinstance(record, dict):
            fields["record"] = dict(cast("dict[str, Any]", record))
        else:
            raise ValueInvalidError(
                "`record` must be a dict or Pydantic model.",
                details={"field": "record", "hook": name},
            )
    if settings is not None:
        fields["settings"] = settings_on_wire(settings)
    return CrawlRunHookParams.model_construct(None, **fields)


def _prepare_hook_body(body: str | bytes | HttpBody) -> HttpBody:
    if isinstance(body, HttpBody):
        return body
    raw = body.encode("utf-8") if isinstance(body, str) else body
    return HttpBody(base64.b64encode(raw).decode("ascii"))


def _prepare_saved_response(
    saved: SavedResponse | WireSavedResponse,
) -> WireSavedResponse:
    if isinstance(saved, WireSavedResponse):
        return saved
    kwargs: dict[str, Any] = {"status": saved.status}
    headers = dict(saved.headers) if saved.headers else None
    if headers is not None:
        kwargs["headers"] = headers
    if saved.path is not None:
        file_path = Path(os.fspath(saved.path))
        try:
            raw_bytes = file_path.read_bytes()
        except OSError as error:
            raise ValueInvalidError(
                f"Could not read saved document `{file_path}`: {error}",
                details={"path": str(file_path), "reason": str(error)},
            ) from error
        content_type = saved.content_type
        if content_type is None and not _has_content_type_header(headers):
            content_type = _inferred_content_type(file_path)
        if content_type is not None:
            kwargs["content_type"] = content_type
        kwargs["body_base64"] = base64.b64encode(raw_bytes).decode("ascii")
        return WireSavedResponse(**kwargs)
    if saved.content_type is not None:
        kwargs["content_type"] = saved.content_type
    if isinstance(saved.body, bytes):
        kwargs["body_base64"] = base64.b64encode(saved.body).decode("ascii")
    elif saved.body is not None:
        kwargs["body"] = saved.body
    return WireSavedResponse(**kwargs)


def _has_content_type_header(headers: Mapping[str, str] | None) -> bool:
    if not headers:
        return False
    return any(key.lower() == "content-type" for key in headers)


def _inferred_content_type(file_path: Path) -> str | None:
    suffix = file_path.suffix.lower()
    if suffix in {".html", ".htm"}:
        return "text/html; charset=utf-8"
    if suffix == ".json":
        return "application/json; charset=utf-8"
    if suffix == ".xml":
        return "application/xml; charset=utf-8"
    if suffix == ".txt":
        return "text/plain; charset=utf-8"
    return None

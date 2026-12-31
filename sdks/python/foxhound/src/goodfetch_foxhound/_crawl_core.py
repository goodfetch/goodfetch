"""Shared sync/async crawl core for `goodfetch_foxhound` (#5131).

Owns crawl declaration state and weak-key registries, Payload and Record
codecs and validation, seed/request/link wire parameter builders, push staging
and `RecordInvalidError` position reconciliation, Hook result encoding,
attempt/Hook endings, shared decorator attachment, and non-I/O base classes
for `AsyncCrawl`/`Crawl`, `AsyncCrawlContext`/`CrawlContext`,
`AsyncAttemptRun`/`AttemptRun`, and the four Hook context pairs.
"""

from __future__ import annotations

import base64
import inspect
import json
import re
import threading
import weakref
from collections.abc import Mapping
from dataclasses import asdict, dataclass, field, is_dataclass
from typing import (
    TYPE_CHECKING,
    Any,
    Generic,
    Literal,
    NoReturn,
    Protocol,
    TypeAlias,
    TypedDict,
    TypeVar,
    cast,
    final,
    overload,
)

from goodfetch_collie_client._runtime import edit_distance
from goodfetch_collie_client.generated.errors import (
    HookDuplicateError,
    ValueInvalidError,
)
from goodfetch_collie_client.generated.models import (
    KeyValueStoreAttempt,
    SecretHeader,
    SecretHeader1,
    SecretHeader2,
    UrlMatcher,
)
from goodfetch_collie_client.generated.models import Locator as LocatorId
from goodfetch_collie_client.goodfetch_error import mark_local_validation
from goodfetch_collie_client.handle import NotGiven, timeout_of
from goodfetch_collie_client.json_values import non_json
from goodfetch_collie_client.raw_call import carried_id
from goodfetch_collie_client.schema import (
    SchemaCodec,
    SchemaRejectedError,
    ValueNotJSONError,
    schema_codec,
)
from goodfetch_collie_client.settings import settings_on_wire
from goodfetch_collie_client.url_pattern import link_pattern_on_wire
from pydantic import BaseModel

from goodfetch_foxhound.generated.errors import (
    AttemptEndedError,
    DatasetDuplicateError,
    DatasetKeyInvalidError,
    DatasetUnknownError,
    HookIneffectiveError,
    HookUnknownError,
    LabelDuplicateError,
    LabelUnhandledError,
    LabelUnknownError,
    PayloadInvalidError,
    RecordInvalidError,
    RetryRequestedError,
)
from goodfetch_foxhound.generated.models import (
    AttemptError,
    CrawlHookDeclaration,
    CrawlRequestEnqueueLinksParams,
    CrawlRequestEnqueueParams,
    CrawlRequestKeptResponseParams,
    CrawlRequestKeptResponsesParams,
    CrawlRequestLinksParams,
    CrawlRequestPushParams,
    DatasetDeclaration,
    InvalidRecord,
    LabelDeclaration,
    RecordIssue,
    RequestSeed,
    SitemapSeed,
    SyndicationSeed,
)
from goodfetch_foxhound.generated.models import (
    DatasetRecord as WireDatasetRecord,
)

if TYPE_CHECKING:
    from collections.abc import (
        AsyncIterable,
        Awaitable,
        Callable,
        Iterable,
        Sequence,
    )
    from datetime import timedelta

    from goodfetch_collie_client.generated.handles import AsyncLocator, Locator
    from goodfetch_collie_client.generated.models import PageId
    from goodfetch_collie_client.json_values import JSONObject, JSONValue
    from goodfetch_collie_client.schema import JSONSchema
    from goodfetch_collie_client.sequence import AsyncSequence
    from goodfetch_collie_client.sequence import Sequence as ReadSequence

    from goodfetch_foxhound.crawl import AsyncCrawl, Crawl
    from goodfetch_foxhound.generated.models import (
        Enqueued,
        RejectedRecord,
    )
    from goodfetch_foxhound.generated.open_values import (
        BlockCause,
        CrawlHookStage,
        FetchTier,
    )
    from goodfetch_foxhound.generated.settings import LabelSettings

P = TypeVar("P")
R = TypeVar("R")
M = TypeVar("M", bound=BaseModel)
_HandlerFn = TypeVar("_HandlerFn", bound="Callable[..., object]")

LinkPattern: TypeAlias = str | re.Pattern[str] | UrlMatcher
"""A crawl's URL pattern (ADRs 0081, 0117 and 0120).

Either a glob string (such as `"**/products/**"`), a compiled `re.Pattern[str]`
translated into the engine's `regex` crate syntax, or an explicit `UrlMatcher`.
"""


@final
class Label(Generic[P]):
    """A kind of page a crawl handles (ADR 0093).

    Each request names one, and the handler attached to it handles its
    pages. `P` is the type of the Payload its requests carry: a Pydantic
    model, a JSON object for a hand-written JSON Schema, or `None` for a
    Label without one. `crawl.label` declares one; a program never
    constructs one.
    """

    def __init__(self, name: str) -> None:
        """Takes its name."""
        self._name = name

    @property
    def name(self) -> str:
        """The name the Label was declared with, unique in its crawl."""
        return self._name


@final
class Dataset(Generic[R]):
    """A named collection of Records a crawl's handlers push (ADR 0103).

    `R` is the type of each Record: a Pydantic model, or a JSON object
    without a schema or for a hand-written one. `crawl.dataset` declares
    one; a program never constructs one.
    """

    def __init__(self, name: str) -> None:
        """Takes its name."""
        self._name = name

    @property
    def name(self) -> str:
        """The name the Dataset was declared with, unique in its crawl."""
        return self._name


class DatasetRecord(WireDatasetRecord, Generic[R]):
    """A committed Record of a Dataset read back (ADR 0103).

    Its number, when and by which crawl request it was committed, and its
    value, of its Dataset's own type `R`: a Dataset declared with a model
    reads each value parsed by it, each field the model does not declare
    kept in its `model_extra`, a nested model's included (G3); one without
    a schema, or with a hand-written one, reads the JSON as it was pushed.
    """

    value: R
    """The Record, of its Dataset's own type."""


def _empty_headers() -> dict[str, str]:
    """An empty header map for a `CrawlRequest` without extra headers."""
    return {}


@final
@dataclass(frozen=True)
class CrawlRequest(Generic[P]):
    """The crawl request a handler's attempt handles: one work item (ADR 0093).

    `payload` is typed by its Label, `None` for a Label without one.
    """

    id: str
    """Its crawl request's ID."""
    url: str
    """The URL it was admitted at."""
    label: str
    """The name of its Label."""
    method: str
    """Its HTTP method, `GET` unless its enqueue named another."""
    payload: P
    """The Payload its program attached, typed by its Label."""
    headers: Mapping[str, str] = field(default_factory=_empty_headers)
    """Extra request headers carried from its seed or enqueue (ADR 0093)."""
    depth: int = 0
    """Its crawl depth: `0` for a seed, `parent + 1` for a child (ADR 0093)."""
    attempt: int = 1
    """Which attempt this is, from `1` (ADR 0093)."""
    body: bytes | None = None
    """Its HTTP body as enqueued, if any (ADR 0093)."""


class RequestChange(TypedDict, total=False):
    """What a `before_request` Hook returns to change the request (ADRs 0092, 0104)."""

    url: str
    headers: Mapping[str, str | SecretHeader | SecretHeader1 | SecretHeader2 | None]
    secret_headers: Mapping[str, SecretHeader | SecretHeader1 | SecretHeader2]


class ResponseChange(TypedDict, total=False):
    """What an `after_response` Hook returns to replace the response body (ADR 0104)."""

    body: str | bytes


class HookEndedError(Exception):
    """Internal sentinel raised by a Hook's non-returning ending call."""


@dataclass
class HookEnding:
    """Records a Hook's ending call (`skip`, `block`, `retry`, `drop`, `reject`)."""

    wire: dict[str, object] | None = None
    reason: str | None = None
    _closed: bool = False
    _request_id: str = ""
    _lock: threading.Lock = field(default_factory=threading.Lock, repr=False)

    def close(self, request_id: str, reason: str = "returned") -> None:
        """Marks the Hook call finished so later context calls fail `attempt_ended`."""
        with self._lock:
            self._closed = True
            self._request_id = request_id
            if self.reason is None:
                self.reason = reason

    def end(self, wire: dict[str, object], reason: str) -> NoReturn:
        """Records `wire` if not yet ended and aborts Hook execution."""
        with self._lock:
            if self._closed:
                closed_reason = self.reason or "returned"
                raise AttemptEndedError(
                    f"the Hook call for crawl request `{self._request_id}` "
                    "already ended",
                    fix="Make the call before the Hook returns.",
                    details={
                        "crawl_request_id": self._request_id,
                        "reason": closed_reason,
                    },
                )
            if self.wire is None:
                self.wire = wire
                self.reason = reason
        raise HookEndedError


class BeforeRequestContextBase(Generic[P]):
    """Shared fields and ending helpers for `before_request` Hook contexts."""

    def __init__(
        self,
        request: CrawlRequest[P],
        tier: FetchTier | None,
        previous_error: AttemptError | None,
        ending: HookEnding | None = None,
    ) -> None:
        self._request = request
        self._tier = tier
        self._previous_error = previous_error
        self._ending = ending or HookEnding()

    @property
    def request(self) -> CrawlRequest[P]:
        """The crawl request about to be fetched, with its typed Payload."""
        return self._request

    def tier(self) -> FetchTier | None:
        """The fetch tier about to fetch this attempt, when known."""
        return self._tier

    @property
    def previous_error(self) -> AttemptError | None:
        """The error of the attempt before; `None` on the first attempt."""
        return self._previous_error

    def skip(self, message: str) -> NoReturn:
        """Ends the request `skipped` with reason `hook` and `message` (ADR 0104)."""
        self._ending.end({"kind": "skip", "message": message}, "skipped")


class AfterResponseContextBase(Generic[P]):
    """Shared fields and ending helpers for `after_response` Hook contexts."""

    def __init__(
        self,
        request: CrawlRequest[P],
        tier: FetchTier | None,
        ending: HookEnding | None = None,
    ) -> None:
        self._request = request
        self._tier = tier
        self._ending = ending or HookEnding()

    @property
    def request(self) -> CrawlRequest[P]:
        """The crawl request for this attempt, with its typed Payload."""
        return self._request

    def tier(self) -> FetchTier | None:
        """The fetch tier running this attempt, when known."""
        return self._tier

    def block(self, cause: BlockCause, message: str | None = None) -> NoReturn:
        """Ends the attempt `blocked` with `cause` and optional `message` (ADR 0104)."""
        wire: dict[str, object] = {"kind": "block", "cause": cause}
        if message is not None:
            wire["message"] = message
        self._ending.end(wire, "blocked")

    def retry(self, message: str) -> NoReturn:
        """Ends the attempt with `retry_requested` and `message` (ADR 0104)."""
        self._ending.end({"kind": "retry", "message": message}, "retry_requested")


class PageHookContextBase(Generic[P]):
    """Shared fields for page-stage Hook contexts."""

    def __init__(
        self,
        request: CrawlRequest[P],
        tier: FetchTier | None,
        stage: CrawlHookStage,
    ) -> None:
        self._request = request
        self._tier = tier
        self._stage = stage

    @property
    def request(self) -> CrawlRequest[P]:
        """The crawl request for this attempt, with its typed Payload."""
        return self._request

    def tier(self) -> FetchTier | None:
        """The fetch tier running this attempt, when known."""
        return self._tier

    @property
    def stage(self) -> CrawlHookStage:
        """The page Hook stage currently running."""
        return self._stage


class BeforeRecordCommitContextBase(Generic[R]):
    """Shared fields and ending helpers for `before_record_commit` Hook contexts."""

    def __init__(
        self,
        request: CrawlRequest[object],
        dataset: str,
        record: R,
        ending: HookEnding | None = None,
    ) -> None:
        self._request = request
        self._dataset = dataset
        self._record = record
        self._ending = ending or HookEnding()

    @property
    def request(self) -> CrawlRequest[object]:
        """The crawl request whose attempt staged this Record."""
        return self._request

    @property
    def dataset(self) -> str:
        """The name of the Dataset the Record is about to commit into."""
        return self._dataset

    @property
    def record(self) -> R:
        """The Record about to commit, typed by the Hook's Dataset scope."""
        return self._record

    def drop(self, reason: str) -> NoReturn:
        """Drops this Record under `reason`, counted in the report (ADR 0104)."""
        self._ending.end({"kind": "drop", "reason": reason}, "dropped")

    def reject(self, reason: str) -> NoReturn:
        """Rejects this Record under `reason` into the rejection table (ADR 0104)."""
        self._ending.end({"kind": "reject", "reason": reason}, "rejected")


def retry_requested_error(message: str) -> RetryRequestedError:
    """The `retry_requested` error of a handler's `ctx.retry(message)` (ADR 0093)."""
    return RetryRequestedError(
        f"the handler asked to retry its attempt: {message}",
        fix=(
            "The request is retried under `crawl.retry.max`: "
            "raise it for more attempts."
        ),
        details={"message": message},
    )


@dataclass
class AttemptEnding:
    """Records a handler's own `skip`/`retry` or return/failure end (ADR 0093)."""

    kind: Literal["skipped", "retry"] | None = None
    message: str = ""
    reason: str | None = None
    _lock: threading.Lock = field(default_factory=threading.Lock, repr=False)

    def end(
        self,
        kind: Literal["skipped", "retry"],
        message: str,
        attempt_number: int,
        crawl_request_id: str,
    ) -> NoReturn:
        """Records `kind` if the attempt has not ended yet and unwinds the handler."""
        with self._lock:
            first = self.reason is None
            if first:
                self.kind = kind
                self.message = message
                self.reason = "skipped" if kind == "skipped" else "retry_requested"
            reason = self.reason or "ended"
        if first and kind == "retry":
            raise retry_requested_error(message)
        raise _attempt_ended_error(attempt_number, crawl_request_id, reason)

    def finish(self, reason: str) -> None:
        """Marks the attempt ended once the handler returned, failed, or closed."""
        with self._lock:
            if self.reason is None:
                self.reason = reason

    def ensure_running(self, attempt_number: int, crawl_request_id: str) -> None:
        """Raises `AttemptEndedError` once the attempt has ended."""
        with self._lock:
            reason = self.reason
        if reason is not None:
            raise _attempt_ended_error(attempt_number, crawl_request_id, reason)


def _attempt_ended_error(
    attempt_number: int, crawl_request_id: str, reason: str
) -> AttemptEndedError:
    """The `attempt_ended` error of a call on an attempt that already ended."""
    return AttemptEndedError(
        f"the attempt {attempt_number} of the crawl request "
        f"`{crawl_request_id}` already ended ({reason})",
        fix="Make the call before the handler skips, retries or returns.",
        details={"crawl_request_id": crawl_request_id, "reason": reason},
    )


@dataclass(frozen=True)
class HandlerAttempt:
    """A handler's attempt at one work item: its lease, and the params of its calls.

    Both contexts send what it builds, the async one awaiting each call and
    the sync one on its Connection's private loop.
    """

    run_id: str
    """The Run its crawl request belongs to."""
    crawl_request_id: str
    """The crawl request it handles."""
    lease_epoch: int
    """The epoch of its lease, which each of its calls carries."""
    crawl: AsyncCrawl | Crawl
    """The crawl whose handler it runs."""
    page_id: PageId
    """The page it was given, against whose document a relative `enqueue` resolves."""
    attempt_number: int = 1
    """Which attempt this is, from `1`."""
    ending: AttemptEnding = field(default_factory=AttemptEnding)
    """How the handler ended the attempt itself, once it did."""

    def end(self, kind: Literal["skipped", "retry"], message: str) -> NoReturn:
        """Ends the attempt as `kind` and unwinds the handler."""
        self.ending.end(kind, message, self.attempt_number, self.crawl_request_id)

    def ensure_running(self) -> None:
        """Raises `AttemptEndedError` once the handler ended the attempt itself."""
        self.ending.ensure_running(self.attempt_number, self.crawl_request_id)

    def lease(self) -> dict[str, object]:
        """The fields naming its lease, which each of its calls carries."""
        return {
            "run_id": self.run_id,
            "crawl_request_id": self.crawl_request_id,
            "lease_epoch": self.lease_epoch,
        }

    def key_value_store_attempt(self) -> KeyValueStoreAttempt:
        """What names it in each call of its Run's Key-value store."""
        return KeyValueStoreAttempt(
            crawl_request_id=self.crawl_request_id, lease_epoch=self.lease_epoch
        )

    def enqueue_params(
        self, url: str, label: Label[Any], payload: object, options: dict[str, object]
    ) -> CrawlRequestEnqueueParams:
        """`enqueue`'s params: `url` under `label`, with its Payload and options."""
        fields = {
            **self.lease(),
            "page_id": self.page_id,
            "url": url,
            "label": declared_label(self.crawl, label),
            **_payload_field(label, payload),
            **options,
        }
        return CrawlRequestEnqueueParams.model_construct(None, **fields)

    def prepare_enqueue(
        self,
        url: str,
        label: Label[Any],
        payload: object,
        *,
        method: str | None,
        body: bytes | None,
        headers: Mapping[str, str] | None,
        priority: int | None,
        forefront: bool | None,
        key: str | None,
    ) -> CrawlRequestEnqueueParams:
        """Checks attempt liveness and builds `crawl_request.enqueue` params."""
        self.ensure_running()
        options = _request_options(method, body, headers, priority, forefront, key)
        return self.enqueue_params(url, label, payload, options)

    def links_params(self, locator: AsyncLocator | Locator) -> CrawlRequestLinksParams:
        """`crawl_request.links`'s params: the elements `locator` matches."""
        fields = {**self.lease(), "locator": _locator_id(locator)}
        return CrawlRequestLinksParams.model_construct(None, **fields)

    def prepare_links_read(
        self, locator: AsyncLocator | Locator, label: Label[Any]
    ) -> CrawlRequestLinksParams:
        """Checks attempt liveness and label ownership before reading links."""
        self.ensure_running()
        declared_label(self.crawl, label)
        return self.links_params(locator)

    def enqueue_links_params(
        self,
        locator: AsyncLocator | Locator,
        label: Label[Any],
        payload: object,
        options: dict[str, object],
        answers: Sequence[object] | None = None,
    ) -> CrawlRequestEnqueueLinksParams:
        """`enqueue_links`'s params: the links `locator` matches, under `label`."""
        name = declared_label(self.crawl, label)
        payloads = (
            _payload_field(label, payload)
            if answers is None
            else {"payloads": [_link_payload(label, answer) for answer in answers]}
        )
        fields = {
            **self.lease(),
            "locator": _locator_id(locator),
            "label": name,
            **payloads,
            **options,
        }
        return CrawlRequestEnqueueLinksParams.model_construct(None, **fields)

    def prepare_links_options(
        self,
        *,
        include: Sequence[LinkPattern] | None,
        exclude: Sequence[LinkPattern] | None,
        limit: int | None,
        priority: int | None,
    ) -> dict[str, object]:
        """Checks attempt liveness and validates `enqueue_links` options up front."""
        self.ensure_running()
        return _links_options(include, exclude, limit, priority)

    def prepare_enqueue_links(
        self,
        locator: AsyncLocator | Locator,
        label: Label[Any],
        payload: object,
        *,
        options: dict[str, object],
        answers: Sequence[object] | None = None,
    ) -> CrawlRequestEnqueueLinksParams:
        """Checks attempt liveness and builds `crawl_request.enqueue_links` params."""
        self.ensure_running()
        return self.enqueue_links_params(locator, label, payload, options, answers)

    def kept_response_params(
        self, url: UrlMatcher, timeout: timedelta | NotGiven | None
    ) -> CrawlRequestKeptResponseParams:
        """`crawl_request.kept_response`'s params: `url` and optional `timeout`."""
        fields: dict[str, object] = {**self.lease(), "url": url}
        if not isinstance(timeout, NotGiven):
            fields["timeout"] = timeout_of(timeout, "timeout.wait")
        return CrawlRequestKeptResponseParams.model_construct(None, **fields)

    def prepare_kept_response(
        self, url: UrlMatcher, timeout: timedelta | NotGiven | None
    ) -> CrawlRequestKeptResponseParams:
        """Checks attempt liveness and builds `crawl_request.kept_response` params."""
        self.ensure_running()
        return self.kept_response_params(url, timeout)

    def kept_responses_params(
        self, url: UrlMatcher | None
    ) -> CrawlRequestKeptResponsesParams:
        """`crawl_request.kept_responses`'s params: optional `url` filter."""
        fields: dict[str, object] = {**self.lease()}
        if url is not None:
            fields["url"] = url
        return CrawlRequestKeptResponsesParams.model_construct(None, **fields)

    def prepare_kept_responses(
        self, url: UrlMatcher | None
    ) -> CrawlRequestKeptResponsesParams:
        """Checks attempt liveness and builds `crawl_request.kept_responses` params."""
        self.ensure_running()
        return self.kept_responses_params(url)

    def push(self, dataset: Dataset[R], records: R | list[R]) -> _Push:
        """`push`'s Records, one or a list of them, as the program checked them.

        A Record that is not JSON, or that its Dataset's model would not
        parse back, is refused here (ADR 0103); a hand-written JSON Schema
        is the engine's to check, so no Record is checked twice against one.
        """
        pushed: list[object] = (
            cast("list[object]", records) if isinstance(records, list) else [records]
        )
        codec = _record_codecs.get(dataset)
        held: list[tuple[int, JSONValue]] = []
        refused: list[InvalidRecord] = []
        for position, record in enumerate(pushed):
            try:
                held.append((position, _record_on_wire(codec, record)))
            except ValueNotJSONError as not_json:
                message = f"{not_json.found} is not JSON"
                refused.append(_invalid(position, [(not_json.path, message)]))
            except SchemaRejectedError as rejected:
                issues = [(issue.path, issue.message) for issue in rejected.issues]
                refused.append(_invalid(position, issues))
        params = (
            CrawlRequestPushParams.model_construct(
                None,
                **self.lease(),
                dataset=dataset.name,
                records=[record for _, record in held],
            )
            if held
            else None
        )
        return _Push(dataset.name, params, [position for position, _ in held], refused)

    def prepare_push(self, dataset: Dataset[R], records: R | list[R]) -> _Push:
        """Checks attempt liveness and stages validated push records."""
        self.ensure_running()
        return self.push(dataset, records)


def _record_on_wire(codec: SchemaCodec[Any] | None, record: object) -> JSONValue:
    """`record` as the wire carries it, through its Dataset's codec when it has one."""
    if codec is not None:
        return codec.encode(record)
    refused = non_json(record)
    if refused is not None:
        raise ValueNotJSONError(refused)
    return cast("JSONValue", record)


def _invalid(position: int, issues: list[tuple[str, str]]) -> InvalidRecord:
    """The Record at `position` of a push, refused for `issues`, each by its path."""
    return InvalidRecord(
        position=position,
        issues=[RecordIssue(path=path, message=message) for path, message in issues],
    )


@final
@dataclass(frozen=True)
class _Push:
    """One push's Records as the program checked them: sent or refused."""

    dataset: str
    params: CrawlRequestPushParams | None
    """The call that sends the Records that hold; none when none does."""
    positions: list[int]
    """Each sent Record's position in the push, in the order sent."""
    refused: list[InvalidRecord]
    """Each Record the program refused, in position order."""

    def refusal(self, engine: RecordInvalidError | None) -> RecordInvalidError:
        """The `record_invalid` of the Records the program refused, and the engine's."""
        sent = (
            []
            if engine is None or engine.typed_details is None
            else engine.typed_details.records
        )
        records = sorted(
            [
                *self.refused,
                *(
                    InvalidRecord(
                        position=(
                            self.positions[record.position]
                            if record.position < len(self.positions)
                            else record.position
                        ),
                        issues=record.issues,
                    )
                    for record in sent
                ),
            ],
            key=lambda record: record.position,
        )
        named = "; ".join(
            f"the Record at {record.position}: "
            + ", ".join(
                f"{issue.path or 'its root'}: {issue.message}"
                for issue in record.issues
            )
            for record in records
        )
        return mark_local_validation(
            RecordInvalidError(
                f"the Dataset {self.dataset} did not stage {named}",
                fix="Push Records its Dataset's schema accepts, made of JSON values "
                "only, each holding every field of its Dataset's key.",
                details={
                    "dataset": self.dataset,
                    "records": [record.model_dump(mode="json") for record in records],
                },
            )
        )

    def reconcile_engine_error(self, engine: RecordInvalidError) -> NoReturn:
        """Re-raises `engine` alone or merged with client-refused push positions."""
        if not self.refused:
            raise engine
        raise self.refusal(engine) from engine

    def raise_if_refused(self) -> None:
        """Raises `RecordInvalidError` if any Record was refused client-side."""
        if self.refused:
            raise self.refusal(None)


class AttemptRunBase:
    """Shared non-I/O state for `AsyncAttemptRun` and `AttemptRun`."""

    def __init__(self, run_id: str) -> None:
        self._id = run_id

    @property
    def id(self) -> str:
        """The Run's ID, read without a round trip."""
        return self._id


class CrawlContextBase(Generic[P]):
    """Shared non-I/O state and endings for `AsyncCrawlContext` and `CrawlContext`."""

    def __init__(
        self,
        request: CrawlRequest[P],
        attempt: HandlerAttempt,
        tier: FetchTier,
    ) -> None:
        self._request = request
        self._attempt = attempt
        self._tier = tier

    @property
    def request(self) -> CrawlRequest[P]:
        """The crawl request the attempt handles, its Payload typed by its Label."""
        return self._request

    def tier(self) -> FetchTier:
        """The fetch tier serving this attempt, as an open string (ADR 0093)."""
        return self._tier

    def skip(self, message: str) -> NoReturn:
        """Skips the request (`skipped`, reason `handler`) (ADR 0093)."""
        self._attempt.end("skipped", message)

    def retry(self, message: str) -> NoReturn:
        """Ends the attempt with `retry_requested` (ADR 0093)."""
        self._attempt.end("retry", message)


class AsyncCommittedReads(Protocol):
    """What an `AsyncAttemptRun` reads its Run's committed Records through.

    Each read is bounded to what had committed when it was sent, so it ends
    on a live Run whose attempt the handler holds (ADR 0103).
    """

    @property
    def crawl(self) -> AsyncCrawl | Crawl | None:
        """The crawl declaring the Labels for single seeds."""
        ...

    def records(
        self, dataset: Dataset[R], after: int | None, *, fresh: bool = False
    ) -> AsyncSequence[DatasetRecord[R]]:
        """The Records of `dataset` committed when it is sent, past `after`."""
        ...

    def rejected_records(
        self, dataset: Dataset[Any], after: int | None
    ) -> AsyncSequence[RejectedRecord]:
        """The rejected Records of `dataset` committed when it is sent, past `after`."""
        ...

    async def add_seed(
        self, candidate: RequestSeed | SitemapSeed | SyndicationSeed
    ) -> Enqueued:
        """Adds one seed staged with this attempt (`run.add_seed`)."""
        ...

    def add_seeds(
        self,
        seeds: Iterable[RequestSeed | SitemapSeed | SyndicationSeed]
        | AsyncIterable[RequestSeed | SitemapSeed | SyndicationSeed],
    ) -> AsyncSequence[Enqueued]:
        """Streams seeds staged with this attempt (`run.add_seeds`)."""
        ...


class CommittedReads(Protocol):
    """What an `AttemptRun` reads its Run's committed Records through.

    Each read is bounded as `AsyncCommittedReads` says, and read from a
    handler's thread.
    """

    @property
    def crawl(self) -> AsyncCrawl | Crawl | None:
        """The crawl declaring the Labels for single seeds."""
        ...

    def records(
        self, dataset: Dataset[R], after: int | None, *, fresh: bool = False
    ) -> ReadSequence[DatasetRecord[R]]:
        """The Records of `dataset` committed when it is sent, past `after`."""
        ...

    def rejected_records(
        self, dataset: Dataset[Any], after: int | None
    ) -> ReadSequence[RejectedRecord]:
        """The rejected Records of `dataset` committed when it is sent, past `after`."""
        ...

    def add_seed(
        self, candidate: RequestSeed | SitemapSeed | SyndicationSeed
    ) -> Enqueued:
        """Adds one seed staged with this attempt (`run.add_seed`)."""
        ...

    def add_seeds(
        self, seeds: Iterable[RequestSeed | SitemapSeed | SyndicationSeed]
    ) -> ReadSequence[Enqueued]:
        """Streams seeds staged with this attempt (`run.add_seeds`)."""
        ...


@dataclass
class _Declared:
    """One Label a crawl declares: its handle, its settings and its handler."""

    label: Label[Any]
    settings: LabelSettings | None
    handler: Callable[..., object] | None = None


@dataclass
class _DeclaredHook:
    """One Hook in code declared on a crawl: its wire declaration and callable."""

    wire: CrawlHookDeclaration
    fn: Callable[..., object]


@dataclass
class _Crawl:
    """What one crawl declares: its Labels, Datasets and Hooks in code."""

    labels: dict[str, _Declared] = field(default_factory=dict[str, _Declared])
    datasets: list[DatasetDeclaration] = field(default_factory=list[DatasetDeclaration])
    dataset_handles: dict[str, Dataset[Any]] = field(
        default_factory=dict[str, Dataset[Any]]
    )
    hooks: list[_DeclaredHook] = field(default_factory=list[_DeclaredHook])
    defined_module: str | None = None
    defined_file: str | None = None
    defined_at_module: bool = False

    def declared(self, label: Label[Any]) -> _Declared:
        """The declaration of `label`, the very Label this crawl's `label` returned."""
        declared = self.labels.get(label.name)
        if declared is None or declared.label is not label:
            raise self.unknown(label.name)
        return declared

    def declared_dataset(self, dataset: Dataset[Any]) -> Dataset[Any]:
        """The `dataset` handle this crawl's `dataset` returned."""
        declared = self.dataset_handles.get(dataset.name)
        if declared is None or declared is not dataset:
            raise mark_local_validation(
                DatasetUnknownError(
                    f"the Crawl does not declare the Dataset {dataset.name}",
                    fix="Use a Dataset this crawl's `crawl.dataset` returned, "
                    "or declare it on this crawl.",
                    details={
                        "dataset": dataset.name,
                        "declared": list(self.dataset_handles),
                    },
                )
            )
        return declared

    def unknown(self, name: str) -> LabelUnknownError:
        """The `label_unknown` of a Label `name` this crawl does not declare."""
        return mark_local_validation(
            LabelUnknownError(
                f"the Crawl does not declare the Label {name}",
                fix="Use a Label this crawl's `crawl.label` returned, or declare it "
                "on this crawl.",
                details={"label": name, "declared": list(self.labels)},
            )
        )


_crawls: weakref.WeakKeyDictionary[CrawlDeclarationBase, _Crawl] = (
    weakref.WeakKeyDictionary()
)
"""What each crawl declares, kept off its public members."""

_payload_codecs: weakref.WeakKeyDictionary[Label[Any], SchemaCodec[Any]] = (
    weakref.WeakKeyDictionary()
)
"""Each Label's Payload codec; a Label without a Payload has none."""

_record_codecs: weakref.WeakKeyDictionary[Dataset[Any], SchemaCodec[Any]] = (
    weakref.WeakKeyDictionary()
)
"""Each Dataset's Records codec; a Dataset without a schema has none."""


class CrawlDeclarationBase:
    """What `AsyncCrawl` and `Crawl` declare alike: Labels, Datasets and Hooks."""

    def __init__(self) -> None:
        defined_module: str | None = None
        defined_file: str | None = None
        defined_at_module = False
        frame = inspect.currentframe()
        try:
            caller = None if frame is None else frame.f_back
            if caller is not None:
                mod = caller.f_globals.get("__name__")
                if isinstance(mod, str):
                    defined_module = mod
                filename = caller.f_globals.get("__file__")
                if isinstance(filename, str):
                    defined_file = filename
                defined_at_module = caller.f_code.co_name == "<module>"
        finally:
            del frame
        _crawls[self] = _Crawl(
            defined_module=defined_module,
            defined_file=defined_file,
            defined_at_module=defined_at_module,
        )

    @overload
    def label(
        self, name: str, *, settings: LabelSettings | None = None
    ) -> Label[None]: ...
    @overload
    def label(
        self, name: str, *, payload: type[M], settings: LabelSettings | None = None
    ) -> Label[M]: ...
    @overload
    def label(
        self, name: str, *, payload: JSONSchema, settings: LabelSettings | None = None
    ) -> Label[JSONObject]: ...
    def label(
        self,
        name: str,
        *,
        payload: type[BaseModel] | JSONSchema | None = None,
        settings: LabelSettings | None = None,
    ) -> Label[Any]:
        """Declares a Label, whose requests carry Payloads of `payload` (ADR 0082).

        `payload` is a Pydantic model class or a JSON Schema written by hand,
        which the engine receives as JSON Schema; a Label without one carries
        none. `settings` are the Label's own over its Run's, such as
        `{"fetch": {"tier": "http"}}` (ADR 0093).

        Raises:
            LabelDuplicateError: The crawl already declares a Label of `name`.
        """
        crawl = _crawls[self]
        if name in crawl.labels:
            message = f"the Crawl already declares the Label {name}"
            raise mark_local_validation(
                LabelDuplicateError(
                    message,
                    fix="Declare each Label once, and use the Label the first "
                    "`crawl.label` returned.",
                    details={"label": name},
                )
            )
        label = Label[Any](name)
        if payload is not None:
            _payload_codecs[label] = schema_codec(payload)
        crawl.labels[name] = _Declared(label, settings)
        return label

    @overload
    def dataset(
        self, name: str, *, key: Sequence[str] | None = None
    ) -> Dataset[JSONObject]: ...
    @overload
    def dataset(
        self, name: str, *, schema: type[M], key: Sequence[str] | None = None
    ) -> Dataset[M]: ...
    @overload
    def dataset(
        self, name: str, *, schema: JSONSchema, key: Sequence[str] | None = None
    ) -> Dataset[JSONObject]: ...
    def dataset(
        self,
        name: str,
        *,
        schema: type[BaseModel] | JSONSchema | None = None,
        key: Sequence[str] | None = None,
    ) -> Dataset[Any]:
        """Declares a Dataset, whose Records are of `schema` (ADR 0103).

        `schema` is a Pydantic model class or a JSON Schema written by hand,
        which the engine checks each Record against; without one, a Record
        is any JSON object. `key` names the fields whose values name a
        Record: one pushed again under the same key replaces it. Declaring
        does no I/O.

        Raises:
            DatasetDuplicateError: The crawl already declares a Dataset of
                `name`.
            DatasetKeyInvalidError: `key` names a field that is no top-level
                field `schema` requires, so a Record could lack it.
        """
        crawl = _crawls[self]
        if any(declared.name == name for declared in crawl.datasets):
            raise mark_local_validation(
                DatasetDuplicateError(
                    f"the Crawl already declares the Dataset {name}",
                    fix="Declare each Dataset once, and use the Dataset the first "
                    "`crawl.dataset` returned.",
                    details={"dataset": name},
                )
            )
        codec = None if schema is None else schema_codec(schema)
        if codec is not None and key is not None:
            _check_key(name, codec.wire_schema, key)
        dataset = Dataset[Any](name)
        declaration: dict[str, object] = {"name": name}
        if codec is not None:
            _record_codecs[dataset] = codec
            declaration["schema"] = codec.wire_schema
        if key is not None:
            declaration["key"] = list(key)
        crawl.datasets.append(DatasetDeclaration.model_validate(declaration))
        crawl.dataset_handles[name] = dataset
        return dataset

    def _add_hook(
        self,
        stage: CrawlHookStage,
        fn: Callable[..., object],
        labels: Sequence[Label[Any]] | None,
        datasets: Sequence[Dataset[Any]] | None,
        name: str | None,
    ) -> None:
        """Validates and registers a Hook in code on this crawl (ADR 0104)."""
        crawl = _crawls[self]
        position = (
            sum(1 for existing in crawl.hooks if existing.wire.stage == stage) + 1
        )
        qualname = getattr(fn, "__qualname__", None)
        fn_name = (
            qualname
            if isinstance(qualname, str) and qualname and "<lambda>" not in qualname
            else None
        )
        resolved = name if name else (fn_name or f"{stage}#{position}")
        if any(existing.wire.name == resolved for existing in crawl.hooks):
            raise mark_local_validation(
                HookDuplicateError(
                    f"the Crawl already declares a Hook named `{resolved}` "
                    f"(refused at stage `{stage}`)",
                    fix="Give each Hook its own `name`.",
                    details={"hook": resolved, "stage": stage},
                )
            )
        wire_labels: list[str] | None = None
        if labels is not None:
            if len(labels) == 0:
                raise mark_local_validation(
                    HookIneffectiveError(
                        f"the Hook `{resolved}` at stage `{stage}` has an empty "
                        "`labels` list and can never run",
                        fix="Scope the Hook to at least one Label it can see, or omit "
                        "`labels` to run for every Label.",
                        details={"hook": resolved, "stage": stage},
                    )
                )
            wire_labels = [crawl.declared(label).label.name for label in labels]
        wire_datasets: list[str] | None = None
        if datasets is not None:
            if len(datasets) == 0:
                raise mark_local_validation(
                    HookIneffectiveError(
                        f"the Hook `{resolved}` at stage `{stage}` has an empty "
                        "`datasets` list and can never run",
                        fix="Scope the Hook to at least one Dataset it can see, "
                        "or omit `datasets` to run for every Dataset.",
                        details={"hook": resolved, "stage": stage},
                    )
                )
            wire_datasets = [
                crawl.declared_dataset(dataset).name for dataset in datasets
            ]
        wire_fields: dict[str, object] = {"name": resolved, "stage": stage}
        if wire_labels is not None:
            wire_fields["labels"] = wire_labels
        if wire_datasets is not None:
            wire_fields["datasets"] = wire_datasets
        crawl.hooks.append(
            _DeclaredHook(wire=CrawlHookDeclaration.model_validate(wire_fields), fn=fn)
        )

    def _attach(self, label: Label[Any], handler: Callable[..., object]) -> None:
        """Attaches `handler` to `label`, which this crawl must declare."""
        declared = _crawls[self].declared(label)
        if declared.handler is not None:
            message = f"the Label {label.name} already has a handler"
            raise mark_local_validation(
                LabelDuplicateError(
                    message,
                    fix="Attach one handler to each Label.",
                    details={"label": label.name},
                )
            )
        declared.handler = handler

    def _handle_decorator(
        self, label: Label[Any]
    ) -> Callable[[_HandlerFn], _HandlerFn]:
        """Returns the `@crawl.handle(label)` attachment decorator."""

        def attach(handler: _HandlerFn) -> _HandlerFn:
            self._attach(label, handler)
            return handler

        return attach

    @overload
    def _hook_decorator(
        self,
        stage: CrawlHookStage,
        fn: _HandlerFn,
        *,
        labels: Sequence[Label[Any]] | None = None,
        datasets: Sequence[Dataset[Any]] | None = None,
        name: str | None = None,
    ) -> _HandlerFn: ...
    @overload
    def _hook_decorator(
        self,
        stage: CrawlHookStage,
        fn: None = None,
        *,
        labels: Sequence[Label[Any]] | None = None,
        datasets: Sequence[Dataset[Any]] | None = None,
        name: str | None = None,
    ) -> Callable[[_HandlerFn], _HandlerFn]: ...
    def _hook_decorator(
        self,
        stage: CrawlHookStage,
        fn: Callable[..., object] | None = None,
        *,
        labels: Sequence[Label[Any]] | None = None,
        datasets: Sequence[Dataset[Any]] | None = None,
        name: str | None = None,
    ) -> object:
        """Attaches a Hook for `stage` in bare or keyword-parameterized form."""

        def attach(hook: _HandlerFn) -> _HandlerFn:
            self._add_hook(stage, hook, labels, datasets, name)
            return hook

        return attach(fn) if fn is not None else attach


def crawl_hooks(crawl: AsyncCrawl | Crawl) -> list[CrawlHookDeclaration]:
    """The Hooks in code `crawl.start` declares for `crawl`, in order."""
    return [hook.wire for hook in _crawls[crawl].hooks]


def hook_of(crawl: AsyncCrawl | Crawl, name: str) -> Callable[..., object] | None:
    """The Hook callable named `name` declared on `crawl`, if any."""
    for declared in _crawls[crawl].hooks:
        if declared.wire.name == name:
            return declared.fn
    return None


def _as_mapping(value: object) -> Mapping[object, object] | None:
    """Narrows `value` to an object-keyed `Mapping` when it is one."""
    if isinstance(value, Mapping):
        return cast("Mapping[object, object]", value)
    return None


def _dump_secret_header(value: object) -> dict[str, object] | None:
    """Serializes a `SecretHeader` model or wire dict if `value` is one."""
    if isinstance(value, (SecretHeader, SecretHeader1, SecretHeader2)):
        return cast(
            "dict[str, object]",
            value.model_dump(mode="json", exclude_none=True),
        )
    mapping = _as_mapping(value)
    if (
        mapping is not None
        and mapping.get("form") in ("value", "basic")
        and "placeholder" in mapping
    ):
        return {str(k): v for k, v in mapping.items() if v is not None}
    return None


def _serialize_hook_record(value: object) -> object:
    if isinstance(value, BaseModel):
        return value.model_dump(mode="json", by_alias=True)
    if is_dataclass(value) and not isinstance(value, type):
        return asdict(value)
    return value


def _canonical_json(value: object) -> str | None:
    try:
        return json.dumps(value, sort_keys=True)
    except TypeError:
        return None


def snapshot_hook_record(record: object) -> str | None:
    """Captures canonical wire JSON of `record` before a Hook runs (ADR 0104)."""
    if record is None:
        return None
    return _canonical_json(_serialize_hook_record(record))


def encode_hook_result(
    stage: str, returned: object, initial_record_json: str | None
) -> dict[str, object]:
    """Encodes a Hook's returned value for `stage` into a wire `CrawlHookHandled`."""
    if returned is None:
        return {}
    if stage == "before_request":
        returned_map = _as_mapping(returned)
        if returned_map is None:
            return {}
        handled: dict[str, object] = {}
        url = returned_map.get("url")
        if isinstance(url, str):
            handled["url"] = url
        headers: dict[str, str | None] = {}
        secret_headers: dict[str, dict[str, object]] = {}
        raw_headers = _as_mapping(returned_map.get("headers"))
        if raw_headers is not None:
            for name, value in raw_headers.items():
                key = str(name)
                if value is None:
                    headers[key] = None
                elif isinstance(value, str):
                    headers[key] = value
                else:
                    secret = _dump_secret_header(value)
                    if secret is not None:
                        secret_headers[key] = secret
        raw_secret = _as_mapping(returned_map.get("secret_headers"))
        if raw_secret is not None:
            for name, value in raw_secret.items():
                secret = _dump_secret_header(value)
                if secret is not None:
                    secret_headers[str(name)] = secret
        if headers:
            handled["headers"] = headers
        if secret_headers:
            handled["secret_headers"] = secret_headers
        return handled
    if stage == "after_response":
        returned_map = _as_mapping(returned)
        if returned_map is None:
            return {}
        body = returned_map.get("body")
        if isinstance(body, str):
            return {"body": base64.b64encode(body.encode("utf-8")).decode("ascii")}
        if isinstance(body, bytes):
            return {"body": base64.b64encode(body).decode("ascii")}
        return {}
    if stage == "before_record_commit":
        serialized = _serialize_hook_record(returned)
        if (
            initial_record_json is not None
            and _canonical_json(serialized) == initial_record_json
        ):
            return {}
        return {"record": serialized}
    return {}


def read_hook_record(
    crawl: AsyncCrawl | Crawl, dataset_name: str, data: JSONValue
) -> object:
    """Decodes a staged Record for `before_record_commit` via its Dataset's model."""
    dataset = _crawls[crawl].dataset_handles.get(dataset_name)
    codec = None if dataset is None else _record_codecs.get(dataset)
    if codec is None:
        return data
    try:
        return codec.decode(data, keep_unknown=True)
    except SchemaRejectedError:
        return data


def crawl_declaration(
    crawl: AsyncCrawl | Crawl,
) -> tuple[dict[str, LabelDeclaration], list[DatasetDeclaration]]:
    """The Labels and Datasets `crawl.start` declares for `crawl`."""
    declared = _crawls[crawl]
    labels: dict[str, LabelDeclaration] = {}
    for name, label in declared.labels.items():
        declaration: dict[str, object] = {}
        codec = _payload_codecs.get(label.label)
        if codec is not None:
            declaration["payload"] = codec.wire_schema
        if label.settings is not None:
            declaration["settings"] = settings_on_wire(label.settings)
        labels[name] = LabelDeclaration.model_validate(declaration)
    return labels, list(declared.datasets)


@overload
def seed(
    url: str,
    label: Label[None] | str,
    *,
    method: str | None = None,
    body: bytes | None = None,
    headers: Mapping[str, str] | None = None,
    priority: int | None = None,
    forefront: bool | None = None,
    key: str | None = None,
) -> RequestSeed: ...
@overload
def seed(
    url: str,
    label: Label[M],
    payload: M,
    *,
    method: str | None = None,
    body: bytes | None = None,
    headers: Mapping[str, str] | None = None,
    priority: int | None = None,
    forefront: bool | None = None,
    key: str | None = None,
) -> RequestSeed: ...
@overload
def seed(
    url: str,
    label: Label[JSONObject],
    payload: JSONObject,
    *,
    method: str | None = None,
    body: bytes | None = None,
    headers: Mapping[str, str] | None = None,
    priority: int | None = None,
    forefront: bool | None = None,
    key: str | None = None,
) -> RequestSeed: ...
def seed(
    url: str,
    label: Label[Any] | str,
    payload: object = None,
    *,
    method: str | None = None,
    body: bytes | None = None,
    headers: Mapping[str, str] | None = None,
    priority: int | None = None,
    forefront: bool | None = None,
    key: str | None = None,
) -> RequestSeed:
    """A seed request of a crawl: `url`, handled under `label` (ADR 0093).

    A code-free crawl's seed names its Label by name, a string, since the
    program holds no `Label` of it. A Label with a Payload takes one, after
    it (ADR 0082). `method` is `GET` when left out, `body` is sent with it,
    `headers` are sent on its fetch across every tier (forbidden headers
    fail with `header_forbidden` and headers do not enter deduplication), a
    higher `priority` is fetched first, `forefront` puts it ahead of the
    requests of its priority, and `key` names it in place of its method,
    URL and body, so another of the same key is a duplicate.

    Raises:
        PayloadInvalidError: `payload` is not JSON, or its Label's model
            refuses it, each issue named by its path. The engine checks a
            Payload against a hand-written JSON Schema, and its length
            against `crawl.payload.max_size`, when the crawl starts.
    """
    fields: dict[str, object] = {
        "url": url,
        "label": label if isinstance(label, str) else label.name,
        **({} if isinstance(label, str) else _payload_field(label, payload)),
        **_request_options(method, body, headers, priority, forefront, key),
    }
    return RequestSeed.model_validate(fields)


def sitemap(url: str, rules: Iterable[tuple[LinkPattern, Label[None]]]) -> SitemapSeed:
    """A sitemap seed of a crawl: the entries of `url`'s sitemaps (ADR 0093).

    `url` names a sitemap, or a site's robots.txt, whose `Sitemap:` lines
    are read, and nested sitemap indexes are followed. Each `(pattern,
    label)` of `rules`, in order, is a `LinkPattern` (a glob or regular
    expression as `crawl.scope.include` takes one) and the Label it gives
    the entries it matches: the first that matches an entry picks its Label,
    and an entry no rule matches is not added, with `no_rule`. A sitemap
    entry carries no Payload, so a rule's Label takes none. The engine reads
    the sitemap once the Run is running.
    """
    return SitemapSeed.model_validate(
        {
            "sitemap": url,
            "rules": [
                {"pattern": link_pattern_on_wire(pattern), "label": label.name}
                for pattern, label in rules
            ],
        }
    )


def syndication(
    url: str, rules: Iterable[tuple[LinkPattern, Label[None]]]
) -> SyndicationSeed:
    """A syndication seed of a crawl: entries of the feed at `url` (ADRs 0093, 0139).

    `url` names an RSS 2.0, RSS 1.0 or Atom 1.0 feed. Each `(pattern, label)`
    of `rules`, in order, is a `LinkPattern` (a glob or regular expression as
    `crawl.scope.include` takes one) and the Label it gives the entries it
    matches: the first that matches an entry picks its Label, and an entry no
    rule matches is not added, with `no_rule`. A feed entry carries no Payload,
    so a rule's Label takes none. The engine reads the feed once the Run is
    running.
    """
    return SyndicationSeed.model_validate(
        {
            "syndication": url,
            "rules": [
                {"pattern": link_pattern_on_wire(pattern), "label": label.name}
                for pattern, label in rules
            ],
        }
    )


def _payload_field(label: Label[Any], payload: object) -> dict[str, JSONValue]:
    """The wire's `payload` field of `payload`, sent under `label`; none without one."""
    codec = _payload_codecs.get(label)
    if codec is None:
        return {}
    try:
        return {"payload": codec.encode(payload)}
    except ValueNotJSONError as refused:
        issues = [{"path": refused.path, "message": f"{refused.found} is not JSON"}]
        raise _payload_refused(label.name, issues) from None
    except SchemaRejectedError as refused:
        issues = [
            {"path": issue.path, "message": issue.message} for issue in refused.issues
        ]
        raise _payload_refused(label.name, issues) from None


def _link_payload(label: Label[Any], answer: object) -> JSONValue:
    """The wire's `payloads` entry of a Payload function's `answer`; `None` skips it."""
    if answer is None:
        return None
    return _payload_field(label, answer).get("payload")


def _locator_id(locator: AsyncLocator | Locator) -> LocatorId:
    """The `Locator` a locator's calls carry."""
    locator_id = carried_id(locator)
    if not isinstance(locator_id, LocatorId):
        message = "invariant: a locator's calls carry a `Locator`"
        raise TypeError(message)
    return locator_id


def _check_key(dataset: str, schema: JSONObject, key: Sequence[str]) -> None:
    """Refuses a Dataset's `key` when it names a field `schema` does not require."""
    required = schema.get("required")
    requires = required if isinstance(required, list) else []
    missing = next((name for name in key if name not in requires), None)
    if missing is None:
        return
    raise mark_local_validation(
        DatasetKeyInvalidError(
            f"the Dataset {dataset}'s key names {missing}, which is no top-level "
            "field its schema requires",
            fix="Key a Dataset only by fields its schema requires, or require the "
            "field in its schema.",
            details={"dataset": dataset, "reason": "not_required", "field": missing},
        )
    )


def _payload_refused(label: str, issues: list[dict[str, str]]) -> PayloadInvalidError:
    """The `payload_invalid` of a Payload for the Label `label` refused for `issues`."""
    named = "; ".join(
        f"{issue['path'] or 'its root'}: {issue['message']}" for issue in issues
    )
    return mark_local_validation(
        PayloadInvalidError(
            f"the Payload for the Label {label} was not sent: {named}",
            fix="Send a Payload its Label's schema accepts, made of JSON values only: "
            "a string, a finite number, a boolean, None, a list or a dict with "
            "string keys.",
            details={"label": label, "issues": issues},
        )
    )


def _request_options(
    method: str | None,
    body: bytes | None,
    headers: Mapping[str, str] | None,
    priority: int | None,
    forefront: bool | None,
    key: str | None,
) -> dict[str, object]:
    """The wire's fields of a request's options, each one given."""
    options: dict[str, object] = {}
    if method is not None:
        options["method"] = method
    if body is not None:
        options["body"] = base64.b64encode(body).decode("ascii")
    if headers is not None and len(headers) > 0:
        options["headers"] = dict(headers)
    if priority is not None:
        options["priority"] = priority
    if forefront is not None:
        options["forefront"] = forefront
    if key is not None:
        options["key"] = key
    return options


def _links_options(
    include: Sequence[LinkPattern] | None,
    exclude: Sequence[LinkPattern] | None,
    limit: int | None,
    priority: int | None,
) -> dict[str, object]:
    """The wire's fields of `enqueue_links`'s options, each one given."""
    options: dict[str, object] = {}
    if include is not None:
        options["include"] = [link_pattern_on_wire(item) for item in include]
    if exclude is not None:
        options["exclude"] = [link_pattern_on_wire(item) for item in exclude]
    if limit is not None:
        options["limit"] = limit
    if priority is not None:
        options["priority"] = priority
    return options


def check_startable(
    crawl: AsyncCrawl | Crawl,
    seeds: Sequence[RequestSeed | SitemapSeed | SyndicationSeed],
) -> None:
    """Fails, before anything is sent, when `crawl` cannot start from `seeds`."""
    declared = _crawls[crawl]
    for name, label in declared.labels.items():
        if label.handler is None:
            message = f"the Crawl attaches no handler to the Label {name}"
            raise mark_local_validation(
                LabelUnhandledError(
                    message,
                    fix="Attach one with `@crawl.handle(label)`, or stop declaring "
                    "the Label.",
                    details={"label": name},
                )
            )
    for seed_item in seeds:
        named = (
            [rule.label for rule in seed_item.rules]
            if isinstance(seed_item, (SitemapSeed, SyndicationSeed))
            else [seed_item.label]
        )
        for name in named:
            if name not in declared.labels:
                raise declared.unknown(name)


def build_seed_for_crawl(
    crawl: AsyncCrawl | Crawl | None,
    seed_or_url: RequestSeed | SitemapSeed | SyndicationSeed | str,
    label: Label[Any] | str | None,
    payload: object,
    method: str | None,
    body: bytes | None,
    headers: Mapping[str, str] | None,
    priority: int | None,
    forefront: bool | None,
    key: str | None,
) -> RequestSeed | SitemapSeed | SyndicationSeed:
    """Validates and constructs one seed for `run.add_seed`."""
    if not isinstance(seed_or_url, str):
        if crawl is not None:
            check_startable(crawl, [seed_or_url])
        return seed_or_url
    if label is None:
        message = "add_seed(url, label, ...) requires a Label or label name"
        raise TypeError(message)
    if crawl is not None and isinstance(label, Label):
        name = declared_label(crawl, label)
    else:
        name = label if isinstance(label, str) else label.name
    fields: dict[str, object] = {
        "url": seed_or_url,
        "label": name,
        **({} if isinstance(label, str) else _payload_field(label, payload)),
        **_request_options(method, body, headers, priority, forefront, key),
    }
    built = RequestSeed.model_validate(fields)
    if crawl is not None:
        check_startable(crawl, [built])
    return built


async def dispatch_add_seed_async(
    crawl: AsyncCrawl | Crawl | None,
    send: Callable[[RequestSeed | SitemapSeed | SyndicationSeed], Awaitable[Enqueued]],
    seed_or_url: RequestSeed | SitemapSeed | SyndicationSeed | str,
    label: Label[Any] | str | None,
    payload: object,
    *,
    method: str | None,
    body: bytes | None,
    headers: Mapping[str, str] | None,
    priority: int | None,
    forefront: bool | None,
    key: str | None,
) -> Enqueued:
    """Builds and sends one seed asynchronously for CrawlRun/AttemptRun."""
    candidate = build_seed_for_crawl(
        crawl,
        seed_or_url,
        label,
        payload,
        method,
        body,
        headers,
        priority,
        forefront,
        key,
    )
    return await send(candidate)


def dispatch_add_seed_sync(
    crawl: AsyncCrawl | Crawl | None,
    send: Callable[[RequestSeed | SitemapSeed | SyndicationSeed], Enqueued],
    seed_or_url: RequestSeed | SitemapSeed | SyndicationSeed | str,
    label: Label[Any] | str | None,
    payload: object,
    *,
    method: str | None,
    body: bytes | None,
    headers: Mapping[str, str] | None,
    priority: int | None,
    forefront: bool | None,
    key: str | None,
) -> Enqueued:
    """Builds and sends one seed synchronously for `CrawlRun`/`AttemptRun`."""
    candidate = build_seed_for_crawl(
        crawl,
        seed_or_url,
        label,
        payload,
        method,
        body,
        headers,
        priority,
        forefront,
        key,
    )
    return send(candidate)


def declared_label(crawl: AsyncCrawl | Crawl, label: Label[Any]) -> str:
    """The name of `label`, which `crawl` must declare."""
    return _crawls[crawl].declared(label).label.name


def handler_of(crawl: AsyncCrawl | Crawl, label: str) -> Callable[..., object] | None:
    """The handler attached to the Label named `label` in `crawl`, if any."""
    declared = _crawls[crawl].labels.get(label)
    return None if declared is None else declared.handler


def crawl_origin(
    crawl: AsyncCrawl | Crawl,
) -> tuple[str | None, str | None, bool, tuple[Callable[..., object], ...]]:
    """Where `crawl` was created and its attached handler callables."""
    state = _crawls[crawl]
    handlers = tuple(
        declared.handler
        for declared in state.labels.values()
        if declared.handler is not None
    )
    return (
        state.defined_module,
        state.defined_file,
        state.defined_at_module,
        handlers,
    )


def payload_of(crawl: AsyncCrawl | Crawl, label: str, payload: JSONValue) -> object:
    """The Payload a crawl request under `label` carries, as its Label types it."""
    declared = _crawls[crawl].labels.get(label)
    codec = None if declared is None else _payload_codecs.get(declared.label)
    return None if codec is None else codec.decode(payload)


def read_record(dataset: Dataset[R], record: DatasetRecord[Any]) -> DatasetRecord[R]:
    """`record`, a committed Record of `dataset`, read as the Dataset's own type."""
    codec = _record_codecs.get(dataset)
    if codec is None:
        return cast("DatasetRecord[R]", record)
    try:
        value: R = codec.decode(record.value, keep_unknown=True)
    except SchemaRejectedError as rejected:
        issues = [(issue.path, issue.message) for issue in rejected.issues]
        named = ", ".join(
            f"{path or 'its root'}: {message}" for path, message in issues
        )
        raise RecordInvalidError(
            f"the Dataset {dataset.name}'s Record {record.number} does not parse: "
            + named,
            fix="Read the Dataset with the schema its Records were pushed under, "
            "or resume past this Record with `after` set to its number.",
            details={
                "dataset": dataset.name,
                "records": [_invalid(0, issues).model_dump(mode="json")],
                "number": record.number,
            },
        ) from None
    return cast("DatasetRecord[R]", record.model_copy(update={"value": value}))


def run_handler_declaration(
    crawl: AsyncCrawl | Crawl,
    label: Label[Any],
) -> tuple[
    str,
    dict[str, LabelDeclaration],
    dict[str, DatasetDeclaration],
    dict[str, Dataset[Any]],
]:
    """Validates `label` on `crawl` and returns wire maps for `crawl.run_handler`."""
    state = _crawls[crawl]
    declared = state.declared(label)
    if declared.handler is None:
        raise mark_local_validation(
            LabelUnhandledError(
                f"the Crawl attaches no handler to the Label {label.name}",
                fix="Attach one with `@crawl.handle(label)`, or stop declaring "
                "the Label.",
                details={"label": label.name},
            )
        )
    labels, dataset_list = crawl_declaration(crawl)
    datasets = {dataset.name: dataset for dataset in dataset_list}
    return label.name, labels, datasets, dict(state.dataset_handles)


def encode_handler_payload(
    label: Label[Any],
    label_name: str,
    payload: object,
) -> object:
    """Encodes `payload` for `crawl.run_handler` against `label`'s codec."""
    codec = _payload_codecs.get(label)
    if codec is None:
        if payload is None:
            return None
        raise mark_local_validation(
            PayloadInvalidError(
                f"The Label `{label_name}` declares no Payload, so passing a payload "
                "is invalid.",
                fix="Omit `payload` when calling `run_handler` for a Label without a "
                "payload schema.",
                details={"label": label_name, "issues": []},
            )
        )
    encoded = _payload_field(label, payload)
    return encoded.get("payload")


def parse_staged_record(dataset: Dataset[R], raw: JSONValue, index: int) -> R:
    """Parses one staged Record from `crawl.run_handler` through `dataset`'s schema."""
    codec = _record_codecs.get(dataset)
    if codec is None:
        return cast("R", raw)
    try:
        return cast("R", codec.decode(raw, keep_unknown=True))
    except SchemaRejectedError as rejected:
        issues = [(issue.path, issue.message) for issue in rejected.issues]
        named = ", ".join(
            f"{path or 'its root'}: {message}" for path, message in issues
        )
        raise RecordInvalidError(
            f"the Dataset {dataset.name}'s staged Record {index} does not parse: "
            + named,
            fix="Match the Dataset's schema to the Records the handler pushes.",
            details={
                "dataset": dataset.name,
                "records": [_invalid(index, issues).model_dump(mode="json")],
            },
        ) from None


def dataset_unknown_error(
    dataset: Dataset[Any], declared: Sequence[str]
) -> DatasetUnknownError:
    """Builds `DatasetUnknownError` when `dataset` does not belong to the crawl."""
    return mark_local_validation(
        DatasetUnknownError(
            f"the Crawl does not declare the Dataset {dataset.name}",
            fix="Use a Dataset declared on the same Crawl passed to `run_handler`.",
            details={"dataset": dataset.name, "declared": list(declared)},
        )
    )


def run_hook_declaration(
    crawl: AsyncCrawl | Crawl,
    hook_name: str,
    label: Label[Any] | None,
    dataset: Dataset[Any] | None,
) -> tuple[
    Label[Any],
    str,
    str | None,
    dict[str, LabelDeclaration],
    dict[str, DatasetDeclaration],
    list[CrawlHookDeclaration],
    dict[str, Dataset[Any]],
]:
    """Validates `hook_name` on `crawl` and returns wire maps for `crawl.run_hook`."""
    state = _crawls[crawl]
    hooks = [declared.wire for declared in state.hooks]
    target = next((item for item in state.hooks if item.wire.name == hook_name), None)
    if target is None:
        closest = _closest_hook_name(hook_name, [item.name for item in hooks])
        if closest is None:
            message = (
                f"the Crawl holds no Hook named `{hook_name}` "
                "(the Crawl declares no Hooks)"
            )
            fix = "Declare a Hook on the Crawl before calling `run_hook`."
        else:
            message = (
                f"the Crawl holds no Hook named `{hook_name}`; "
                f"did you mean `{closest}`?"
            )
            fix = f"Pass `{closest}` or name the Hook explicitly with `name=...`."
        raise mark_local_validation(
            HookUnknownError(
                message,
                fix=fix,
                details={"hook": hook_name, "closest": closest},
            )
        )

    if label is not None:
        declared_lbl = state.declared(label)
        if target.wire.labels is not None and label.name not in target.wire.labels:
            raise mark_local_validation(
                ValueInvalidError(
                    f"Hook `{hook_name}` is scoped to Labels {target.wire.labels!r}, "
                    f"not `{label.name}`.",
                    fix="Pass a Label that this Hook is scoped to.",
                    details={"field": "label", "hook": hook_name, "label": label.name},
                )
            )
        resolved_label = declared_lbl.label
    elif target.wire.labels is not None and len(target.wire.labels) == 1:
        only_name = target.wire.labels[0]
        entry = state.labels.get(only_name)
        if entry is None:
            raise mark_local_validation(
                ValueInvalidError(
                    f"`run_hook` for `{hook_name}` requires `label`.",
                    fix="Pass `label=` naming one of the Labels this Hook is "
                    "scoped to.",
                    details={"field": "label", "hook": hook_name},
                )
            )
        resolved_label = entry.label
    elif len(state.labels) == 1:
        resolved_label = next(iter(state.labels.values())).label
    else:
        raise mark_local_validation(
            ValueInvalidError(
                f"`run_hook` for `{hook_name}` requires `label` when multiple or "
                "no Labels match.",
                fix="Pass `label=` naming one of the Labels this Hook is scoped to.",
                details={"field": "label", "hook": hook_name},
            )
        )

    dataset_name: str | None = None
    if dataset is not None:
        state.declared_dataset(dataset)
        if (
            target.wire.datasets is not None
            and dataset.name not in target.wire.datasets
        ):
            raise mark_local_validation(
                ValueInvalidError(
                    f"Hook `{hook_name}` is scoped to Datasets "
                    f"{target.wire.datasets!r}, not `{dataset.name}`.",
                    fix="Pass a Dataset that this Hook is scoped to.",
                    details={
                        "field": "dataset",
                        "hook": hook_name,
                        "dataset": dataset.name,
                    },
                )
            )
        dataset_name = dataset.name
    elif target.wire.stage == "before_record_commit":
        if target.wire.datasets is not None and len(target.wire.datasets) == 1:
            dataset_name = target.wire.datasets[0]
        elif len(state.dataset_handles) == 1:
            dataset_name = next(iter(state.dataset_handles.keys()))

    labels, dataset_list = crawl_declaration(crawl)
    datasets = {ds.name: ds for ds in dataset_list}
    return (
        resolved_label,
        resolved_label.name,
        dataset_name,
        labels,
        datasets,
        hooks,
        dict(state.dataset_handles),
    )


def _closest_hook_name(asked: str, candidates: Sequence[str]) -> str | None:
    best: tuple[int, str] | None = None
    for candidate in candidates:
        edits = edit_distance(asked, candidate)
        if best is None or (edits, candidate) < best:
            best = (edits, candidate)
    return None if best is None else best[1]

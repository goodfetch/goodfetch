"""A crawl as its program declares it (ADR 0093, as ADRs 0082, 0099 and 0103 amend it).

An `AsyncCrawl`, whose handlers are `async def` functions, or a sync
`Crawl`, whose handlers are plain functions, holds its Labels, the handler
of each and its Datasets, and no connection: it is declared at module
scope, declaring does no I/O, and two Runs started from it share nothing.
`label` types each Label by its Payload, `@crawl.handle(label)` attaches a
handler and returns it unchanged, so a test calls it as written, and
`dataset` types each Dataset by its Records. The two are siblings, neither
a subtype of the other, so a type checker refuses an `AsyncCrawl` where a
`Crawl` goes. The engine leases each work item to the handler of its
Label, which reads its crawl request, with its typed Payload, from its
context. TypeScript's `crawl.ts` is its twin.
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

from goodfetch_collie_client.caller import result_of
from goodfetch_collie_client.generated.errors import (
    HookDuplicateError,
    ValueInvalidError,
)
from goodfetch_collie_client.generated.models import (
    KeyValueStoreAttempt,
    PageResponse,
    SecretHeader,
    SecretHeader1,
    SecretHeader2,
    UrlMatcher,
)
from goodfetch_collie_client.generated.models import Locator as LocatorId
from goodfetch_collie_client.handle import NotGiven, not_given, timeout_of
from goodfetch_collie_client.json_values import non_json
from goodfetch_collie_client.markers import warn_entry
from goodfetch_collie_client.raw_call import carried_id
from goodfetch_collie_client.response import AsyncResponse, Response
from goodfetch_collie_client.schema import (
    SchemaCodec,
    SchemaRejectedError,
    ValueNotJSONError,
    schema_codec,
)
from goodfetch_collie_client.settings import settings_on_wire
from goodfetch_collie_client.url_pattern import link_pattern_on_wire
from pydantic import BaseModel

from goodfetch_foxhound._crawl_core import block_ending_wire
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
from goodfetch_foxhound.generated.operations import (
    DEPRECATED_OPERATIONS,
    EXPERIMENTAL_OPERATIONS,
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

    from goodfetch_collie_client.generated.handles import (
        AsyncLocator,
        AsyncPage,
        Locator,
        Page,
    )
    from goodfetch_collie_client.generated.models import PageId, RunId
    from goodfetch_collie_client.handle import AsyncHandleHost, HandleHost
    from goodfetch_collie_client.json_values import JSONObject, JSONValue
    from goodfetch_collie_client.key_value_store import (
        AsyncKeyValueStore,
        KeyValueStore,
    )
    from goodfetch_collie_client.schema import JSONSchema
    from goodfetch_collie_client.sequence import AsyncSequence
    from goodfetch_collie_client.sequence import Sequence as ReadSequence

    from goodfetch_foxhound.generated.models import (
        Enqueued,
        EnqueuedLinks,
        MatchedLink,
        RejectedRecord,
    )
    from goodfetch_foxhound.generated.open_values import (
        BlockCause,
        CrawlHookStage,
        FetchTier,
    )
    from goodfetch_foxhound.generated.operations import (
        AsyncFoxhoundOperations,
        FoxhoundOperations,
    )
    from goodfetch_foxhound.generated.settings import LabelSettings

__all__ = [
    "AfterResponseContext",
    "AsyncAfterResponseContext",
    "AsyncAttemptRun",
    "AsyncBeforeRecordCommitContext",
    "AsyncBeforeRequestContext",
    "AsyncCrawl",
    "AsyncCrawlContext",
    "AsyncPageHookContext",
    "AttemptRun",
    "BeforeRecordCommitContext",
    "BeforeRequestContext",
    "Crawl",
    "CrawlContext",
    "CrawlRequest",
    "Dataset",
    "DatasetRecord",
    "Label",
    "LinkPattern",
    "PageHookContext",
    "RequestChange",
    "ResponseChange",
    "seed",
    "sitemap",
]

P = TypeVar("P")
R = TypeVar("R")
M = TypeVar("M", bound=BaseModel)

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


@final
class AsyncBeforeRequestContext(Generic[P]):
    """Context given to an async `before_request` Hook in code (ADR 0104)."""

    def __init__(
        self,
        request: CrawlRequest[P],
        run: AsyncAttemptRun,
        tier: FetchTier | None,
        previous_error: AttemptError | None,
        ending: HookEnding | None = None,
    ) -> None:
        """Takes the request, attempt-bound Run, tier, previous error and ending."""
        self._request = request
        self._run = run
        self._tier = tier
        self._previous_error = previous_error
        self._ending = ending or HookEnding()

    @property
    def request(self) -> CrawlRequest[P]:
        """The crawl request about to be fetched, with its typed Payload."""
        return self._request

    @property
    def run(self) -> AsyncAttemptRun:
        """The crawl's Run bound to this attempt."""
        return self._run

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


@final
class BeforeRequestContext(Generic[P]):
    """Context given to a sync `before_request` Hook in code (ADR 0104)."""

    def __init__(
        self,
        request: CrawlRequest[P],
        run: AttemptRun,
        tier: FetchTier | None,
        previous_error: AttemptError | None,
        ending: HookEnding | None = None,
    ) -> None:
        """Takes the request, attempt-bound Run, tier, previous error and ending."""
        self._request = request
        self._run = run
        self._tier = tier
        self._previous_error = previous_error
        self._ending = ending or HookEnding()

    @property
    def request(self) -> CrawlRequest[P]:
        """The crawl request about to be fetched, with its typed Payload."""
        return self._request

    @property
    def run(self) -> AttemptRun:
        """The crawl's Run bound to this attempt."""
        return self._run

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


@final
class AsyncAfterResponseContext(Generic[P]):
    """Context given to an async `after_response` Hook in code (ADR 0104)."""

    def __init__(
        self,
        request: CrawlRequest[P],
        run: AsyncAttemptRun,
        tier: FetchTier | None,
        response: AsyncResponse,
        ending: HookEnding | None = None,
    ) -> None:
        """Takes the request, attempt-bound Run, tier, final response and ending."""
        self._request = request
        self._run = run
        self._tier = tier
        self._response = response
        self._ending = ending or HookEnding()

    @property
    def request(self) -> CrawlRequest[P]:
        """The crawl request for this attempt, with its typed Payload."""
        return self._request

    @property
    def run(self) -> AsyncAttemptRun:
        """The crawl's Run bound to this attempt."""
        return self._run

    def tier(self) -> FetchTier | None:
        """The fetch tier running this attempt, when known."""
        return self._tier

    @property
    def response(self) -> AsyncResponse:
        """The final response after redirects."""
        return self._response

    def block(self, cause: BlockCause, message: str | None = None) -> NoReturn:
        """Ends the attempt `blocked` with `cause` and optional `message` (ADR 0104)."""
        self._ending.end(block_ending_wire(cause, message), "blocked")

    def retry(self, message: str) -> NoReturn:
        """Ends the attempt with `retry_requested` and `message` (ADR 0104)."""
        self._ending.end({"kind": "retry", "message": message}, "retry_requested")


@final
class AfterResponseContext(Generic[P]):
    """Context given to a sync `after_response` Hook in code (ADR 0104)."""

    def __init__(
        self,
        request: CrawlRequest[P],
        run: AttemptRun,
        tier: FetchTier | None,
        response: Response,
        ending: HookEnding | None = None,
    ) -> None:
        """Takes the request, attempt-bound Run, tier, final response and ending."""
        self._request = request
        self._run = run
        self._tier = tier
        self._response = response
        self._ending = ending or HookEnding()

    @property
    def request(self) -> CrawlRequest[P]:
        """The crawl request for this attempt, with its typed Payload."""
        return self._request

    @property
    def run(self) -> AttemptRun:
        """The crawl's Run bound to this attempt."""
        return self._run

    def tier(self) -> FetchTier | None:
        """The fetch tier running this attempt, when known."""
        return self._tier

    @property
    def response(self) -> Response:
        """The final response after redirects."""
        return self._response

    def block(self, cause: BlockCause, message: str | None = None) -> NoReturn:
        """Ends the attempt `blocked` with `cause` and optional `message` (ADR 0104)."""
        self._ending.end(block_ending_wire(cause, message), "blocked")

    def retry(self, message: str) -> NoReturn:
        """Ends the attempt with `retry_requested` and `message` (ADR 0104)."""
        self._ending.end({"kind": "retry", "message": message}, "retry_requested")


@final
class AsyncPageHookContext(Generic[P]):
    """Context given to an async page-stage Hook in code (ADR 0104)."""

    def __init__(
        self,
        request: CrawlRequest[P],
        run: AsyncAttemptRun,
        tier: FetchTier | None,
        stage: CrawlHookStage,
        page: AsyncPage,
    ) -> None:
        """Takes the request, attempt-bound Run, tier, stage and page."""
        self._request = request
        self._run = run
        self._tier = tier
        self._stage = stage
        self._page = page

    @property
    def request(self) -> CrawlRequest[P]:
        """The crawl request for this attempt, with its typed Payload."""
        return self._request

    @property
    def run(self) -> AsyncAttemptRun:
        """The crawl's Run bound to this attempt."""
        return self._run

    def tier(self) -> FetchTier | None:
        """The fetch tier running this attempt, when known."""
        return self._tier

    @property
    def stage(self) -> CrawlHookStage:
        """The page Hook stage currently running."""
        return self._stage

    @property
    def page(self) -> AsyncPage:
        """Collie's page for this attempt."""
        return self._page


@final
class PageHookContext(Generic[P]):
    """Context given to a sync page-stage Hook in code (ADR 0104)."""

    def __init__(
        self,
        request: CrawlRequest[P],
        run: AttemptRun,
        tier: FetchTier | None,
        stage: CrawlHookStage,
        page: Page,
    ) -> None:
        """Takes the request, attempt-bound Run, tier, stage and page."""
        self._request = request
        self._run = run
        self._tier = tier
        self._stage = stage
        self._page = page

    @property
    def request(self) -> CrawlRequest[P]:
        """The crawl request for this attempt, with its typed Payload."""
        return self._request

    @property
    def run(self) -> AttemptRun:
        """The crawl's Run bound to this attempt."""
        return self._run

    def tier(self) -> FetchTier | None:
        """The fetch tier running this attempt, when known."""
        return self._tier

    @property
    def stage(self) -> CrawlHookStage:
        """The page Hook stage currently running."""
        return self._stage

    @property
    def page(self) -> Page:
        """Collie's page for this attempt."""
        return self._page


@final
class AsyncBeforeRecordCommitContext(Generic[R]):
    """Context given to an async `before_record_commit` Hook in code (ADR 0104)."""

    def __init__(
        self,
        request: CrawlRequest[object],
        run: AsyncAttemptRun,
        dataset: str,
        record: R,
        ending: HookEnding | None = None,
    ) -> None:
        """Takes the request, attempt-bound Run, Dataset name, Record and ending."""
        self._request = request
        self._run = run
        self._dataset = dataset
        self._record = record
        self._ending = ending or HookEnding()

    @property
    def request(self) -> CrawlRequest[object]:
        """The crawl request whose attempt staged this Record."""
        return self._request

    @property
    def run(self) -> AsyncAttemptRun:
        """The crawl's Run bound to this attempt."""
        return self._run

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


@final
class BeforeRecordCommitContext(Generic[R]):
    """Context given to a sync `before_record_commit` Hook in code (ADR 0104)."""

    def __init__(
        self,
        request: CrawlRequest[object],
        run: AttemptRun,
        dataset: str,
        record: R,
        ending: HookEnding | None = None,
    ) -> None:
        """Takes the request, attempt-bound Run, Dataset name, Record and ending."""
        self._request = request
        self._run = run
        self._dataset = dataset
        self._record = record
        self._ending = ending or HookEnding()

    @property
    def request(self) -> CrawlRequest[object]:
        """The crawl request whose attempt staged this Record."""
        return self._request

    @property
    def run(self) -> AttemptRun:
        """The crawl's Run bound to this attempt."""
        return self._run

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
        """`enqueue`'s params: `url` under `label`, with its Payload and options.

        Raises:
            LabelUnknownError: `label` is another crawl's.
            PayloadInvalidError: `payload` is not JSON, or its Label's model
                refuses it.
        """
        fields = {
            **self.lease(),
            "page_id": self.page_id,
            "url": url,
            "label": declared_label(self.crawl, label),
            **_payload_field(label, payload),
            **options,
        }
        return CrawlRequestEnqueueParams.model_construct(None, **fields)

    def links_params(self, locator: AsyncLocator | Locator) -> CrawlRequestLinksParams:
        """`crawl_request.links`'s params: the elements `locator` matches."""
        fields = {**self.lease(), "locator": _locator_id(locator)}
        return CrawlRequestLinksParams.model_construct(None, **fields)

    def enqueue_links_params(
        self,
        locator: AsyncLocator | Locator,
        label: Label[Any],
        payload: object,
        options: dict[str, object],
        answers: Sequence[object] | None = None,
    ) -> CrawlRequestEnqueueLinksParams:
        """`enqueue_links`'s params: the links `locator` matches, under `label`.

        `answers`, in `payload`'s place, are a Payload function's answers,
        one for each element `crawl_request.links` read, `None` leaving its
        link out.

        Raises:
            LabelUnknownError: `label` is another crawl's.
            PayloadInvalidError: `payload`, or one of `answers`, is not
                JSON, or its Label's model refuses it.
        """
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

    def kept_response_params(
        self, url: UrlMatcher, timeout: timedelta | NotGiven | None
    ) -> CrawlRequestKeptResponseParams:
        """`crawl_request.kept_response`'s params: `url` and optional `timeout`."""
        fields: dict[str, object] = {**self.lease(), "url": url}
        if not isinstance(timeout, NotGiven):
            fields["timeout"] = timeout_of(timeout, "timeout.wait")
        return CrawlRequestKeptResponseParams.model_construct(None, **fields)

    def kept_responses_params(
        self, url: UrlMatcher | None
    ) -> CrawlRequestKeptResponsesParams:
        """`crawl_request.kept_responses`'s params: optional `url` filter."""
        fields: dict[str, object] = {**self.lease()}
        if url is not None:
            fields["url"] = url
        return CrawlRequestKeptResponsesParams.model_construct(None, **fields)

    def push(self, dataset: Dataset[R], records: R | list[R]) -> _Push:
        """`push`'s Records, one or a list of them, as the program checked them.

        A Record that is not JSON, or that its Dataset's model would not
        parse back, is refused here (ADR 0103); a hand-written JSON Schema
        is the engine's to check, so no Record is checked twice against one.
        """
        # A Record is a JSON object, never a list, so a list is the Records
        # of one push.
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


def _record_on_wire(codec: SchemaCodec[Any] | None, record: object) -> JSONValue:
    """`record` as the wire carries it, through its Dataset's codec when it has one.

    Raises:
        ValueNotJSONError: Something in it is not JSON.
        SchemaRejectedError: Its Dataset's model would not parse it back.
    """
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
        """The `record_invalid` of the Records the program refused, and the engine's.

        `engine` is the engine's `record_invalid` of the Records sent, when
        it refused any: it names each by its position among those sent, so
        each is named again by its position in the push.
        """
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
        return RecordInvalidError(
            f"the Dataset {self.dataset} did not stage {named}",
            fix="Push Records its Dataset's schema accepts, made of JSON values "
            "only, each holding every field of its Dataset's key.",
            details={
                "dataset": self.dataset,
                "records": [record.model_dump(mode="json") for record in records],
            },
        )


class AsyncCommittedReads(Protocol):
    """What an `AsyncAttemptRun` reads its Run's committed Records through.

    Each read is bounded to what had committed when it was sent, so it ends
    on a live Run whose attempt the handler holds (ADR 0103).
    """

    def records(
        self, dataset: Dataset[R], after: int | None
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

    def build_seed(
        self,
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
        """Builds and validates one seed against this crawl."""
        ...


class CommittedReads(Protocol):
    """What an `AttemptRun` reads its Run's committed Records through.

    Each read is bounded as `AsyncCommittedReads` says, and read from a
    handler's thread.
    """

    def records(
        self, dataset: Dataset[R], after: int | None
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

    def build_seed(
        self,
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
        """Builds and validates one seed against this crawl."""
        ...


@final
class AsyncAttemptRun:
    """A crawl's Run bound to one attempt of an `AsyncCrawl` handler: `ctx.run`.

    What is written through it is staged with the attempt, so it commits
    with the attempt's Records and enqueues when the handler returns, and is
    discarded with them when the attempt ends any other way (ADRs 0093 and
    0103).

    The trap: the program's own Run value, the one `start_crawl` answered,
    captured by a handler from the code around it, is not bound. What a
    handler writes through it commits at once, outside the attempt's lease,
    and again on every attempt that runs the handler, discarded ones
    included. Write through it only state that must outlive a failed
    attempt. A program never constructs one.
    """

    def __init__(
        self,
        run_id: str,
        key_value_store: AsyncKeyValueStore,
        reads: AsyncCommittedReads,
    ) -> None:
        """Takes the Run's ID, its attempt-bound Key-value store and its reads."""
        self._id = run_id
        self._reads = reads
        self.key_value_store = key_value_store
        """The Run's Key-value store, its writes staged with the attempt.

        A read sees the attempt's own writes first; other attempts and the
        program's own Run value see them once they commit, and `keys` lists
        committed keys only. Once the attempt ends, each call fails.
        """

    @property
    def id(self) -> str:
        """The Run's ID, read without a round trip."""
        return self._id

    def records(
        self, dataset: Dataset[R], *, after: int | None = None
    ) -> AsyncSequence[DatasetRecord[R]]:
        """The Records of `dataset` committed when it is called, read with `async for`.

        Reads, in number order, what had committed in the attempt's Run,
        from the first Record or past `after`, the number a reader last
        handled, and ends once it has read them: unlike the program's own
        Run value's `records`, it never waits for a Record to come, since the
        Run does not end while the attempt holds it, and the attempt's own
        Records commit only once its handler returns (ADR 0103). Each
        Record's `value` is the Dataset's own type; a Record its model
        refuses ends the read with `RecordInvalidError` naming its `number`,
        once the Records before it are read. A Dataset the crawl does not
        declare fails with `dataset_unknown`.

        Experimental: outside semver until it is promoted (ADR 0030).

        Leaving an `async with` block, `aclose()` or releasing it cancel the
        read at once.
        """
        return self._reads.records(dataset, after)

    def rejected_records(
        self, dataset: Dataset[Any], *, after: int | None = None
    ) -> AsyncSequence[RejectedRecord]:
        """The rejected Records of `dataset` committed when it is called.

        Reads, with `async for`, the entries of the Dataset's rejection
        table that had committed, from the first or past `after`, the number
        a reader last handled, and ends once it has read them, without
        waiting for the next commit (ADRs 0103, 0104). Each entry's `data` is
        the Record's JSON as it was pushed, never parsed. A Dataset the crawl
        does not declare fails with `dataset_unknown`.

        Experimental: outside semver until it is promoted (ADR 0030).

        Leaving an `async with` block, `aclose()` or releasing it cancel the
        read at once.
        """
        return self._reads.rejected_records(dataset, after)

    @overload
    async def add_seed(
        self, seed_or_url: RequestSeed | SitemapSeed | SyndicationSeed
    ) -> Enqueued: ...
    @overload
    async def add_seed(
        self,
        seed_or_url: str,
        label: Label[None] | str,
        *,
        method: str | None = None,
        body: bytes | None = None,
        headers: Mapping[str, str] | None = None,
        priority: int | None = None,
        forefront: bool | None = None,
        key: str | None = None,
    ) -> Enqueued: ...
    @overload
    async def add_seed(
        self,
        seed_or_url: str,
        label: Label[M],
        payload: M,
        *,
        method: str | None = None,
        body: bytes | None = None,
        headers: Mapping[str, str] | None = None,
        priority: int | None = None,
        forefront: bool | None = None,
        key: str | None = None,
    ) -> Enqueued: ...
    @overload
    async def add_seed(
        self,
        seed_or_url: str,
        label: Label[JSONObject],
        payload: JSONObject,
        *,
        method: str | None = None,
        body: bytes | None = None,
        headers: Mapping[str, str] | None = None,
        priority: int | None = None,
        forefront: bool | None = None,
        key: str | None = None,
    ) -> Enqueued: ...
    async def add_seed(
        self,
        seed_or_url: RequestSeed | SitemapSeed | SyndicationSeed | str,
        label: Label[Any] | str | None = None,
        payload: object = None,
        *,
        method: str | None = None,
        body: bytes | None = None,
        headers: Mapping[str, str] | None = None,
        priority: int | None = None,
        forefront: bool | None = None,
        key: str | None = None,
    ) -> Enqueued:
        """Adds one seed staged with this attempt (`run.add_seed`, ADR 0093).

        Adds one seed to a running crawl, `run.addSeed`, admitted and answered
        as soon as the Run state accepts it (written with the next Run-state
        batch at the default durability, or committed before answering at
        `full`), and answers as an enqueue does: added, with its crawl request's
        ID and its URL as parsed, or not added, with its reason (`duplicate`,
        `unsupported_scheme`, `invalid_url` or a cap's name). A relative seed is
        `invalid_url`. An idle `crawl.keep_alive` crawl takes it and goes on.
        Through a handler's context, naming its `attempt`, it is staged with
        that attempt: once the attempt ended it fails with `attempt_ended`. A
        Run this engine does not run as a live crawl, or a crawl already ending
        its Run, fails with `run_not_found`.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        candidate = self._reads.build_seed(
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
        return await self._reads.add_seed(candidate)

    def add_seeds(
        self,
        seeds: Iterable[RequestSeed | SitemapSeed | SyndicationSeed]
        | AsyncIterable[RequestSeed | SitemapSeed | SyndicationSeed],
    ) -> AsyncSequence[Enqueued]:
        """Streams seeds staged with this attempt (`run.add_seeds`, ADRs 0024 and 0093).

        Takes a stream of seeds for a running crawl, `run.addSeeds`, and answers
        each as `run.add_seed` does, in order, so a million seeds never sit in
        memory. The engine grants the call 256 credits with `$/credit`, one seed
        each; the Client sends seeds in `$/seeds {id, seeds, end?}` batches,
        never more than its credits, and the engine admits each batch (staged
        with `attempt` when named, or written with the next Run-state batch at
        default durability), sends its answers in one `$/enqueued {id, answers}`
        and grants as many credits again. Once it answered the batch marked
        `end`, the call answers how many seeds were added and how many were not.
        Cancelling it keeps the seeds already answered. A batch beyond the
        credits granted, or a seed that is no seed, fails the call with
        `invalid_params`; a Run this engine does not run as a live crawl, or a
        crawl already ending its Run, fails with `run_not_found`.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        return self._reads.add_seeds(seeds)


@final
class AttemptRun:
    """A crawl's Run bound to one attempt of a `Crawl` handler: `ctx.run`.

    What is written through it is staged with the attempt, and the program's
    own Run value, captured by a handler, is not bound, as `AsyncAttemptRun`
    says. A program never constructs one.
    """

    def __init__(
        self, run_id: str, key_value_store: KeyValueStore, reads: CommittedReads
    ) -> None:
        """Takes the Run's ID, its attempt-bound Key-value store and its reads."""
        self._id = run_id
        self._reads = reads
        self.key_value_store = key_value_store
        """The Run's Key-value store, its writes staged with the attempt.

        A read sees the attempt's own writes first; other attempts and the
        program's own Run value see them once they commit, and `keys` lists
        committed keys only. Once the attempt ends, each call fails.
        """

    @property
    def id(self) -> str:
        """The Run's ID, read without a round trip."""
        return self._id

    def records(
        self, dataset: Dataset[R], *, after: int | None = None
    ) -> ReadSequence[DatasetRecord[R]]:
        """The Records of `dataset` committed when it is called, read with `for`.

        Reads, in number order, what had committed in the attempt's Run,
        from the first Record or past `after`, the number a reader last
        handled, and ends once it has read them: unlike the program's own
        Run value's `records`, it never waits for a Record to come, since the
        Run does not end while the attempt holds it, and the attempt's own
        Records commit only once its handler returns (ADR 0103). Each
        Record's `value` is the Dataset's own type; a Record its model
        refuses ends the read with `RecordInvalidError` naming its `number`,
        once the Records before it are read. A Dataset the crawl does not
        declare fails with `dataset_unknown`.

        Experimental: outside semver until it is promoted (ADR 0030).

        Leaving a `with` block, `close()` or releasing it cancel the read at
        once.
        """
        return self._reads.records(dataset, after)

    def rejected_records(
        self, dataset: Dataset[Any], *, after: int | None = None
    ) -> ReadSequence[RejectedRecord]:
        """The rejected Records of `dataset` committed when it is called.

        Reads, with `for`, the entries of the Dataset's rejection table that
        had committed, from the first or past `after`, the number a reader
        last handled, and ends once it has read them, without waiting for the
        next commit (ADRs 0103, 0104). Each entry's `data` is the Record's
        JSON as it was pushed, never parsed. A Dataset the crawl does not
        declare fails with `dataset_unknown`.

        Experimental: outside semver until it is promoted (ADR 0030).

        Leaving a `with` block, `close()` or releasing it cancel the read at
        once.
        """
        return self._reads.rejected_records(dataset, after)

    @overload
    def add_seed(
        self, seed_or_url: RequestSeed | SitemapSeed | SyndicationSeed
    ) -> Enqueued: ...
    @overload
    def add_seed(
        self,
        seed_or_url: str,
        label: Label[None] | str,
        *,
        method: str | None = None,
        body: bytes | None = None,
        headers: Mapping[str, str] | None = None,
        priority: int | None = None,
        forefront: bool | None = None,
        key: str | None = None,
    ) -> Enqueued: ...
    @overload
    def add_seed(
        self,
        seed_or_url: str,
        label: Label[M],
        payload: M,
        *,
        method: str | None = None,
        body: bytes | None = None,
        headers: Mapping[str, str] | None = None,
        priority: int | None = None,
        forefront: bool | None = None,
        key: str | None = None,
    ) -> Enqueued: ...
    @overload
    def add_seed(
        self,
        seed_or_url: str,
        label: Label[JSONObject],
        payload: JSONObject,
        *,
        method: str | None = None,
        body: bytes | None = None,
        headers: Mapping[str, str] | None = None,
        priority: int | None = None,
        forefront: bool | None = None,
        key: str | None = None,
    ) -> Enqueued: ...
    def add_seed(
        self,
        seed_or_url: RequestSeed | SitemapSeed | SyndicationSeed | str,
        label: Label[Any] | str | None = None,
        payload: object = None,
        *,
        method: str | None = None,
        body: bytes | None = None,
        headers: Mapping[str, str] | None = None,
        priority: int | None = None,
        forefront: bool | None = None,
        key: str | None = None,
    ) -> Enqueued:
        """Adds one seed staged with this attempt (`run.add_seed`, ADR 0093).

        Adds one seed to a running crawl, `run.addSeed`, admitted and answered
        as soon as the Run state accepts it (written with the next Run-state
        batch at the default durability, or committed before answering at
        `full`), and answers as an enqueue does: added, with its crawl request's
        ID and its URL as parsed, or not added, with its reason (`duplicate`,
        `unsupported_scheme`, `invalid_url` or a cap's name). A relative seed is
        `invalid_url`. An idle `crawl.keep_alive` crawl takes it and goes on.
        Through a handler's context, naming its `attempt`, it is staged with
        that attempt: once the attempt ended it fails with `attempt_ended`. A
        Run this engine does not run as a live crawl, or a crawl already ending
        its Run, fails with `run_not_found`.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        candidate = self._reads.build_seed(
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
        return self._reads.add_seed(candidate)

    def add_seeds(
        self, seeds: Iterable[RequestSeed | SitemapSeed | SyndicationSeed]
    ) -> ReadSequence[Enqueued]:
        """Streams seeds staged with this attempt (`run.add_seeds`, ADRs 0024 and 0093).

        Takes a stream of seeds for a running crawl, `run.addSeeds`, and answers
        each as `run.add_seed` does, in order, so a million seeds never sit in
        memory. The engine grants the call 256 credits with `$/credit`, one seed
        each; the Client sends seeds in `$/seeds {id, seeds, end?}` batches,
        never more than its credits, and the engine admits each batch (staged
        with `attempt` when named, or written with the next Run-state batch at
        default durability), sends its answers in one `$/enqueued {id, answers}`
        and grants as many credits again. Once it answered the batch marked
        `end`, the call answers how many seeds were added and how many were not.
        Cancelling it keeps the seeds already answered. A batch beyond the
        credits granted, or a seed that is no seed, fails the call with
        `invalid_params`; a Run this engine does not run as a live crawl, or a
        crawl already ending its Run, fails with `run_not_found`.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        return self._reads.add_seeds(seeds)


@final
class AsyncCrawlContext(Generic[P]):
    """What an `AsyncCrawl` handler's attempt at one work item holds (ADR 0093).

    `P` is the type of its Label's Payload. Once the attempt ends, or its
    Run is closed, each call fails.
    """

    def __init__(
        self,
        request: CrawlRequest[P],
        attempt: HandlerAttempt,
        run: AsyncAttemptRun,
        operations: AsyncFoxhoundOperations,
        page: AsyncPage,
        page_host: AsyncHandleHost[PageId],
        host: AsyncHandleHost[RunId],
        response: AsyncResponse,
        tier: FetchTier,
    ) -> None:
        """Takes the attempt's request, lease, Run, calls, page, response and tier."""
        self._request = request
        self._attempt = attempt
        self._run = run
        self._operations = operations
        self._page = page
        self._page_host = page_host
        self._host = host
        self._response = response
        self._tier = tier

    @property
    def request(self) -> CrawlRequest[P]:
        """The crawl request the attempt handles, its Payload typed by its Label."""
        return self._request

    @property
    def run(self) -> AsyncAttemptRun:
        """The crawl's Run bound to this attempt, not the program's own Run value.

        Its Key-value store's writes are staged with the attempt (ADR 0093).
        """
        return self._run

    @property
    def page(self) -> AsyncPage:
        """Already navigated.

        The handler runs once the request's navigation has happened, so a
        route set on this page applies from its next navigation. To keep a
        resource kind from loading on every request, set
        `browser.block_resources`, which acts before each navigation (ADR
        0117). The work item's page: a Collie `AsyncPage`, on every fetch
        tier (ADR 0093).

        When the Label's `crawl.content_types` accepts a non-document type
        (such as `application/pdf`), the page holds no document: document
        calls (locators, `content()`, `evaluate`, screenshots, AI verbs)
        fail at once with `ResponseNotDocumentError` naming the type and
        pointing at `ctx.response`, never escalating, while
        `ctx.response.body()` holds the bytes and no download starts
        (ADR 0119). A handler's own `goto` or `reload` is not checked by
        `crawl.content_types`: navigating to a non-document response returns
        its response with its body, starts no download, and leaves the page
        holding no document until another navigation loads HTML or XHTML.
        """
        return self._page

    @property
    def response(self) -> AsyncResponse:
        """The main document's final `AsyncResponse` (ADRs 0093, 0118, 0119)."""
        return self._response

    def tier(self) -> FetchTier:
        """The fetch tier serving this attempt, as an open string (ADR 0093)."""
        return self._tier

    def skip(self, message: str) -> NoReturn:
        """Skips the request (`skipped`, reason `handler`) (ADR 0093)."""
        self._attempt.end("skipped", message)

    def retry(self, message: str) -> NoReturn:
        """Ends the attempt with `retry_requested` (ADR 0093)."""
        self._attempt.end("retry", message)

    @overload
    async def enqueue(
        self,
        url: str,
        label: Label[None],
        *,
        method: str | None = None,
        body: bytes | None = None,
        headers: Mapping[str, str] | None = None,
        priority: int | None = None,
        forefront: bool | None = None,
        key: str | None = None,
    ) -> Enqueued: ...
    @overload
    async def enqueue(
        self,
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
    ) -> Enqueued: ...
    @overload
    async def enqueue(
        self,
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
    ) -> Enqueued: ...
    async def enqueue(
        self,
        url: str,
        label: Label[Any],
        payload: object = None,
        *,
        method: str | None = None,
        body: bytes | None = None,
        headers: Mapping[str, str] | None = None,
        priority: int | None = None,
        forefront: bool | None = None,
        key: str | None = None,
    ) -> Enqueued:
        """Adds a request to the crawl, handled under `label`, with its Payload.

        Adds one request to a crawl from inside a handler's attempt, a
        handler context's `enqueue`, and answers what the Frontier did with
        it: added, with its crawl request's ID and its URL as parsed, or not
        added, with its reason (`duplicate`, `out_of_scope`,
        `unsupported_scheme`, `invalid_url`, `max_depth`, `max_requests`,
        `path_budget` or a URL cap's name). A relative URL resolves against
        the document's base URL: its `<base href>`, resolved against the URL
        the document was reached at after its redirects, or that URL itself.
        A request is `duplicate` when one of its identity was already
        admitted: its method, its URL's key (the fragment, `utm_*`, `gclid`,
        `fbclid`, empty pairs and `;jsessionid=` dropped, the parameters
        sorted) and its body's hash, or the `key` the program declares in
        their place; it is still fetched at its own URL. The request sits one
        level deeper than the one whose attempt added it. An attempt whose
        lease no longer holds fails with `attempt_ended`.

        The request goes under `label`, and its Payload comes after the
        Label only when the Label has one (ADR 0082). `headers` are sent on
        that request's fetch across every tier; forbidden headers (`Host`,
        `Cookie`, `Authorization`, `Proxy-*` and `X-HTTP-Method-Override`
        aliases) fail with `header_forbidden`, and headers do not enter
        request deduplication.

        Experimental: outside semver until it is promoted (ADR 0030).

        Raises:
            LabelUnknownError: `label` is another crawl's.
            PayloadInvalidError: `payload` is not JSON, or its Label's model
                refuses it, each issue named by its path; nothing is sent.
        """
        warn_entry(
            "crawl_request.enqueue", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS
        )
        self._attempt.ensure_running()
        options = _request_options(method, body, headers, priority, forefront, key)
        params = self._attempt.enqueue_params(url, label, payload, options)
        return await self._operations.crawl_request_enqueue(params)

    @overload
    async def enqueue_links(
        self,
        locator: AsyncLocator,
        label: Label[None],
        *,
        include: Sequence[LinkPattern] | None = None,
        exclude: Sequence[LinkPattern] | None = None,
        limit: int | None = None,
        priority: int | None = None,
    ) -> EnqueuedLinks: ...
    @overload
    async def enqueue_links(
        self,
        locator: AsyncLocator,
        label: Label[M],
        payload: M | Callable[[MatchedLink], M | Awaitable[M | None] | None],
        *,
        include: Sequence[LinkPattern] | None = None,
        exclude: Sequence[LinkPattern] | None = None,
        limit: int | None = None,
        priority: int | None = None,
    ) -> EnqueuedLinks: ...
    @overload
    async def enqueue_links(
        self,
        locator: AsyncLocator,
        label: Label[JSONObject],
        payload: JSONObject
        | Callable[[MatchedLink], JSONObject | Awaitable[JSONObject | None] | None],
        *,
        include: Sequence[LinkPattern] | None = None,
        exclude: Sequence[LinkPattern] | None = None,
        limit: int | None = None,
        priority: int | None = None,
    ) -> EnqueuedLinks: ...
    async def enqueue_links(
        self,
        locator: AsyncLocator,
        label: Label[Any],
        payload: object = None,
        *,
        include: Sequence[LinkPattern] | None = None,
        exclude: Sequence[LinkPattern] | None = None,
        limit: int | None = None,
        priority: int | None = None,
    ) -> EnqueuedLinks:
        """Adds each link `locator` matches to the crawl, under `label`.

        Adds every link a locator matches on the page a handler's attempt was
        given, a handler context's `enqueueLinks`, each a `GET` of its `href`
        resolved against the document's base URL (its `<base href>`, resolved
        against the URL the document was reached at after its redirects, or
        that URL itself), its query percent-encoded in the document's
        encoding as a browser encodes it, and answers each matched element in
        document order: added, with its crawl request's ID and URL; not
        added, with its reason, as `crawl_request.enqueue` answers; `no_link`
        for an element without an `href`; or `skipped_by_payload` for one
        whose entry in `payloads` is `null`. Every link takes `payload`, or
        its own entry of `payloads`, the program's Payload function's answers
        for the elements `crawl_request.links` read; a Payload that does not
        fit its Label fails the call with `payload_invalid` and adds none.
        `limit` adds at most that many links: once they are added, each later
        element whose link the Frontier would judge is not added, with
        `link_limit`. `include` and `exclude` only narrow the crawl's scope; a
        pattern the engine cannot match fails with `pattern_unsupported`. A
        page no fetch tier serves fails with `closed`, and an attempt whose
        lease no longer holds with `attempt_ended`.

        The links go under `label`, each with the Payload that follows it when
        the Label has one (ADR 0093): one Payload for every link, or a Payload
        function, plain or `async`, which reads each matched element first
        (`crawl_request.links`) and answers its link's Payload, or `None` to
        leave it out. `include` lists URL patterns, globs as
        `crawl.scope.include`'s, of which a link must match one, `exclude`
        those it must match none of, and `priority` places them in the
        Frontier as `enqueue`'s does.

        Experimental: outside semver until it is promoted (ADR 0030).

        Raises:
            LabelUnknownError: `label` is another crawl's; nothing is sent.
            PayloadInvalidError: `payload`, or a Payload its function answers,
                is not JSON, or its Label's model refuses it, each issue named
                by its path; no link is added.
        """
        warn_entry(
            "crawl_request.enqueue_links",
            EXPERIMENTAL_OPERATIONS,
            DEPRECATED_OPERATIONS,
        )
        self._attempt.ensure_running()
        options = _links_options(include, exclude, limit, priority)
        answers: list[object] | None = None
        if callable(payload):
            declared_label(self._attempt.crawl, label)
            read = await self._operations.crawl_request_links(
                self._attempt.links_params(locator)
            )
            answers = []
            for link in read.links:
                answer = payload(link)
                answers.append(await answer if inspect.isawaitable(answer) else answer)
        params = self._attempt.enqueue_links_params(
            locator, label, payload, options, answers
        )
        return await self._operations.crawl_request_enqueue_links(params)

    async def push(self, dataset: Dataset[R], records: R | list[R]) -> None:
        """Pushes one Record, or a list of them, to `dataset` (ADR 0103).

        Pushes one Record or several, in one message, into a Dataset the
        crawl declares from inside a handler's attempt, a handler context's
        `push`, and answers once they are staged: they commit once with the
        attempt's other outputs when the handler returns, and are discarded
        with them when the attempt ends any other way. Each Record is checked
        first. A push of no Record fails with `invalid_params`. A Dataset the
        crawl does not declare fails with `dataset_unknown`, and none of the
        Records is staged. A Record that is no JSON object, has a top-level
        field whose name starts with `#` (reserved for the engine), fails its
        Dataset's JSON Schema or lacks one of its key's fields is not staged:
        its rejection is staged instead, entering the Dataset's rejection
        table (`run.rejected_records`) if the attempt commits, while the
        Records that hold are staged and the attempt keeps what it staged
        before; the call then fails with `record_invalid`, naming each such
        Record by its position in the list and each of its issues by its
        path. An attempt that already ended fails with `attempt_ended`.

        Each Record is checked in the program first: one that is not JSON,
        or that its Dataset's model would not parse back, is never sent,
        and the call fails with `record_invalid` once the others are
        staged, naming each refused Record by its position in the push, the
        engine's refusals included. Caught, the attempt keeps what it
        staged; escaped, it fails the request, which is not retried. An
        empty list sends nothing, so it never fails with `invalid_params`.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_entry("crawl_request.push", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
        self._attempt.ensure_running()
        push = self._attempt.push(dataset, records)
        if push.params is not None:
            try:
                await self._operations.crawl_request_push(push.params)
            except RecordInvalidError as engine:
                if not push.refused:
                    raise
                raise push.refusal(engine) from engine
        if push.refused:
            raise push.refusal(None)

    async def kept_response(
        self,
        url: UrlMatcher,
        *,
        timeout: timedelta | NotGiven | None = not_given,
    ) -> AsyncResponse:
        """Returns the first kept response matching `url` (ADRs 0110 and 0121).

        Returns the first kept response of the crawl request's own page whose
        URL matches `url`, in arrival order, waiting under `timeout.wait` for
        one to arrive from the start of the request's navigation (redirects and
        service workers included) until its attempt ends (ADRs 0110 and 0121).
        The response's body is read with `response.body`, raising
        `body_unavailable` naming `fetch.kept_responses.max_size` when it passed
        the cap. On a Label that sets no `fetch.kept_responses.urls`, fails at
        once with `responses_not_kept`. On `http` or `browser_fetch`, escalates
        under `fetch.tier: auto` and fails with `browser_required` under a
        forced tier. Past `timeout`, raises `deadline_exceeded` naming
        `timeout.wait` and the matcher, with a fix naming
        `fetch.kept_responses.urls`. Fails with `attempt_ended` once the attempt
        ends.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_entry(
            "crawl_request.kept_response",
            EXPERIMENTAL_OPERATIONS,
            DEPRECATED_OPERATIONS,
        )
        self._attempt.ensure_running()
        params = self._attempt.kept_response_params(url, timeout)
        answer = await self._host.call(
            "crawl_request.kept_response", params, timeout_setting="timeout.wait"
        )
        return AsyncResponse(self._page_host, result_of(PageResponse, answer))

    async def kept_responses(
        self,
        url: UrlMatcher | None = None,
    ) -> list[AsyncResponse]:
        """Lists the kept responses kept so far (ADRs 0110 and 0121).

        Lists the kept responses of the crawl request's own page kept so far,
        optionally filtered by `url`, in arrival order and without waiting
        (ADRs 0110 and 0121). Each response's body is read with `response.body`,
        raising `body_unavailable` naming `fetch.kept_responses.max_size` when
        it passed the cap. On a Label that sets no `fetch.kept_responses.urls`,
        fails at once with `responses_not_kept`. On `http` or `browser_fetch`,
        escalates under `fetch.tier: auto` and fails with `browser_required`
        under a forced tier. Fails with `attempt_ended` once the attempt ends.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_entry(
            "crawl_request.kept_responses",
            EXPERIMENTAL_OPERATIONS,
            DEPRECATED_OPERATIONS,
        )
        self._attempt.ensure_running()
        params = self._attempt.kept_responses_params(url)
        listed = await self._operations.crawl_request_kept_responses(params)
        return [AsyncResponse(self._page_host, r) for r in listed.responses]


@final
class CrawlContext(Generic[P]):
    """What a `Crawl` handler's attempt at one work item holds (ADR 0093).

    `P` is the type of its Label's Payload. Its handler runs on a worker
    thread of the Connection's pool, and each call waits there for its
    answer. Once the attempt ends, or its Run is closed, each call fails.
    """

    def __init__(
        self,
        request: CrawlRequest[P],
        attempt: HandlerAttempt,
        run: AttemptRun,
        operations: FoxhoundOperations,
        page: Page,
        page_host: HandleHost[PageId],
        host: HandleHost[RunId],
        response: Response,
        tier: FetchTier,
    ) -> None:
        """Takes the attempt's request, lease, Run, calls, page, response and tier."""
        self._request = request
        self._attempt = attempt
        self._run = run
        self._operations = operations
        self._page = page
        self._page_host = page_host
        self._host = host
        self._response = response
        self._tier = tier

    @property
    def request(self) -> CrawlRequest[P]:
        """The crawl request the attempt handles, its Payload typed by its Label."""
        return self._request

    @property
    def run(self) -> AttemptRun:
        """The crawl's Run bound to this attempt, not the program's own Run value.

        Its Key-value store's writes are staged with the attempt (ADR 0093).
        """
        return self._run

    @property
    def page(self) -> Page:
        """Already navigated.

        The handler runs once the request's navigation has happened, so a
        route set on this page applies from its next navigation. To keep a
        resource kind from loading on every request, set
        `browser.block_resources`, which acts before each navigation (ADR
        0117). The work item's page: a Collie `Page`, on every fetch tier
        (ADR 0093).

        When the Label's `crawl.content_types` accepts a non-document type
        (such as `application/pdf`), the page holds no document: document
        calls (locators, `content()`, `evaluate`, screenshots, AI verbs)
        fail at once with `ResponseNotDocumentError` naming the type and
        pointing at `ctx.response`, never escalating, while
        `ctx.response.body()` holds the bytes and no download starts
        (ADR 0119). A handler's own `goto` or `reload` is not checked by
        `crawl.content_types`: navigating to a non-document response returns
        its response with its body, starts no download, and leaves the page
        holding no document until another navigation loads HTML or XHTML.
        """
        return self._page

    @property
    def response(self) -> Response:
        """The main document's final `Response` (ADRs 0093, 0118, 0119)."""
        return self._response

    def tier(self) -> FetchTier:
        """The fetch tier serving this attempt, as an open string (ADR 0093)."""
        return self._tier

    def skip(self, message: str) -> NoReturn:
        """Skips the request (`skipped`, reason `handler`) (ADR 0093)."""
        self._attempt.end("skipped", message)

    def retry(self, message: str) -> NoReturn:
        """Ends the attempt with `retry_requested` (ADR 0093)."""
        self._attempt.end("retry", message)

    @overload
    def enqueue(
        self,
        url: str,
        label: Label[None],
        *,
        method: str | None = None,
        body: bytes | None = None,
        headers: Mapping[str, str] | None = None,
        priority: int | None = None,
        forefront: bool | None = None,
        key: str | None = None,
    ) -> Enqueued: ...
    @overload
    def enqueue(
        self,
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
    ) -> Enqueued: ...
    @overload
    def enqueue(
        self,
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
    ) -> Enqueued: ...
    def enqueue(
        self,
        url: str,
        label: Label[Any],
        payload: object = None,
        *,
        method: str | None = None,
        body: bytes | None = None,
        headers: Mapping[str, str] | None = None,
        priority: int | None = None,
        forefront: bool | None = None,
        key: str | None = None,
    ) -> Enqueued:
        """Adds a request to the crawl, handled under `label`, with its Payload.

        Adds one request to a crawl from inside a handler's attempt, a
        handler context's `enqueue`, and answers what the Frontier did with
        it: added, with its crawl request's ID and its URL as parsed, or not
        added, with its reason (`duplicate`, `out_of_scope`,
        `unsupported_scheme`, `invalid_url`, `max_depth`, `max_requests`,
        `path_budget` or a URL cap's name). A relative URL resolves against
        the document's base URL: its `<base href>`, resolved against the URL
        the document was reached at after its redirects, or that URL itself.
        A request is `duplicate` when one of its identity was already
        admitted: its method, its URL's key (the fragment, `utm_*`, `gclid`,
        `fbclid`, empty pairs and `;jsessionid=` dropped, the parameters
        sorted) and its body's hash, or the `key` the program declares in
        their place; it is still fetched at its own URL. The request sits one
        level deeper than the one whose attempt added it. An attempt whose
        lease no longer holds fails with `attempt_ended`.

        The request goes under `label`, and its Payload comes after the
        Label only when the Label has one (ADR 0082). `headers` are sent on
        that request's fetch across every tier; forbidden headers (`Host`,
        `Cookie`, `Authorization`, `Proxy-*` and `X-HTTP-Method-Override`
        aliases) fail with `header_forbidden`, and headers do not enter
        request deduplication.

        Experimental: outside semver until it is promoted (ADR 0030).

        Raises:
            LabelUnknownError: `label` is another crawl's.
            PayloadInvalidError: `payload` is not JSON, or its Label's model
                refuses it, each issue named by its path; nothing is sent.
        """
        warn_entry(
            "crawl_request.enqueue", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS
        )
        self._attempt.ensure_running()
        options = _request_options(method, body, headers, priority, forefront, key)
        params = self._attempt.enqueue_params(url, label, payload, options)
        return self._operations.crawl_request_enqueue(params)

    @overload
    def enqueue_links(
        self,
        locator: Locator,
        label: Label[None],
        *,
        include: Sequence[LinkPattern] | None = None,
        exclude: Sequence[LinkPattern] | None = None,
        limit: int | None = None,
        priority: int | None = None,
    ) -> EnqueuedLinks: ...
    @overload
    def enqueue_links(
        self,
        locator: Locator,
        label: Label[M],
        payload: M | Callable[[MatchedLink], M | None],
        *,
        include: Sequence[LinkPattern] | None = None,
        exclude: Sequence[LinkPattern] | None = None,
        limit: int | None = None,
        priority: int | None = None,
    ) -> EnqueuedLinks: ...
    @overload
    def enqueue_links(
        self,
        locator: Locator,
        label: Label[JSONObject],
        payload: JSONObject | Callable[[MatchedLink], JSONObject | None],
        *,
        include: Sequence[LinkPattern] | None = None,
        exclude: Sequence[LinkPattern] | None = None,
        limit: int | None = None,
        priority: int | None = None,
    ) -> EnqueuedLinks: ...
    def enqueue_links(
        self,
        locator: Locator,
        label: Label[Any],
        payload: object = None,
        *,
        include: Sequence[LinkPattern] | None = None,
        exclude: Sequence[LinkPattern] | None = None,
        limit: int | None = None,
        priority: int | None = None,
    ) -> EnqueuedLinks:
        """Adds each link `locator` matches to the crawl, under `label`.

        Adds every link a locator matches on the page a handler's attempt was
        given, a handler context's `enqueueLinks`, each a `GET` of its `href`
        resolved against the document's base URL (its `<base href>`, resolved
        against the URL the document was reached at after its redirects, or
        that URL itself), its query percent-encoded in the document's
        encoding as a browser encodes it, and answers each matched element in
        document order: added, with its crawl request's ID and URL; not
        added, with its reason, as `crawl_request.enqueue` answers; `no_link`
        for an element without an `href`; or `skipped_by_payload` for one
        whose entry in `payloads` is `null`. Every link takes `payload`, or
        its own entry of `payloads`, the program's Payload function's answers
        for the elements `crawl_request.links` read; a Payload that does not
        fit its Label fails the call with `payload_invalid` and adds none.
        `limit` adds at most that many links: once they are added, each later
        element whose link the Frontier would judge is not added, with
        `link_limit`. `include` and `exclude` only narrow the crawl's scope; a
        pattern the engine cannot match fails with `pattern_unsupported`. A
        page no fetch tier serves fails with `closed`, and an attempt whose
        lease no longer holds with `attempt_ended`.

        The links go under `label`, each with the Payload that follows it when
        the Label has one (ADR 0093): one Payload for every link, or a Payload
        function, which reads each matched element first (`crawl_request.links`)
        and answers its link's Payload, or `None` to leave it out. `include`
        lists URL patterns, globs as `crawl.scope.include`'s, of which a link
        must match one, `exclude` those it must match none of, and `priority`
        places them in the Frontier as `enqueue`'s does.

        Experimental: outside semver until it is promoted (ADR 0030).

        Raises:
            LabelUnknownError: `label` is another crawl's; nothing is sent.
            PayloadInvalidError: `payload`, or a Payload its function answers,
                is not JSON, or its Label's model refuses it, each issue named
                by its path; no link is added.
        """
        warn_entry(
            "crawl_request.enqueue_links",
            EXPERIMENTAL_OPERATIONS,
            DEPRECATED_OPERATIONS,
        )
        self._attempt.ensure_running()
        options = _links_options(include, exclude, limit, priority)
        answers: list[object] | None = None
        if callable(payload):
            declared_label(self._attempt.crawl, label)
            read = self._operations.crawl_request_links(
                self._attempt.links_params(locator)
            )
            answers = [payload(link) for link in read.links]
        params = self._attempt.enqueue_links_params(
            locator, label, payload, options, answers
        )
        return self._operations.crawl_request_enqueue_links(params)

    def push(self, dataset: Dataset[R], records: R | list[R]) -> None:
        """Pushes one Record, or a list of them, to `dataset` (ADR 0103).

        Pushes one Record or several, in one message, into a Dataset the
        crawl declares from inside a handler's attempt, a handler context's
        `push`, and answers once they are staged: they commit once with the
        attempt's other outputs when the handler returns, and are discarded
        with them when the attempt ends any other way. Each Record is checked
        first. A push of no Record fails with `invalid_params`. A Dataset the
        crawl does not declare fails with `dataset_unknown`, and none of the
        Records is staged. A Record that is no JSON object, has a top-level
        field whose name starts with `#` (reserved for the engine), fails its
        Dataset's JSON Schema or lacks one of its key's fields is not staged:
        its rejection is staged instead, entering the Dataset's rejection
        table (`run.rejected_records`) if the attempt commits, while the
        Records that hold are staged and the attempt keeps what it staged
        before; the call then fails with `record_invalid`, naming each such
        Record by its position in the list and each of its issues by its
        path. An attempt that already ended fails with `attempt_ended`.

        Each Record is checked in the program first: one that is not JSON,
        or that its Dataset's model would not parse back, is never sent,
        and the call fails with `record_invalid` once the others are
        staged, naming each refused Record by its position in the push, the
        engine's refusals included. Caught, the attempt keeps what it
        staged; escaped, it fails the request, which is not retried. An
        empty list sends nothing, so it never fails with `invalid_params`.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_entry("crawl_request.push", EXPERIMENTAL_OPERATIONS, DEPRECATED_OPERATIONS)
        self._attempt.ensure_running()
        push = self._attempt.push(dataset, records)
        if push.params is not None:
            try:
                self._operations.crawl_request_push(push.params)
            except RecordInvalidError as engine:
                if not push.refused:
                    raise
                raise push.refusal(engine) from engine
        if push.refused:
            raise push.refusal(None)

    def kept_response(
        self,
        url: UrlMatcher,
        *,
        timeout: timedelta | NotGiven | None = not_given,
    ) -> Response:
        """Returns the first kept response matching `url` (ADRs 0110 and 0121).

        Returns the first kept response of the crawl request's own page whose
        URL matches `url`, in arrival order, waiting under `timeout.wait` for
        one to arrive from the start of the request's navigation (redirects and
        service workers included) until its attempt ends (ADRs 0110 and 0121).
        The response's body is read with `response.body`, raising
        `body_unavailable` naming `fetch.kept_responses.max_size` when it passed
        the cap. On a Label that sets no `fetch.kept_responses.urls`, fails at
        once with `responses_not_kept`. On `http` or `browser_fetch`, escalates
        under `fetch.tier: auto` and fails with `browser_required` under a
        forced tier. Past `timeout`, raises `deadline_exceeded` naming
        `timeout.wait` and the matcher, with a fix naming
        `fetch.kept_responses.urls`. Fails with `attempt_ended` once the attempt
        ends.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_entry(
            "crawl_request.kept_response",
            EXPERIMENTAL_OPERATIONS,
            DEPRECATED_OPERATIONS,
        )
        self._attempt.ensure_running()
        params = self._attempt.kept_response_params(url, timeout)
        answer = self._host.call(
            "crawl_request.kept_response", params, timeout_setting="timeout.wait"
        )
        return Response(self._page_host, result_of(PageResponse, answer))

    def kept_responses(
        self,
        url: UrlMatcher | None = None,
    ) -> list[Response]:
        """Lists the kept responses kept so far (ADRs 0110 and 0121).

        Lists the kept responses of the crawl request's own page kept so far,
        optionally filtered by `url`, in arrival order and without waiting
        (ADRs 0110 and 0121). Each response's body is read with `response.body`,
        raising `body_unavailable` naming `fetch.kept_responses.max_size` when
        it passed the cap. On a Label that sets no `fetch.kept_responses.urls`,
        fails at once with `responses_not_kept`. On `http` or `browser_fetch`,
        escalates under `fetch.tier: auto` and fails with `browser_required`
        under a forced tier. Fails with `attempt_ended` once the attempt ends.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_entry(
            "crawl_request.kept_responses",
            EXPERIMENTAL_OPERATIONS,
            DEPRECATED_OPERATIONS,
        )
        self._attempt.ensure_running()
        params = self._attempt.kept_responses_params(url)
        listed = self._operations.crawl_request_kept_responses(params)
        return [Response(self._page_host, r) for r in listed.responses]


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
        """The declaration of `label`, the very Label this crawl's `label` returned.

        Raises:
            LabelUnknownError: `label` is another crawl's.
        """
        declared = self.labels.get(label.name)
        if declared is None or declared.label is not label:
            raise self.unknown(label.name)
        return declared

    def declared_dataset(self, dataset: Dataset[Any]) -> Dataset[Any]:
        """The `dataset` handle this crawl's `dataset` returned.

        Raises:
            DatasetUnknownError: `dataset` is another crawl's.
        """
        declared = self.dataset_handles.get(dataset.name)
        if declared is None or declared is not dataset:
            raise DatasetUnknownError(
                f"the Crawl does not declare the Dataset {dataset.name}",
                fix="Use a Dataset this crawl's `crawl.dataset` returned, or declare "
                "it on this crawl.",
                details={
                    "dataset": dataset.name,
                    "declared": list(self.dataset_handles),
                },
            )
        return declared

    def unknown(self, name: str) -> LabelUnknownError:
        """The `label_unknown` of a Label `name` this crawl does not declare."""
        return LabelUnknownError(
            f"the Crawl does not declare the Label {name}",
            fix="Use a Label this crawl's `crawl.label` returned, or declare it "
            "on this crawl.",
            details={"label": name, "declared": list(self.labels)},
        )


_crawls: weakref.WeakKeyDictionary[_Declaration, _Crawl] = weakref.WeakKeyDictionary()
"""What each crawl declares, kept off its public members."""

_payload_codecs: weakref.WeakKeyDictionary[Label[Any], SchemaCodec[Any]] = (
    weakref.WeakKeyDictionary()
)
"""Each Label's Payload codec; a Label without a Payload has none."""

_record_codecs: weakref.WeakKeyDictionary[Dataset[Any], SchemaCodec[Any]] = (
    weakref.WeakKeyDictionary()
)
"""Each Dataset's Records codec; a Dataset without a schema has none."""


class _Declaration:
    """What `AsyncCrawl` and `Crawl` declare alike: Labels and Datasets."""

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
            raise LabelDuplicateError(
                message,
                fix="Declare each Label once, and use the Label the first "
                "`crawl.label` returned.",
                details={"label": name},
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
            raise DatasetDuplicateError(
                f"the Crawl already declares the Dataset {name}",
                fix="Declare each Dataset once, and use the Dataset the first "
                "`crawl.dataset` returned.",
                details={"dataset": name},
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
            raise HookDuplicateError(
                f"the Crawl already declares a Hook named `{resolved}` "
                f"(refused at stage `{stage}`)",
                fix="Give each Hook its own `name`.",
                details={"hook": resolved, "stage": stage},
            )
        wire_labels: list[str] | None = None
        if labels is not None:
            if len(labels) == 0:
                raise HookIneffectiveError(
                    f"the Hook `{resolved}` at stage `{stage}` has an empty `labels` "
                    "list and can never run",
                    fix="Scope the Hook to at least one Label it can see, or omit "
                    "`labels` to run for every Label.",
                    details={"hook": resolved, "stage": stage},
                )
            wire_labels = [crawl.declared(label).label.name for label in labels]
        wire_datasets: list[str] | None = None
        if datasets is not None:
            if len(datasets) == 0:
                raise HookIneffectiveError(
                    f"the Hook `{resolved}` at stage `{stage}` has an empty `datasets` "
                    "list and can never run",
                    fix="Scope the Hook to at least one Dataset it can see, or omit "
                    "`datasets` to run for every Dataset.",
                    details={"hook": resolved, "stage": stage},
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
        """Attaches `handler` to `label`, which this crawl must declare.

        Raises:
            LabelUnknownError: `label` is another crawl's.
            LabelDuplicateError: `label` already has a handler.
        """
        declared = _crawls[self].declared(label)
        if declared.handler is not None:
            message = f"the Label {label.name} already has a handler"
            raise LabelDuplicateError(
                message,
                fix="Attach one handler to each Label.",
                details={"label": label.name},
            )
        declared.handler = handler


@final
class AsyncCrawl(_Declaration):
    """A crawl's declaration whose handlers are `async def` functions (ADR 0093).

    `AsyncFoxhound` starts it, and each handler runs as a task of the Run's
    task group. It holds no connection and does no I/O.
    """

    def handle(
        self, label: Label[P]
    ) -> Callable[
        [Callable[[AsyncCrawlContext[P]], Awaitable[None]]],
        Callable[[AsyncCrawlContext[P]], Awaitable[None]],
    ]:
        """Attaches the decorated `async def` function to `label`, returned unchanged.

        The engine leases each of the Label's work items to it.

        Raises:
            LabelUnknownError: `label` is another crawl's.
            LabelDuplicateError: `label` already has a handler.
        """

        def attach(
            handler: Callable[[AsyncCrawlContext[P]], Awaitable[None]],
        ) -> Callable[[AsyncCrawlContext[P]], Awaitable[None]]:
            self._attach(label, handler)
            return handler

        return attach

    @overload
    def before_request(
        self,
        fn: Callable[
            [AsyncBeforeRequestContext[object]], Awaitable[RequestChange | None]
        ],
    ) -> Callable[
        [AsyncBeforeRequestContext[object]], Awaitable[RequestChange | None]
    ]: ...
    @overload
    def before_request(
        self,
        *,
        labels: Sequence[Label[P]],
        name: str | None = None,
    ) -> Callable[
        [Callable[[AsyncBeforeRequestContext[P]], Awaitable[RequestChange | None]]],
        Callable[[AsyncBeforeRequestContext[P]], Awaitable[RequestChange | None]],
    ]: ...
    @overload
    def before_request(
        self,
        *,
        labels: Sequence[Label[Any]] | None = None,
        name: str | None = None,
    ) -> Callable[
        [
            Callable[
                [AsyncBeforeRequestContext[object]], Awaitable[RequestChange | None]
            ]
        ],
        Callable[[AsyncBeforeRequestContext[object]], Awaitable[RequestChange | None]],
    ]: ...
    def before_request(
        self,
        fn: Callable[[AsyncBeforeRequestContext[Any]], Awaitable[RequestChange | None]]
        | None = None,
        *,
        labels: Sequence[Label[Any]] | None = None,
        name: str | None = None,
    ) -> Any:
        """Declares an async `before_request` Hook, returning it unchanged.

        Pass an explicit `name=...` so `hook_failed` details, the Run trace,
        and `run_hook` identify the Hook stably across refactors. Every Hook in
        code is a round trip per Crawl request counted in
        `crawl.handler.concurrency` (16 by default), bounded by `timeout.hook`
        (10 s, settable per Label), and makes the Run non-detachable; a Script
        Hook in settings is the way down (ADR 0080). There is no `request_ended`
        Hook or failed-request handler in code: read endings from committed
        state with `run.outcomes(...)` and `run.failed_requests()` (ADRs 0102,
        0104).
        """

        def attach(
            hook: Callable[
                [AsyncBeforeRequestContext[Any]], Awaitable[RequestChange | None]
            ],
        ) -> Callable[
            [AsyncBeforeRequestContext[Any]], Awaitable[RequestChange | None]
        ]:
            self._add_hook("before_request", hook, labels, None, name)
            return hook

        return attach(fn) if fn is not None else attach

    @overload
    def after_response(
        self,
        fn: Callable[
            [AsyncAfterResponseContext[object]], Awaitable[ResponseChange | None]
        ],
    ) -> Callable[
        [AsyncAfterResponseContext[object]], Awaitable[ResponseChange | None]
    ]: ...
    @overload
    def after_response(
        self,
        *,
        labels: Sequence[Label[P]],
        name: str | None = None,
    ) -> Callable[
        [Callable[[AsyncAfterResponseContext[P]], Awaitable[ResponseChange | None]]],
        Callable[[AsyncAfterResponseContext[P]], Awaitable[ResponseChange | None]],
    ]: ...
    @overload
    def after_response(
        self,
        *,
        labels: Sequence[Label[Any]] | None = None,
        name: str | None = None,
    ) -> Callable[
        [
            Callable[
                [AsyncAfterResponseContext[object]], Awaitable[ResponseChange | None]
            ]
        ],
        Callable[[AsyncAfterResponseContext[object]], Awaitable[ResponseChange | None]],
    ]: ...
    def after_response(
        self,
        fn: Callable[[AsyncAfterResponseContext[Any]], Awaitable[ResponseChange | None]]
        | None = None,
        *,
        labels: Sequence[Label[Any]] | None = None,
        name: str | None = None,
    ) -> Any:
        """Declares an async `after_response` Hook, returning it unchanged.

        Pass an explicit `name=...` so `hook_failed` details, the Run trace,
        and `run_hook` identify the Hook stably across refactors.
        """

        def attach(
            hook: Callable[
                [AsyncAfterResponseContext[Any]], Awaitable[ResponseChange | None]
            ],
        ) -> Callable[
            [AsyncAfterResponseContext[Any]], Awaitable[ResponseChange | None]
        ]:
            self._add_hook("after_response", hook, labels, None, name)
            return hook

        return attach(fn) if fn is not None else attach

    @overload
    def before_navigation(
        self,
        fn: Callable[[AsyncPageHookContext[object]], Awaitable[None]],
    ) -> Callable[[AsyncPageHookContext[object]], Awaitable[None]]: ...
    @overload
    def before_navigation(
        self,
        *,
        labels: Sequence[Label[P]],
        name: str | None = None,
    ) -> Callable[
        [Callable[[AsyncPageHookContext[P]], Awaitable[None]]],
        Callable[[AsyncPageHookContext[P]], Awaitable[None]],
    ]: ...
    @overload
    def before_navigation(
        self,
        *,
        labels: Sequence[Label[Any]] | None = None,
        name: str | None = None,
    ) -> Callable[
        [Callable[[AsyncPageHookContext[object]], Awaitable[None]]],
        Callable[[AsyncPageHookContext[object]], Awaitable[None]],
    ]: ...
    def before_navigation(
        self,
        fn: Callable[[AsyncPageHookContext[Any]], Awaitable[None]] | None = None,
        *,
        labels: Sequence[Label[Any]] | None = None,
        name: str | None = None,
    ) -> Any:
        """Declares an async `before_navigation` Hook, returning it unchanged.

        Pass an explicit `name=...` so `hook_failed` details, the Run trace,
        and `run_hook` identify the Hook stably across refactors.
        """

        def attach(
            hook: Callable[[AsyncPageHookContext[Any]], Awaitable[None]],
        ) -> Callable[[AsyncPageHookContext[Any]], Awaitable[None]]:
            self._add_hook("before_navigation", hook, labels, None, name)
            return hook

        return attach(fn) if fn is not None else attach

    @overload
    def after_navigation(
        self,
        fn: Callable[[AsyncPageHookContext[object]], Awaitable[None]],
    ) -> Callable[[AsyncPageHookContext[object]], Awaitable[None]]: ...
    @overload
    def after_navigation(
        self,
        *,
        labels: Sequence[Label[P]],
        name: str | None = None,
    ) -> Callable[
        [Callable[[AsyncPageHookContext[P]], Awaitable[None]]],
        Callable[[AsyncPageHookContext[P]], Awaitable[None]],
    ]: ...
    @overload
    def after_navigation(
        self,
        *,
        labels: Sequence[Label[Any]] | None = None,
        name: str | None = None,
    ) -> Callable[
        [Callable[[AsyncPageHookContext[object]], Awaitable[None]]],
        Callable[[AsyncPageHookContext[object]], Awaitable[None]],
    ]: ...
    def after_navigation(
        self,
        fn: Callable[[AsyncPageHookContext[Any]], Awaitable[None]] | None = None,
        *,
        labels: Sequence[Label[Any]] | None = None,
        name: str | None = None,
    ) -> Any:
        """Declares an async `after_navigation` Hook, returning it unchanged.

        Pass an explicit `name=...` so `hook_failed` details, the Run trace,
        and `run_hook` identify the Hook stably across refactors.
        """

        def attach(
            hook: Callable[[AsyncPageHookContext[Any]], Awaitable[None]],
        ) -> Callable[[AsyncPageHookContext[Any]], Awaitable[None]]:
            self._add_hook("after_navigation", hook, labels, None, name)
            return hook

        return attach(fn) if fn is not None else attach

    @overload
    def page_ready(
        self,
        fn: Callable[[AsyncPageHookContext[object]], Awaitable[None]],
    ) -> Callable[[AsyncPageHookContext[object]], Awaitable[None]]: ...
    @overload
    def page_ready(
        self,
        *,
        labels: Sequence[Label[P]],
        name: str | None = None,
    ) -> Callable[
        [Callable[[AsyncPageHookContext[P]], Awaitable[None]]],
        Callable[[AsyncPageHookContext[P]], Awaitable[None]],
    ]: ...
    @overload
    def page_ready(
        self,
        *,
        labels: Sequence[Label[Any]] | None = None,
        name: str | None = None,
    ) -> Callable[
        [Callable[[AsyncPageHookContext[object]], Awaitable[None]]],
        Callable[[AsyncPageHookContext[object]], Awaitable[None]],
    ]: ...
    def page_ready(
        self,
        fn: Callable[[AsyncPageHookContext[Any]], Awaitable[None]] | None = None,
        *,
        labels: Sequence[Label[Any]] | None = None,
        name: str | None = None,
    ) -> Any:
        """Declares an async `page_ready` Hook and returns it unchanged (ADR 0104).

        Pass an explicit `name=...` so `hook_failed` details, the Run trace,
        and `run_hook` identify the Hook stably across refactors.
        """

        def attach(
            hook: Callable[[AsyncPageHookContext[Any]], Awaitable[None]],
        ) -> Callable[[AsyncPageHookContext[Any]], Awaitable[None]]:
            self._add_hook("page_ready", hook, labels, None, name)
            return hook

        return attach(fn) if fn is not None else attach

    @overload
    def before_record_commit(
        self,
        fn: Callable[[AsyncBeforeRecordCommitContext[object]], Awaitable[object]],
    ) -> Callable[[AsyncBeforeRecordCommitContext[object]], Awaitable[object]]: ...
    @overload
    def before_record_commit(
        self,
        *,
        datasets: Sequence[Dataset[R]],
        labels: Sequence[Label[Any]] | None = None,
        name: str | None = None,
    ) -> Callable[
        [Callable[[AsyncBeforeRecordCommitContext[R]], Awaitable[R | None]]],
        Callable[[AsyncBeforeRecordCommitContext[R]], Awaitable[R | None]],
    ]: ...
    @overload
    def before_record_commit(
        self,
        *,
        datasets: Sequence[Dataset[Any]] | None = None,
        labels: Sequence[Label[Any]] | None = None,
        name: str | None = None,
    ) -> Callable[
        [Callable[[AsyncBeforeRecordCommitContext[object]], Awaitable[object]]],
        Callable[[AsyncBeforeRecordCommitContext[object]], Awaitable[object]],
    ]: ...
    def before_record_commit(
        self,
        fn: Callable[[AsyncBeforeRecordCommitContext[Any]], Awaitable[Any]]
        | None = None,
        *,
        datasets: Sequence[Dataset[Any]] | None = None,
        labels: Sequence[Label[Any]] | None = None,
        name: str | None = None,
    ) -> Any:
        """Declares an async `before_record_commit` Hook, returning it unchanged.

        Pass an explicit `name=...` so `hook_failed` details, the Run trace,
        and `run_hook` identify the Hook stably across refactors.
        """

        def attach(
            hook: Callable[[AsyncBeforeRecordCommitContext[Any]], Awaitable[Any]],
        ) -> Callable[[AsyncBeforeRecordCommitContext[Any]], Awaitable[Any]]:
            self._add_hook("before_record_commit", hook, labels, datasets, name)
            return hook

        return attach(fn) if fn is not None else attach


@final
class Crawl(_Declaration):
    """A crawl's declaration whose handlers are plain functions (ADR 0093).

    `Foxhound` starts it, and each handler runs on the Connection's thread
    pool. It holds no connection and does no I/O.
    """

    def handle(
        self, label: Label[P]
    ) -> Callable[
        [Callable[[CrawlContext[P]], None]], Callable[[CrawlContext[P]], None]
    ]:
        """Attaches the decorated function to `label` and returns it unchanged.

        The engine leases each of the Label's work items to it.

        Raises:
            LabelUnknownError: `label` is another crawl's.
            LabelDuplicateError: `label` already has a handler.
        """

        def attach(
            handler: Callable[[CrawlContext[P]], None],
        ) -> Callable[[CrawlContext[P]], None]:
            self._attach(label, handler)
            return handler

        return attach

    @overload
    def before_request(
        self,
        fn: Callable[[BeforeRequestContext[object]], RequestChange | None],
    ) -> Callable[[BeforeRequestContext[object]], RequestChange | None]: ...
    @overload
    def before_request(
        self,
        *,
        labels: Sequence[Label[P]],
        name: str | None = None,
    ) -> Callable[
        [Callable[[BeforeRequestContext[P]], RequestChange | None]],
        Callable[[BeforeRequestContext[P]], RequestChange | None],
    ]: ...
    @overload
    def before_request(
        self,
        *,
        labels: Sequence[Label[Any]] | None = None,
        name: str | None = None,
    ) -> Callable[
        [Callable[[BeforeRequestContext[object]], RequestChange | None]],
        Callable[[BeforeRequestContext[object]], RequestChange | None],
    ]: ...
    def before_request(
        self,
        fn: Callable[[BeforeRequestContext[Any]], RequestChange | None] | None = None,
        *,
        labels: Sequence[Label[Any]] | None = None,
        name: str | None = None,
    ) -> Any:
        """Declares a sync `before_request` Hook, returning it unchanged.

        Pass an explicit `name=...` so `hook_failed` details, the Run trace,
        and `run_hook` identify the Hook stably across refactors. Every Hook in
        code is a round trip per Crawl request counted in
        `crawl.handler.concurrency` (16 by default), bounded by `timeout.hook`
        (10 s, settable per Label), and makes the Run non-detachable; a Script
        Hook in settings is the way down (ADR 0080). There is no `request_ended`
        Hook or failed-request handler in code: read endings from committed
        state with `run.outcomes(...)` and `run.failed_requests()` (ADRs 0102,
        0104).
        """

        def attach(
            hook: Callable[[BeforeRequestContext[Any]], RequestChange | None],
        ) -> Callable[[BeforeRequestContext[Any]], RequestChange | None]:
            self._add_hook("before_request", hook, labels, None, name)
            return hook

        return attach(fn) if fn is not None else attach

    @overload
    def after_response(
        self,
        fn: Callable[[AfterResponseContext[object]], ResponseChange | None],
    ) -> Callable[[AfterResponseContext[object]], ResponseChange | None]: ...
    @overload
    def after_response(
        self,
        *,
        labels: Sequence[Label[P]],
        name: str | None = None,
    ) -> Callable[
        [Callable[[AfterResponseContext[P]], ResponseChange | None]],
        Callable[[AfterResponseContext[P]], ResponseChange | None],
    ]: ...
    @overload
    def after_response(
        self,
        *,
        labels: Sequence[Label[Any]] | None = None,
        name: str | None = None,
    ) -> Callable[
        [Callable[[AfterResponseContext[object]], ResponseChange | None]],
        Callable[[AfterResponseContext[object]], ResponseChange | None],
    ]: ...
    def after_response(
        self,
        fn: Callable[[AfterResponseContext[Any]], ResponseChange | None] | None = None,
        *,
        labels: Sequence[Label[Any]] | None = None,
        name: str | None = None,
    ) -> Any:
        """Declares a sync `after_response` Hook, returning it unchanged.

        Pass an explicit `name=...` so `hook_failed` details, the Run trace,
        and `run_hook` identify the Hook stably across refactors.
        """

        def attach(
            hook: Callable[[AfterResponseContext[Any]], ResponseChange | None],
        ) -> Callable[[AfterResponseContext[Any]], ResponseChange | None]:
            self._add_hook("after_response", hook, labels, None, name)
            return hook

        return attach(fn) if fn is not None else attach

    @overload
    def before_navigation(
        self,
        fn: Callable[[PageHookContext[object]], None],
    ) -> Callable[[PageHookContext[object]], None]: ...
    @overload
    def before_navigation(
        self,
        *,
        labels: Sequence[Label[P]],
        name: str | None = None,
    ) -> Callable[
        [Callable[[PageHookContext[P]], None]],
        Callable[[PageHookContext[P]], None],
    ]: ...
    @overload
    def before_navigation(
        self,
        *,
        labels: Sequence[Label[Any]] | None = None,
        name: str | None = None,
    ) -> Callable[
        [Callable[[PageHookContext[object]], None]],
        Callable[[PageHookContext[object]], None],
    ]: ...
    def before_navigation(
        self,
        fn: Callable[[PageHookContext[Any]], None] | None = None,
        *,
        labels: Sequence[Label[Any]] | None = None,
        name: str | None = None,
    ) -> Any:
        """Declares a sync `before_navigation` Hook, returning it unchanged.

        Pass an explicit `name=...` so `hook_failed` details, the Run trace,
        and `run_hook` identify the Hook stably across refactors.
        """

        def attach(
            hook: Callable[[PageHookContext[Any]], None],
        ) -> Callable[[PageHookContext[Any]], None]:
            self._add_hook("before_navigation", hook, labels, None, name)
            return hook

        return attach(fn) if fn is not None else attach

    @overload
    def after_navigation(
        self,
        fn: Callable[[PageHookContext[object]], None],
    ) -> Callable[[PageHookContext[object]], None]: ...
    @overload
    def after_navigation(
        self,
        *,
        labels: Sequence[Label[P]],
        name: str | None = None,
    ) -> Callable[
        [Callable[[PageHookContext[P]], None]],
        Callable[[PageHookContext[P]], None],
    ]: ...
    @overload
    def after_navigation(
        self,
        *,
        labels: Sequence[Label[Any]] | None = None,
        name: str | None = None,
    ) -> Callable[
        [Callable[[PageHookContext[object]], None]],
        Callable[[PageHookContext[object]], None],
    ]: ...
    def after_navigation(
        self,
        fn: Callable[[PageHookContext[Any]], None] | None = None,
        *,
        labels: Sequence[Label[Any]] | None = None,
        name: str | None = None,
    ) -> Any:
        """Declares a sync `after_navigation` Hook, returning it unchanged.

        Pass an explicit `name=...` so `hook_failed` details, the Run trace,
        and `run_hook` identify the Hook stably across refactors.
        """

        def attach(
            hook: Callable[[PageHookContext[Any]], None],
        ) -> Callable[[PageHookContext[Any]], None]:
            self._add_hook("after_navigation", hook, labels, None, name)
            return hook

        return attach(fn) if fn is not None else attach

    @overload
    def page_ready(
        self,
        fn: Callable[[PageHookContext[object]], None],
    ) -> Callable[[PageHookContext[object]], None]: ...
    @overload
    def page_ready(
        self,
        *,
        labels: Sequence[Label[P]],
        name: str | None = None,
    ) -> Callable[
        [Callable[[PageHookContext[P]], None]],
        Callable[[PageHookContext[P]], None],
    ]: ...
    @overload
    def page_ready(
        self,
        *,
        labels: Sequence[Label[Any]] | None = None,
        name: str | None = None,
    ) -> Callable[
        [Callable[[PageHookContext[object]], None]],
        Callable[[PageHookContext[object]], None],
    ]: ...
    def page_ready(
        self,
        fn: Callable[[PageHookContext[Any]], None] | None = None,
        *,
        labels: Sequence[Label[Any]] | None = None,
        name: str | None = None,
    ) -> Any:
        """Declares a sync `page_ready` Hook and returns it unchanged (ADR 0104).

        Pass an explicit `name=...` so `hook_failed` details, the Run trace,
        and `run_hook` identify the Hook stably across refactors.
        """

        def attach(
            hook: Callable[[PageHookContext[Any]], None],
        ) -> Callable[[PageHookContext[Any]], None]:
            self._add_hook("page_ready", hook, labels, None, name)
            return hook

        return attach(fn) if fn is not None else attach

    @overload
    def before_record_commit(
        self,
        fn: Callable[[BeforeRecordCommitContext[object]], object],
    ) -> Callable[[BeforeRecordCommitContext[object]], object]: ...
    @overload
    def before_record_commit(
        self,
        *,
        datasets: Sequence[Dataset[R]],
        labels: Sequence[Label[Any]] | None = None,
        name: str | None = None,
    ) -> Callable[
        [Callable[[BeforeRecordCommitContext[R]], R | None]],
        Callable[[BeforeRecordCommitContext[R]], R | None],
    ]: ...
    @overload
    def before_record_commit(
        self,
        *,
        datasets: Sequence[Dataset[Any]] | None = None,
        labels: Sequence[Label[Any]] | None = None,
        name: str | None = None,
    ) -> Callable[
        [Callable[[BeforeRecordCommitContext[object]], object]],
        Callable[[BeforeRecordCommitContext[object]], object],
    ]: ...
    def before_record_commit(
        self,
        fn: Callable[[BeforeRecordCommitContext[Any]], Any] | None = None,
        *,
        datasets: Sequence[Dataset[Any]] | None = None,
        labels: Sequence[Label[Any]] | None = None,
        name: str | None = None,
    ) -> Any:
        """Declares a sync `before_record_commit` Hook, returning it unchanged.

        Pass an explicit `name=...` so `hook_failed` details, the Run trace,
        and `run_hook` identify the Hook stably across refactors.
        """

        def attach(
            hook: Callable[[BeforeRecordCommitContext[Any]], Any],
        ) -> Callable[[BeforeRecordCommitContext[Any]], Any]:
            self._add_hook("before_record_commit", hook, labels, datasets, name)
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
        # Only what the Label declares is sent: a field set to `None` would
        # go as `null`.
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
    """The wire's `payload` field of `payload`, sent under `label`; none without one.

    Raises:
        PayloadInvalidError: `payload` is not JSON, or its Label's model's own
            parse refuses it (ADR 0082), each issue named by its path; a
            hand-written JSON Schema is the engine's to check.
    """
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
    """The wire's `payloads` entry of a Payload function's `answer`; `None` skips it.

    Raises:
        PayloadInvalidError: `answer` is not JSON, or its Label's model
            refuses it.
    """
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
    """Refuses a Dataset's `key` when it names a field `schema` does not require.

    Raises:
        DatasetKeyInvalidError: A field of `key` is no top-level field the
            JSON Schema `schema` requires, so a Record could lack it, as the
            engine refuses it.
    """
    required = schema.get("required")
    requires = required if isinstance(required, list) else []
    missing = next((name for name in key if name not in requires), None)
    if missing is None:
        return
    raise DatasetKeyInvalidError(
        f"the Dataset {dataset}'s key names {missing}, which is no top-level field "
        "its schema requires",
        fix="Key a Dataset only by fields its schema requires, or require the "
        "field in its schema.",
        details={"dataset": dataset, "reason": "not_required", "field": missing},
    )


def _payload_refused(label: str, issues: list[dict[str, str]]) -> PayloadInvalidError:
    """The `payload_invalid` of a Payload for the Label `label` refused for `issues`."""
    named = "; ".join(
        f"{issue['path'] or 'its root'}: {issue['message']}" for issue in issues
    )
    return PayloadInvalidError(
        f"the Payload for the Label {label} was not sent: {named}",
        fix="Send a Payload its Label's schema accepts, made of JSON values only: "
        "a string, a finite number, a boolean, None, a list or a dict with "
        "string keys.",
        details={"label": label, "issues": issues},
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
    """Fails, before anything is sent, when `crawl` cannot start from `seeds`.

    Raises:
        LabelUnhandledError: A Label has no handler.
        LabelUnknownError: A seed, or a sitemap seed's rule, names a Label
            `crawl` does not declare, by name, since a seed carries its
            Label's name only.
    """
    declared = _crawls[crawl]
    for name, label in declared.labels.items():
        if label.handler is None:
            message = f"the Crawl attaches no handler to the Label {name}"
            raise LabelUnhandledError(
                message,
                fix="Attach one with `@crawl.handle(label)`, or stop declaring "
                "the Label.",
                details={"label": name},
            )
    for seed in seeds:
        named = (
            [rule.label for rule in seed.rules]
            if isinstance(seed, (SitemapSeed, SyndicationSeed))
            else [seed.label]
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


def declared_label(crawl: AsyncCrawl | Crawl, label: Label[Any]) -> str:
    """The name of `label`, which `crawl` must declare.

    Raises:
        LabelUnknownError: `label` is another crawl's.
    """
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
    """The Payload a crawl request under `label` carries, as its Label types it.

    A Label without a Payload carries `None`.

    Raises:
        SchemaRejectedError: The Label's schema rejects it.
        SchemaValidatorFailedError: A validator of the Label's schema raised
            something other than a rejection.
    """
    declared = _crawls[crawl].labels.get(label)
    codec = None if declared is None else _payload_codecs.get(declared.label)
    return None if codec is None else codec.decode(payload)


def read_record(dataset: Dataset[R], record: DatasetRecord[Any]) -> DatasetRecord[R]:
    """`record`, a committed Record of `dataset`, read as the Dataset's own type.

    Its model's own parse gives its value, and a Record it refuses fails
    naming its number, since reading on would hide a drift of the model
    (ADRs 0082, 0103). Without a model the value stays the JSON it is.

    Raises:
        RecordInvalidError: The Dataset's model refuses the Record.
        SchemaValidatorFailedError: A validator of the model raised
            something other than a rejection.
    """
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
    """Validates `label` on `crawl` and returns wire maps for `crawl.run_handler`.

    Raises:
        LabelUnknownError: `label` does not belong to `crawl`.
        LabelUnhandledError: `label` has no handler attached on `crawl`.
    """
    state = _crawls[crawl]
    declared = state.declared(label)
    if declared.handler is None:
        raise LabelUnhandledError(
            f"the Crawl attaches no handler to the Label {label.name}",
            fix="Attach one with `@crawl.handle(label)`, or stop declaring the Label.",
            details={"label": label.name},
        )
    labels, dataset_list = crawl_declaration(crawl)
    datasets = {dataset.name: dataset for dataset in dataset_list}
    return label.name, labels, datasets, dict(state.dataset_handles)


def encode_handler_payload(
    label: Label[Any],
    label_name: str,
    payload: object,
) -> object:
    """Encodes `payload` for `crawl.run_handler` against `label`'s codec.

    Raises:
        PayloadInvalidError: Passing a payload for a Label with none, omitting
            a required payload, or passing a value rejected by the Label's schema.
    """
    codec = _payload_codecs.get(label)
    if codec is None:
        if payload is None:
            return None
        raise PayloadInvalidError(
            f"The Label `{label_name}` declares no Payload, so passing a payload "
            "is invalid.",
            fix="Omit `payload` when calling `run_handler` for a Label without a "
            "payload schema.",
            details={"label": label_name, "issues": []},
        )
    encoded = _payload_field(label, payload)
    return encoded.get("payload")


def parse_staged_record(dataset: Dataset[R], raw: JSONValue, index: int) -> R:
    """Parses one staged Record from `crawl.run_handler` through `dataset`'s schema.

    Raises:
        RecordInvalidError: The Dataset's schema rejects the staged Record.
    """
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
    return DatasetUnknownError(
        f"the Crawl does not declare the Dataset {dataset.name}",
        fix="Use a Dataset declared on the same Crawl passed to `run_handler`.",
        details={"dataset": dataset.name, "declared": list(declared)},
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
    """Validates `hook_name` on `crawl` and returns wire maps for `crawl.run_hook`.

    Raises:
        HookUnknownError: `crawl` holds no Hook named `hook_name`, naming the closest.
        LabelUnknownError: `label` does not belong to `crawl`.
        DatasetUnknownError: `dataset` does not belong to `crawl`.
        ValueInvalidError: `label` or `dataset` is out of scope or ambiguous.
    """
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
        raise HookUnknownError(
            message,
            fix=fix,
            details={"hook": hook_name, "closest": closest},
        )

    if label is not None:
        declared_label = state.declared(label)
        if target.wire.labels is not None and label.name not in target.wire.labels:
            raise ValueInvalidError(
                f"Hook `{hook_name}` is scoped to Labels {target.wire.labels!r}, "
                f"not `{label.name}`.",
                fix="Pass a Label that this Hook is scoped to.",
                details={"field": "label", "hook": hook_name, "label": label.name},
            )
        resolved_label = declared_label.label
    elif target.wire.labels is not None and len(target.wire.labels) == 1:
        only_name = target.wire.labels[0]
        entry = state.labels.get(only_name)
        if entry is None:
            raise ValueInvalidError(
                f"`run_hook` for `{hook_name}` requires `label`.",
                fix="Pass `label=` naming one of the Labels this Hook is scoped to.",
                details={"field": "label", "hook": hook_name},
            )
        resolved_label = entry.label
    elif len(state.labels) == 1:
        resolved_label = next(iter(state.labels.values())).label
    else:
        raise ValueInvalidError(
            f"`run_hook` for `{hook_name}` requires `label` when multiple or "
            "no Labels match.",
            fix="Pass `label=` naming one of the Labels this Hook is scoped to.",
            details={"field": "label", "hook": hook_name},
        )

    dataset_name: str | None = None
    if dataset is not None:
        state.declared_dataset(dataset)
        if (
            target.wire.datasets is not None
            and dataset.name not in target.wire.datasets
        ):
            raise ValueInvalidError(
                f"Hook `{hook_name}` is scoped to Datasets {target.wire.datasets!r}, "
                f"not `{dataset.name}`.",
                fix="Pass a Dataset that this Hook is scoped to.",
                details={
                    "field": "dataset",
                    "hook": hook_name,
                    "dataset": dataset.name,
                },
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
        edits = _edit_distance(asked, candidate)
        if best is None or (edits, candidate) < best:
            best = (edits, candidate)
    return None if best is None else best[1]


def _edit_distance(left: str, right: str) -> int:
    previous = list(range(len(right) + 1))
    for row, left_char in enumerate(left):
        current = [row + 1]
        for column, right_char in enumerate(right):
            current.append(
                min(
                    previous[column] + (0 if left_char == right_char else 1),
                    current[column] + 1,
                    previous[column + 1] + 1,
                )
            )
        previous = current
    return previous[-1]

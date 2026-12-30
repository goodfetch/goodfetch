"""Page wait helpers, armed `expect_*` blocks, and input converters (ADRs 0080, 0081).

`AsyncPageWaiters` and `PageWaiters` extend `AsyncPageLocators` and `PageLocators`
with armed context managers (`expect_response`, `expect_request`,
`expect_request_finished`, `expect_event`), one-shot `wait_for_event`, and the
`wait_for_timeout` tombstone (`Never` parameter, runtime `RemovedError`).
`url_matcher_on_wire` and `count_on_wire` accept Playwright-familiar strings,
`re.Pattern`s, and exact counts alongside wire models.
"""

from __future__ import annotations

from abc import ABC, abstractmethod
from typing import (
    TYPE_CHECKING,
    Any,
    Generic,
    Literal,
    Never,
    NoReturn,
    TypeVar,
    cast,
    overload,
)

import anyio
from typing_extensions import deprecated

from goodfetch_collie_client._waiters_core import (
    WAIT_FOR_TIMEOUT_DEPRECATED,
    CountBounds,
    CountInput,
    URLMatcherInput,
    count_on_wire,
    exchange_params,
    page_on_params,
    parse_exchange,
    parse_request,
    removed_wait_for_timeout_error,
    request_finished_params,
    url_matcher_on_wire,
)
from goodfetch_collie_client.generated.events import (
    DEPRECATED_EVENTS,
    EXPERIMENTAL_EVENTS,
)
from goodfetch_collie_client.goodfetch_error import BaseGoodfetchError
from goodfetch_collie_client.handle import NotGiven, not_given
from goodfetch_collie_client.locator import AsyncPageLocators, PageLocators
from goodfetch_collie_client.markers import warn_entry, warn_experimental
from goodfetch_collie_client.portal import LoopStopped
from goodfetch_collie_client.response import AsyncExchange, Exchange

if TYPE_CHECKING:
    from collections.abc import Awaitable, Callable
    from datetime import timedelta
    from types import TracebackType

    from anyio.abc import TaskGroup
    from pydantic import BaseModel

    from goodfetch_collie_client.generated import models
    from goodfetch_collie_client.generated.handles import AsyncWebSocket, WebSocket
    from goodfetch_collie_client.handle import (
        AsyncHandleHost,
        AsyncOpens,
        HandleHost,
        Opens,
    )
    from goodfetch_collie_client.portal import ArmedCall, PrivateLoop

__all__ = [
    "AsyncExpectContext",
    "AsyncExpectInfo",
    "AsyncPageWaiters",
    "CountBounds",
    "CountInput",
    "ExpectContext",
    "ExpectInfo",
    "PageWaiters",
    "URLMatcherInput",
    "count_on_wire",
    "url_matcher_on_wire",
]

_T = TypeVar("_T", covariant=True)


class _Unset:
    """Sentinel for an armed wait that has not produced a value yet."""


_UNSET = _Unset()


class AsyncExpectInfo(Generic[_T]):
    """Holds the awaited result of an `async with page.expect_*()` block (ADR 0080)."""

    def __init__(self, wait: Callable[[], Awaitable[_T]]) -> None:
        """Takes the awaitable supplier; a program never constructs one."""
        self._wait = wait

    @property
    def value(self) -> Awaitable[_T]:
        """The value the wait answered, once it arrives."""
        return self._wait()


class ExpectInfo(Generic[_T]):
    """Holds the result of a `with page.expect_*()` block (ADRs 0080 and 0081)."""

    def __init__(self, wait: Callable[[], _T]) -> None:
        """Takes the blocking supplier; a program never constructs one."""
        self._wait = wait

    @property
    def value(self) -> _T:
        """The value the wait answered, once it arrives."""
        return self._wait()


class AsyncExpectContext(Generic[_T]):
    """Async context manager that arms a page wait before entering its body."""

    def __init__(self, start: Callable[[Callable[[], None]], Awaitable[_T]]) -> None:
        """Takes the arming coroutine factory; a program never constructs one."""
        self._start = start
        self._armed = anyio.Event()
        self._done = anyio.Event()
        self._dispatched = False
        self._value: object = _UNSET
        self._error: Exception | BaseGoodfetchError | None = None
        self._error_raised = False
        self._group: TaskGroup | None = None
        self._info = AsyncExpectInfo(self._wait)

    def _mark_armed(self) -> None:
        self._dispatched = True
        self._armed.set()

    async def _run(self) -> None:
        try:
            self._value = await self._start(self._mark_armed)
        except (Exception, BaseGoodfetchError) as error:
            self._error = error
        finally:
            self._done.set()
            self._armed.set()

    async def _wait(self) -> _T:
        await self._done.wait()
        if self._error is not None:
            self._error_raised = True
            raise self._error
        if isinstance(self._value, _Unset):
            message = "expect block exited without a value because it was cancelled"
            raise RuntimeError(message)
        return cast("_T", self._value)

    async def __aenter__(self) -> AsyncExpectInfo[_T]:
        """Arms the wait on the wire before yielding `AsyncExpectInfo`."""
        group = anyio.create_task_group()
        await group.__aenter__()
        self._group = group
        try:
            group.start_soon(self._run)
            await self._armed.wait()
        except BaseException as exc:
            group.cancel_scope.cancel()
            if isinstance(exc, anyio.get_cancelled_exc_class()):
                await group.__aexit__(type(exc), exc, exc.__traceback__)
            else:
                await group.__aexit__(None, None, None)
            self._group = None
            raise
        if not self._dispatched and self._error is not None:
            await group.__aexit__(None, None, None)
            self._group = None
            self._error_raised = True
            raise self._error
        return self._info

    async def __aexit__(
        self,
        exc_type: type[BaseException] | None,
        exc_val: BaseException | None,
        exc_tb: TracebackType | None,
    ) -> None:
        """Cancels the wait when the block raised, otherwise awaits its completion."""
        group = self._group
        self._group = None
        if group is not None:
            if exc_type is not None:
                group.cancel_scope.cancel()
                if issubclass(exc_type, anyio.get_cancelled_exc_class()):
                    await group.__aexit__(exc_type, exc_val, exc_tb)
                else:
                    await group.__aexit__(None, None, None)
                return
            await group.__aexit__(None, None, None)
        if self._error is not None and not self._error_raised:
            self._error_raised = True
            raise self._error


class ExpectContext(Generic[_T]):
    """Sync context manager that arms a page wait before entering its body."""

    def __init__(
        self,
        loop: PrivateLoop,
        start: Callable[[Callable[[], None]], Awaitable[_T]],
        *,
        on_stopped: Callable[[], Exception],
    ) -> None:
        """Takes the loop and arming coroutine factory; never called by a program."""
        self._loop = loop
        self._start = start
        self._on_stopped = on_stopped
        self._armed: ArmedCall[_T] | None = None
        self._error_raised = False

    def _wait(self) -> _T:
        armed = self._armed
        if armed is None:
            message = "expect block was not entered"
            raise RuntimeError(message)
        try:
            return armed.wait()
        except BaseException:
            self._error_raised = True
            raise

    def __enter__(self) -> ExpectInfo[_T]:
        """Arms the wait on the wire before yielding `ExpectInfo`."""
        try:
            self._armed = self._loop.start_armed(self._start)
        except LoopStopped:
            raise self._on_stopped() from None
        return ExpectInfo(self._wait)

    def __exit__(
        self,
        exc_type: type[BaseException] | None,
        exc_val: BaseException | None,
        exc_tb: TracebackType | None,
    ) -> None:
        """Cancels the wait on error, otherwise waits for its completion."""
        del exc_val, exc_tb
        armed = self._armed
        if armed is None:
            return
        if exc_type is not None:
            armed.cancel()
            return
        if not self._error_raised:
            try:
                armed.wait()
            except BaseException:
                self._error_raised = True
                raise


class AsyncPageWaiters(AsyncPageLocators, ABC):
    """Hand-written async page wait helpers inherited by `AsyncPage` (ADR 0080)."""

    @abstractmethod
    def _page_host(self) -> AsyncHandleHost[models.PageId]: ...

    @abstractmethod
    def _resolve_page_event(
        self, event: str
    ) -> tuple[str, type[BaseModel], AsyncOpens[Any, Any] | None]: ...

    def expect_response(
        self,
        url: URLMatcherInput | NotGiven | None = not_given,
        *,
        timeout: timedelta | NotGiven | None = not_given,
    ) -> AsyncExpectContext[AsyncExchange]:
        """Arms `page.wait_for_response` before the `async with` block runs (ADR 0080).

        The arming request is written to the engine before entering the block so
        an instant response triggered inside the block cannot slip past the wait.
        Read the matched exchange with `await info.value`.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_experimental("page.wait_for_response")
        return self._page_host().expect_call(
            "page.wait_for_response",
            exchange_params(self._page_id(), url, timeout),
            lambda raw: AsyncExchange(self._page_host(), parse_exchange(raw)),
            timeout_setting="timeout.wait",
        )

    def expect_request(
        self,
        url: URLMatcherInput | NotGiven | None = not_given,
        *,
        timeout: timedelta | NotGiven | None = not_given,
    ) -> AsyncExpectContext[models.PageRequest]:
        """Arms `page.wait_for_request` before the `async with` block runs (ADR 0080).

        The arming request is written to the engine before entering the block so
        an instant request triggered inside the block cannot slip past the wait.
        Read the matched request with `await info.value`.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_experimental("page.wait_for_request")
        return self._page_host().expect_call(
            "page.wait_for_request",
            exchange_params(self._page_id(), url, timeout),
            parse_request,
            timeout_setting="timeout.wait",
        )

    def expect_request_finished(
        self,
        url: URLMatcherInput | NotGiven | None = not_given,
        *,
        timeout: timedelta | NotGiven | None = not_given,
    ) -> AsyncExpectContext[AsyncExchange]:
        """Arms `page.wait_for_request_finished` before the block runs (ADR 0080).

        The arming request is written to the engine before entering the block so
        the matched response body is captured and kept even if the page moves on.
        Read the matched exchange with `await info.value`.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_experimental("page.wait_for_request_finished")
        return self._page_host().expect_call(
            "page.wait_for_request_finished",
            request_finished_params(self._page_id(), url, timeout),
            lambda raw: AsyncExchange(self._page_host(), parse_exchange(raw)),
            timeout_setting="timeout.wait",
        )

    @overload
    def expect_event(
        self,
        event: Literal["console"],
        *,
        predicate: Callable[[models.ConsoleMessage], Awaitable[bool] | bool]
        | None = None,
        timeout: timedelta | NotGiven | None = not_given,
    ) -> AsyncExpectContext[models.ConsoleMessage]: ...

    @overload
    def expect_event(
        self,
        event: Literal["pageerror"],
        *,
        predicate: Callable[[models.WebError], Awaitable[bool] | bool] | None = None,
        timeout: timedelta | NotGiven | None = not_given,
    ) -> AsyncExpectContext[models.WebError]: ...

    @overload
    def expect_event(
        self,
        event: Literal["request", "requestfinished", "requestfailed"],
        *,
        predicate: Callable[[models.PageRequest], Awaitable[bool] | bool] | None = None,
        timeout: timedelta | NotGiven | None = not_given,
    ) -> AsyncExpectContext[models.PageRequest]: ...

    @overload
    def expect_event(
        self,
        event: Literal["response"],
        *,
        predicate: Callable[[models.PageExchange], Awaitable[bool] | bool]
        | None = None,
        timeout: timedelta | NotGiven | None = not_given,
    ) -> AsyncExpectContext[models.PageExchange]: ...

    @overload
    def expect_event(
        self,
        event: Literal["websocket"],
        *,
        predicate: Callable[[AsyncWebSocket], Awaitable[bool] | bool] | None = None,
        timeout: timedelta | NotGiven | None = not_given,
    ) -> AsyncExpectContext[AsyncWebSocket]: ...

    @overload
    def expect_event(
        self,
        event: Literal["load", "domcontentloaded", "crash", "close"],
        *,
        predicate: Callable[[models.PageFired], Awaitable[bool] | bool] | None = None,
        timeout: timedelta | NotGiven | None = not_given,
    ) -> AsyncExpectContext[models.PageFired]: ...

    @overload
    def expect_event(
        self,
        event: Literal["popup"],
        *,
        predicate: Callable[[models.PagePopup], Awaitable[bool] | bool] | None = None,
        timeout: timedelta | NotGiven | None = not_given,
    ) -> AsyncExpectContext[models.PagePopup]: ...

    def expect_event(
        self,
        event: str,
        *,
        predicate: Callable[[Any], Awaitable[bool] | bool] | None = None,
        timeout: timedelta | NotGiven | None = not_given,
    ) -> AsyncExpectContext[object]:
        """Arms a one-shot `page.on` wait before the block runs (ADRs 0080, 0081).

        Cancels the listener as soon as one matching event arrives, `timeout`
        elapses, or the block exits with an exception. Events for which
        `predicate` returns `False` are skipped.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_experimental("page.on")
        listened, payload, opens = self._resolve_page_event(event)
        warn_entry(f"page.{listened}", EXPERIMENTAL_EVENTS, DEPRECATED_EVENTS)
        return self._page_host().expect_event(
            "page.on",
            page_on_params(self._page_id(), listened),
            f"page.{listened}",
            payload,
            predicate=predicate,
            timeout=timeout,
            opens=opens,
        )

    @overload
    async def wait_for_event(
        self,
        event: Literal["console"],
        *,
        predicate: Callable[[models.ConsoleMessage], Awaitable[bool] | bool]
        | None = None,
        timeout: timedelta | NotGiven | None = not_given,
    ) -> models.ConsoleMessage: ...

    @overload
    async def wait_for_event(
        self,
        event: Literal["pageerror"],
        *,
        predicate: Callable[[models.WebError], Awaitable[bool] | bool] | None = None,
        timeout: timedelta | NotGiven | None = not_given,
    ) -> models.WebError: ...

    @overload
    async def wait_for_event(
        self,
        event: Literal["request", "requestfinished", "requestfailed"],
        *,
        predicate: Callable[[models.PageRequest], Awaitable[bool] | bool] | None = None,
        timeout: timedelta | NotGiven | None = not_given,
    ) -> models.PageRequest: ...

    @overload
    async def wait_for_event(
        self,
        event: Literal["response"],
        *,
        predicate: Callable[[models.PageExchange], Awaitable[bool] | bool]
        | None = None,
        timeout: timedelta | NotGiven | None = not_given,
    ) -> models.PageExchange: ...

    @overload
    async def wait_for_event(
        self,
        event: Literal["websocket"],
        *,
        predicate: Callable[[AsyncWebSocket], Awaitable[bool] | bool] | None = None,
        timeout: timedelta | NotGiven | None = not_given,
    ) -> AsyncWebSocket: ...

    @overload
    async def wait_for_event(
        self,
        event: Literal["load", "domcontentloaded", "crash", "close"],
        *,
        predicate: Callable[[models.PageFired], Awaitable[bool] | bool] | None = None,
        timeout: timedelta | NotGiven | None = not_given,
    ) -> models.PageFired: ...

    @overload
    async def wait_for_event(
        self,
        event: Literal["popup"],
        *,
        predicate: Callable[[models.PagePopup], Awaitable[bool] | bool] | None = None,
        timeout: timedelta | NotGiven | None = not_given,
    ) -> models.PagePopup: ...

    async def wait_for_event(
        self,
        event: str,
        *,
        predicate: Callable[[Any], Awaitable[bool] | bool] | None = None,
        timeout: timedelta | NotGiven | None = not_given,
    ) -> object:
        """Waits for one matching `event` on this page (ADRs 0080 and 0081).

        Arms `page.on`, cancels it once a matching event arrives or `timeout`
        elapses, and skips events for which `predicate` returns `False`. When
        the event is triggered by your own action, prefer `expect_event`.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_experimental("page.on")
        listened, payload, opens = self._resolve_page_event(event)
        warn_entry(f"page.{listened}", EXPERIMENTAL_EVENTS, DEPRECATED_EVENTS)
        return await self._page_host().wait_event(
            "page.on",
            page_on_params(self._page_id(), listened),
            f"page.{listened}",
            payload,
            predicate=predicate,
            timeout=timeout,
            opens=opens,
        )

    @deprecated(WAIT_FOR_TIMEOUT_DEPRECATED)
    async def wait_for_timeout(self, ms: Never) -> NoReturn:
        """Removed: a fixed sleep waits for nothing in particular (ADR 0080).

        Use an app-state wait (`wait_for_url`, `wait_for_response`,
        `expect_response`, `wait_for_request`, `expect_request`,
        `wait_for_request_finished`, `expect_request_finished`,
        `wait_for_load_state`, `wait_for_function`, `wait_for_event`,
        `expect_event`, `locator.wait_for`, or `locator.wait_for_count`), or
        the host's own timer (`asyncio.sleep` / `anyio.sleep` / `time.sleep`)
        when a deliberate delay is truly needed.
        """
        del ms
        raise removed_wait_for_timeout_error()


class PageWaiters(PageLocators, ABC):
    """Hand-written sync page wait helpers inherited by `Page` (ADR 0080)."""

    @abstractmethod
    def _page_host(self) -> HandleHost[models.PageId]: ...

    @abstractmethod
    def _resolve_page_event(
        self, event: str
    ) -> tuple[str, type[BaseModel], Opens[Any, Any] | None]: ...

    def expect_response(
        self,
        url: URLMatcherInput | NotGiven | None = not_given,
        *,
        timeout: timedelta | NotGiven | None = not_given,
    ) -> ExpectContext[Exchange]:
        """Arms `page.wait_for_response` before the `with` block runs (ADR 0080).

        The arming request is written to the engine before entering the block so
        an instant response triggered inside the block cannot slip past the wait.
        Read the matched exchange with `info.value`.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_experimental("page.wait_for_response")
        return self._page_host().expect_call(
            "page.wait_for_response",
            exchange_params(self._page_id(), url, timeout),
            lambda raw: Exchange(self._page_host(), parse_exchange(raw)),
            timeout_setting="timeout.wait",
        )

    def expect_request(
        self,
        url: URLMatcherInput | NotGiven | None = not_given,
        *,
        timeout: timedelta | NotGiven | None = not_given,
    ) -> ExpectContext[models.PageRequest]:
        """Arms `page.wait_for_request` before the `with` block runs (ADR 0080).

        The arming request is written to the engine before entering the block so
        an instant request triggered inside the block cannot slip past the wait.
        Read the matched request with `info.value`.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_experimental("page.wait_for_request")
        return self._page_host().expect_call(
            "page.wait_for_request",
            exchange_params(self._page_id(), url, timeout),
            parse_request,
            timeout_setting="timeout.wait",
        )

    def expect_request_finished(
        self,
        url: URLMatcherInput | NotGiven | None = not_given,
        *,
        timeout: timedelta | NotGiven | None = not_given,
    ) -> ExpectContext[Exchange]:
        """Arms `page.wait_for_request_finished` before the `with` block runs.

        The arming request is written to the engine before entering the block so
        the matched response body is captured and kept even if the page moves on.
        Read the matched exchange with `info.value`.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_experimental("page.wait_for_request_finished")
        return self._page_host().expect_call(
            "page.wait_for_request_finished",
            request_finished_params(self._page_id(), url, timeout),
            lambda raw: Exchange(self._page_host(), parse_exchange(raw)),
            timeout_setting="timeout.wait",
        )

    @overload
    def expect_event(
        self,
        event: Literal["console"],
        *,
        predicate: Callable[[models.ConsoleMessage], bool] | None = None,
        timeout: timedelta | NotGiven | None = not_given,
    ) -> ExpectContext[models.ConsoleMessage]: ...

    @overload
    def expect_event(
        self,
        event: Literal["pageerror"],
        *,
        predicate: Callable[[models.WebError], bool] | None = None,
        timeout: timedelta | NotGiven | None = not_given,
    ) -> ExpectContext[models.WebError]: ...

    @overload
    def expect_event(
        self,
        event: Literal["request", "requestfinished", "requestfailed"],
        *,
        predicate: Callable[[models.PageRequest], bool] | None = None,
        timeout: timedelta | NotGiven | None = not_given,
    ) -> ExpectContext[models.PageRequest]: ...

    @overload
    def expect_event(
        self,
        event: Literal["response"],
        *,
        predicate: Callable[[models.PageExchange], bool] | None = None,
        timeout: timedelta | NotGiven | None = not_given,
    ) -> ExpectContext[models.PageExchange]: ...

    @overload
    def expect_event(
        self,
        event: Literal["websocket"],
        *,
        predicate: Callable[[WebSocket], bool] | None = None,
        timeout: timedelta | NotGiven | None = not_given,
    ) -> ExpectContext[WebSocket]: ...

    @overload
    def expect_event(
        self,
        event: Literal["load", "domcontentloaded", "crash", "close"],
        *,
        predicate: Callable[[models.PageFired], bool] | None = None,
        timeout: timedelta | NotGiven | None = not_given,
    ) -> ExpectContext[models.PageFired]: ...

    @overload
    def expect_event(
        self,
        event: Literal["popup"],
        *,
        predicate: Callable[[models.PagePopup], bool] | None = None,
        timeout: timedelta | NotGiven | None = not_given,
    ) -> ExpectContext[models.PagePopup]: ...

    def expect_event(
        self,
        event: str,
        *,
        predicate: Callable[[Any], bool] | None = None,
        timeout: timedelta | NotGiven | None = not_given,
    ) -> ExpectContext[object]:
        """Arms a one-shot `page.on` wait before the block runs (ADRs 0080, 0081).

        Cancels the listener as soon as one matching event arrives, `timeout`
        elapses, or the block exits with an exception. Events for which
        `predicate` returns `False` are skipped.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_experimental("page.on")
        listened, payload, opens = self._resolve_page_event(event)
        warn_entry(f"page.{listened}", EXPERIMENTAL_EVENTS, DEPRECATED_EVENTS)
        return self._page_host().expect_event(
            "page.on",
            page_on_params(self._page_id(), listened),
            f"page.{listened}",
            payload,
            predicate=predicate,
            timeout=timeout,
            opens=opens,
        )

    @overload
    def wait_for_event(
        self,
        event: Literal["console"],
        *,
        predicate: Callable[[models.ConsoleMessage], bool] | None = None,
        timeout: timedelta | NotGiven | None = not_given,
    ) -> models.ConsoleMessage: ...

    @overload
    def wait_for_event(
        self,
        event: Literal["pageerror"],
        *,
        predicate: Callable[[models.WebError], bool] | None = None,
        timeout: timedelta | NotGiven | None = not_given,
    ) -> models.WebError: ...

    @overload
    def wait_for_event(
        self,
        event: Literal["request", "requestfinished", "requestfailed"],
        *,
        predicate: Callable[[models.PageRequest], bool] | None = None,
        timeout: timedelta | NotGiven | None = not_given,
    ) -> models.PageRequest: ...

    @overload
    def wait_for_event(
        self,
        event: Literal["response"],
        *,
        predicate: Callable[[models.PageExchange], bool] | None = None,
        timeout: timedelta | NotGiven | None = not_given,
    ) -> models.PageExchange: ...

    @overload
    def wait_for_event(
        self,
        event: Literal["websocket"],
        *,
        predicate: Callable[[WebSocket], bool] | None = None,
        timeout: timedelta | NotGiven | None = not_given,
    ) -> WebSocket: ...

    @overload
    def wait_for_event(
        self,
        event: Literal["load", "domcontentloaded", "crash", "close"],
        *,
        predicate: Callable[[models.PageFired], bool] | None = None,
        timeout: timedelta | NotGiven | None = not_given,
    ) -> models.PageFired: ...

    @overload
    def wait_for_event(
        self,
        event: Literal["popup"],
        *,
        predicate: Callable[[models.PagePopup], bool] | None = None,
        timeout: timedelta | NotGiven | None = not_given,
    ) -> models.PagePopup: ...

    def wait_for_event(
        self,
        event: str,
        *,
        predicate: Callable[[Any], bool] | None = None,
        timeout: timedelta | NotGiven | None = not_given,
    ) -> object:
        """Waits for one matching `event` on this page (ADRs 0080 and 0081).

        Arms `page.on`, cancels it once a matching event arrives or `timeout`
        elapses, and skips events for which `predicate` returns `False`. When
        the event is triggered by your own action, prefer `expect_event`.

        Experimental: outside semver until it is promoted (ADR 0030).
        """
        warn_experimental("page.on")
        listened, payload, opens = self._resolve_page_event(event)
        warn_entry(f"page.{listened}", EXPERIMENTAL_EVENTS, DEPRECATED_EVENTS)
        return self._page_host().wait_event(
            "page.on",
            page_on_params(self._page_id(), listened),
            f"page.{listened}",
            payload,
            predicate=predicate,
            timeout=timeout,
            opens=opens,
        )

    @deprecated(WAIT_FOR_TIMEOUT_DEPRECATED)
    def wait_for_timeout(self, ms: Never) -> NoReturn:
        """Removed: a fixed sleep waits for nothing in particular (ADR 0080).

        Use an app-state wait (`wait_for_url`, `wait_for_response`,
        `expect_response`, `wait_for_request`, `expect_request`,
        `wait_for_request_finished`, `expect_request_finished`,
        `wait_for_load_state`, `wait_for_function`, `wait_for_event`,
        `expect_event`, `locator.wait_for`, or `locator.wait_for_count`), or
        the host's own timer (`asyncio.sleep` / `anyio.sleep` / `time.sleep`)
        when a deliberate delay is truly needed.
        """
        del ms
        raise removed_wait_for_timeout_error()

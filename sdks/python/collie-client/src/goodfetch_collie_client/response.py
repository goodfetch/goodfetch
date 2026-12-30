"""The response a page's request got, such as a navigation's document (ADR 0085).

What `page.goto`, `reload`, `go_back`, `go_forward` and `request` answer.
Its head is in hand; its body is read on demand, through `response.body`,
from the file the engine keeps it in, which a Client on the same machine
reads (ADR 0118). `AsyncResponse` is the async API's, `Response` its sync
twin's. Python keeps Playwright's spellings, its head's properties
included; Rust's `Response` and TypeScript's are its twins.
"""

from __future__ import annotations

import base64
import binascii
import contextlib
import functools
import hashlib
import math
import re
from pathlib import Path
from typing import TYPE_CHECKING, cast

import anyio
import anyio.to_thread

from goodfetch_collie_client import _decoding
from goodfetch_collie_client._file_saving import CHUNKS_AHEAD
from goodfetch_collie_client._framing import object_members
from goodfetch_collie_client._rpc import CallDeadline
from goodfetch_collie_client.caller import result_of
from goodfetch_collie_client.generated.errors import (
    BodyNotFoundError,
    BodyUnavailableError,
    ResponseNotJSONError,
)
from goodfetch_collie_client.markers import warn_experimental
from goodfetch_collie_client.portal import call_sync

if TYPE_CHECKING:
    from goodfetch_collie_client.connection import ClientConnection
    from goodfetch_collie_client.generated import models
    from goodfetch_collie_client.handle import AsyncHandleHost, HandleHost
    from goodfetch_collie_client.json_values import JSONValue

__all__ = ["AsyncExchange", "AsyncResponse", "Exchange", "Response"]

_BODY = "response.body"
_PAGE_BODY = "page.body"
_TIMEOUT = "timeout.wait"
_STRICT_BASE64 = re.compile(
    r"^(?:[A-Za-z0-9+/]{4})*"
    r"(?:[A-Za-z0-9+/][AQgw]==|[A-Za-z0-9+/]{2}[AEIMQUYcgkosw048]=)?$"
)


class _ResponseHead:
    """A response's head, which both APIs' responses read alike."""

    def __init__(self, response: models.PageResponse) -> None:
        """Takes the response as the engine answered it."""
        self._response = response

    @property
    def url(self) -> str:
        """Its final URL."""
        return self._response.url

    @property
    def status(self) -> int:
        """Its HTTP status."""
        return self._response.status

    @property
    def status_text(self) -> str:
        """Its status text."""
        return self._response.status_text

    @property
    def ok(self) -> bool:
        """Whether its status is a success, from 200 to 299.

        It says nothing of the page: a login page answered with a 200 is `ok`.
        """
        return 200 <= self._response.status <= 299

    @property
    def headers(self) -> dict[str, str]:
        """Its headers, their names lower-cased, as the browser received them."""
        return self._response.headers

    @property
    def encoding(self) -> str | None:
        """For a navigation's document, the encoding the browser decoded it with.

        As `document.characterSet` names it, such as `Shift_JIS` (ADR 0119);
        none for another response, and for a navigation that answered at
        `commit`, before its document was decoded.
        """
        return self._response.encoding

    @property
    def request_id(self) -> str:
        """The engine's ID for its request's hop."""
        return self._response.request_id

    @property
    def from_service_worker(self) -> bool:
        """Whether a site's service worker supplied it (ADR 0121).

        From the worker's own cache or through its own fetch.
        """
        return self._response.from_service_worker

    @property
    def redirect_chain(self) -> list[models.ResponseRedirect]:
        """Redirect hops followed to reach this response, in order (ADR 0118)."""
        return list(self._response.redirect_chain or [])

    def __repr__(self) -> str:
        """Its status and URL, as Playwright's `<Response url=… request=…>` shows."""
        return f"<{type(self).__name__} url={self.url!r} status={self.status}>"

    def _params(self, page_id: models.PageId) -> models.ResponseBodyParams:
        from goodfetch_collie_client.generated import models

        return models.ResponseBodyParams(
            page_id=page_id, request_id=self._response.request_id
        )

    def _json(self, body: bytes) -> JSONValue:
        try:
            return _decoding.json_of(body)
        except ValueError as error:
            url = self._response.url
            message = f"the body of {url} is not the JSON asked for: {error}"
            raise ResponseNotJSONError(message, url=url) from error


def _read(handle: models.BodyHandle) -> bytes:
    """The bytes of the body `handle` names, from the file the engine keeps it in.

    Raises:
        BodyUnavailableError: The file cannot be read, or holds other than
            the body's size.
    """
    try:
        body = Path(handle.path).read_bytes()
        if len(body) != handle.size:
            message = (
                f"the file holds {len(body)} bytes where the body has {handle.size}"
            )
            raise ValueError(message)
    except (OSError, ValueError) as error:
        message = f"could not read the response's body from `{handle.path}`: {error}"
        raise BodyUnavailableError(message) from error
    return body


def _sole_failure(failures: BaseExceptionGroup[BaseException]) -> BaseException:
    """Returns the lone leaf failure of `failures`, or `failures` if multiple."""
    leaves: list[BaseException] = []
    pending: list[BaseException] = [failures]
    while pending:
        failure = pending.pop()
        if isinstance(failure, BaseExceptionGroup):
            group = cast("BaseExceptionGroup[BaseException]", failure)
            pending.extend(group.exceptions)
        else:
            leaves.append(failure)
    return leaves[0] if len(leaves) == 1 else failures


async def _stream_remote_body(
    connection: ClientConnection,
    handle: models.BodyHandle,
) -> bytes:
    """Streams a remote `BodyHandle` via `page.body` under `$/credit` (ADR 0024).

    Never touches the local filesystem. Validates every incoming `$/chunk`
    incrementally (`offset == len(buf)`, strict Base64, and
    `len(buf) + len(decoded) <= handle.size`), sending `$/cancel` immediately
    and raising `BodyUnavailableError` on any violation without buffering past
    `handle.size`. On completion verifies `len(buf) == handle.size`,
    `PageBodyRead.size == handle.size`, and lowercase hex SHA-256 against
    `handle.body`.
    """
    raw_size = cast("object", handle.size)
    if isinstance(raw_size, bool) or not isinstance(raw_size, int) or raw_size < 0:
        raise BodyUnavailableError(
            f"response body handle declared invalid size {raw_size!r}"
        )
    declared_size = raw_size
    buf = bytearray()
    chunk_error: BodyUnavailableError | None = None
    call_id: list[int] = []
    call_sent = anyio.Event()
    credit_send, credit_recv = anyio.create_memory_object_stream[None](math.inf)
    stream_scope = anyio.CancelScope()

    def fail_chunk(message: str, cause: BaseException | None = None) -> None:
        nonlocal chunk_error
        if chunk_error is not None:
            return
        err = BodyUnavailableError(message)
        if cause is not None:
            err.__cause__ = cause
        chunk_error = err
        stream_scope.cancel()
        credit_send.close()

    def notified(notification: str, chunk: object) -> None:
        if notification != "$/chunk" or chunk_error is not None:
            return
        members = object_members(chunk)
        if members is None:
            fail_chunk("received malformed `$/chunk` notification for response body")
            return
        offset = members.get("offset")
        data = members.get("data")
        if (
            isinstance(offset, bool)
            or not isinstance(offset, int)
            or not isinstance(data, str)
        ):
            fail_chunk("received `$/chunk` with invalid `offset` or `data`")
            return
        if offset != len(buf):
            fail_chunk(
                f"response body chunk offset {offset} does not match "
                f"received length {len(buf)}"
            )
            return
        remaining = declared_size - len(buf)
        if data:
            if len(data) % 4 != 0:
                fail_chunk("response body chunk contains invalid Base64")
                return
            padding = 2 if data.endswith("==") else 1 if data.endswith("=") else 0
            if (len(data) // 4) * 3 - padding > remaining:
                fail_chunk(
                    f"response body chunk would exceed declared size {declared_size}"
                )
                return
            if _STRICT_BASE64.fullmatch(data) is None:
                fail_chunk("response body chunk contains invalid Base64")
                return
            try:
                decoded = base64.b64decode(data, validate=True)
            except (binascii.Error, ValueError) as exc:
                fail_chunk(
                    f"response body chunk contains invalid Base64: {exc}",
                    cause=exc,
                )
                return
            if len(decoded) > remaining:
                fail_chunk(
                    f"response body chunk would exceed declared size {declared_size}"
                )
                return
            buf.extend(decoded)
        with contextlib.suppress(anyio.ClosedResourceError, anyio.BrokenResourceError):
            credit_send.send_nowait(None)

    def sent(message_id: int) -> None:
        call_id.append(message_id)
        call_sent.set()

    async def grant_credits() -> None:
        await call_sent.wait()
        if chunk_error is not None:
            return
        await connection.notify("$/credit", {"id": call_id[0], "credits": CHUNKS_AHEAD})
        async with credit_recv:
            async for _ in credit_recv:
                if chunk_error is not None:
                    return
                await connection.notify("$/credit", {"id": call_id[0], "credits": 1})

    params: dict[str, object] = {
        "run_id": handle.run_id.root,
        "body": handle.body,
    }

    async def make_call() -> object:
        stream_result: object = None
        try:
            with stream_scope:
                stream_result = await connection.stream(
                    _PAGE_BODY,
                    params,
                    notified,
                    sent=sent,
                    deadline=CallDeadline(_TIMEOUT, None, rewrite_timeout_param=False),
                )
        except Exception:
            if chunk_error is not None:
                raise chunk_error from None
            raise
        finally:
            credit_send.close()
        if chunk_error is not None:
            raise chunk_error
        return stream_result

    result: object = None
    failed: BaseException | None = None
    try:
        async with anyio.create_task_group() as group:
            group.start_soon(grant_credits)
            result = await make_call()
            group.cancel_scope.cancel()
    except BaseExceptionGroup as failures:
        failed = _sole_failure(failures)
    if chunk_error is not None:
        raise chunk_error
    if failed is not None:
        if isinstance(failed, BodyNotFoundError):
            raise BodyUnavailableError(
                str(failed),
                operation=failed.operation,
                call_id=failed.call_id,
                run_id=failed.run_id,
                fix=failed.fix,
            ) from failed
        raise failed

    if len(buf) != declared_size:
        raise BodyUnavailableError(
            f"response body stream ended after {len(buf)} bytes "
            f"where handle declared {declared_size}"
        )
    members = object_members(result)
    reported_size = None if members is None else members.get("size")
    if (
        isinstance(reported_size, bool)
        or not isinstance(reported_size, int)
        or reported_size != declared_size
    ):
        raise BodyUnavailableError(
            f"response body stream reported size {reported_size!r} "
            f"where handle declared {declared_size}"
        )
    actual_digest = hashlib.sha256(buf).hexdigest()
    if actual_digest != handle.body:
        raise BodyUnavailableError(
            f"response body SHA-256 digest {actual_digest} "
            f"does not match handle digest {handle.body}"
        )
    return bytes(buf)


class AsyncResponse(_ResponseHead):
    """The response a page's request got, in the async API.

    A navigation's document, or what `page.request` answered. A 404 or a
    500 is a response, a value.
    """

    def __init__(
        self, host: AsyncHandleHost[models.PageId], response: models.PageResponse
    ) -> None:
        """Takes its page's host and the response; a program never constructs one."""
        super().__init__(response)
        self._host = host

    async def _read_body(self) -> tuple[bytes, str]:
        warn_experimental(_BODY)
        from goodfetch_collie_client.generated import models

        answer = await self._host.call(
            _BODY, self._params(self._host.id), timeout_setting=_TIMEOUT
        )
        handle = result_of(models.BodyHandle, answer)
        if self._host.connection.engine.kind == "remote":
            return await _stream_remote_body(
                self._host.connection, handle
            ), handle.encoding
        return await anyio.to_thread.run_sync(_read, handle), handle.encoding

    async def body(self) -> bytes:
        """Its body's bytes, once its request finished.

        Reads the body of the response a page's request got, once the request
        finished, as a page body's handle: kept already for a response
        `page.wait_for_request_finished` answered, and otherwise read from the
        browser, on the session of the frame that loaded it. A body the browser no
        longer holds, or a redirect's, which has none, raises `body_unavailable`,
        whose fix names `page.wait_for_request_finished`; one that broke off raises
        `response_truncated`, never returned as whole. Past its `timeout`,
        `timeout.wait` when the call gives none, a request that has not ended fails it
        with `deadline_exceeded`; a page that ends under it raises what ended it, as a
        call on the page does.

        Experimental: outside semver until it is promoted (ADR 0030).

        Reads a page body by its handle, for a Client that cannot read the
        handle's file: sends the body in `$/chunk` notifications of at most 64
        KiB, one per credit granted with `$/credit`, then answers its size.

        It answers its body's bytes, as the server sent them once their
        content coding is undone, read through that handle.

        Raises:
            ResponseTruncatedError: The body broke off, never returned as whole.
            BodyUnavailableError: The browser no longer holds the body, as
                after the page navigated away, or it is a redirect's, which
                has none: the engine keeps the body of a response obtained
                through `page.wait_for_request_finished` or `page.request`,
                which its fix names. Also when the file the engine keeps it
                in cannot be read.
        """
        warn_experimental(_BODY)
        body, _ = await self._read_body()
        return body

    async def text(self) -> str:
        """Its body as text, decoded with the response's own encoding (ADR 0119).

        A navigation's document decodes with the one the browser decoded it
        with, `encoding`; any other response with its BOM, then its
        `Content-Type` charset, then for HTML a `<meta>` as Chrome's prescan
        reads it (its first 1,024 bytes always, then on while only tags
        allowed in the head appear) or an XML declaration at its very
        start, for an XML type that declaration, and UTF-8 last. A legacy
        charset such as `Shift_JIS` is honoured; a BOM is left out, and a
        byte that does not decode becomes U+FFFD. Unlike Playwright's
        `text()`, which decodes every body as UTF-8, it honours the
        response's encoding, so a page that declares another one reads as
        `page.content()` does, not as mojibake.

        Raises:
            ResponseTruncatedError: `response_truncated`: the body broke off,
                never decoded as whole.
            BodyUnavailableError: The browser no longer holds the body, as
                `body()` raises it.
        """
        body, encoding = await self._read_body()
        return _decoding.decode(body, encoding)

    async def json(self) -> JSONValue:
        """Its body parsed as JSON.

        It decodes as UTF-8 whatever its charset, as JSON is, a leading BOM
        ignored.

        Raises:
            ResponseTruncatedError: `response_truncated`: the body broke off,
                as `body()` raises it.
            BodyUnavailableError: The browser no longer holds the body, as
                `body()` raises it.
            ResponseNotJSONError: The body is not JSON.
        """
        return self._json(await self.body())


class Response(_ResponseHead):
    """The response a page's request got, as `AsyncResponse` is, in the sync API."""

    def __init__(
        self, host: HandleHost[models.PageId], response: models.PageResponse
    ) -> None:
        """Takes its page's host and the response; a program never constructs one."""
        super().__init__(response)
        self._host = host

    def _read_body(self) -> tuple[bytes, str]:
        warn_experimental(_BODY)
        from goodfetch_collie_client.generated import models

        answer = self._host.call(
            _BODY, self._params(self._host.id), timeout_setting=_TIMEOUT
        )
        handle = result_of(models.BodyHandle, answer)
        if self._host.connection.engine.kind == "remote":
            body = call_sync(
                self._host.loop,
                _PAGE_BODY,
                functools.partial(_stream_remote_body, self._host.connection, handle),
            )
            return body, handle.encoding
        return _read(handle), handle.encoding

    def body(self) -> bytes:
        """Its body's bytes, once its request finished.

        Reads the body of the response a page's request got, once the request
        finished, as a page body's handle: kept already for a response
        `page.wait_for_request_finished` answered, and otherwise read from the
        browser, on the session of the frame that loaded it. A body the browser no
        longer holds, or a redirect's, which has none, raises `body_unavailable`,
        whose fix names `page.wait_for_request_finished`; one that broke off raises
        `response_truncated`, never returned as whole. Past its `timeout`,
        `timeout.wait` when the call gives none, a request that has not ended fails it
        with `deadline_exceeded`; a page that ends under it raises what ended it, as a
        call on the page does.

        Experimental: outside semver until it is promoted (ADR 0030).

        Reads a page body by its handle, for a Client that cannot read the
        handle's file: sends the body in `$/chunk` notifications of at most 64
        KiB, one per credit granted with `$/credit`, then answers its size.

        It answers its body's bytes, as the server sent them once their
        content coding is undone, read through that handle.

        Raises:
            ResponseTruncatedError: The body broke off, never returned as whole.
            BodyUnavailableError: The browser no longer holds the body, as
                after the page navigated away, or it is a redirect's, which
                has none: the engine keeps the body of a response obtained
                through `page.wait_for_request_finished` or `page.request`,
                which its fix names. Also when the file the engine keeps it
                in cannot be read.
        """
        warn_experimental(_BODY)
        body, _ = self._read_body()
        return body

    def text(self) -> str:
        """Its body as text, decoded with the response's own encoding (ADR 0119).

        A navigation's document decodes with the one the browser decoded it
        with, `encoding`; any other response with its BOM, then its
        `Content-Type` charset, then for HTML a `<meta>` as Chrome's prescan
        reads it (its first 1,024 bytes always, then on while only tags
        allowed in the head appear) or an XML declaration at its very
        start, for an XML type that declaration, and UTF-8 last. A legacy
        charset such as `Shift_JIS` is honoured; a BOM is left out, and a
        byte that does not decode becomes U+FFFD. Unlike Playwright's
        `text()`, which decodes every body as UTF-8, it honours the
        response's encoding, so a page that declares another one reads as
        `page.content()` does, not as mojibake.

        Raises:
            ResponseTruncatedError: `response_truncated`: the body broke off,
                never decoded as whole.
            BodyUnavailableError: The browser no longer holds the body, as
                `body()` raises it.
        """
        body, encoding = self._read_body()
        return _decoding.decode(body, encoding)

    def json(self) -> JSONValue:
        """Its body parsed as JSON.

        It decodes as UTF-8 whatever its charset, as JSON is, a leading BOM
        ignored.

        Raises:
            ResponseTruncatedError: `response_truncated`: the body broke off,
                as `body()` raises it.
            BodyUnavailableError: The browser no longer holds the body, as
                `body()` raises it.
            ResponseNotJSONError: The body is not JSON.
        """
        return self._json(self.body())


class AsyncExchange:
    """A page request and its response, in the async API (ADRs 0080 and 0085).

    Answered by `page.wait_for_response`, `page.expect_response`,
    `page.wait_for_request_finished`, and `page.expect_request_finished`.
    Its `response` reads its body as any `AsyncResponse` does, and one from
    `wait_for_request_finished` or `expect_request_finished` reads it whole
    even once the page has moved on.
    """

    def __init__(
        self, host: AsyncHandleHost[models.PageId], exchange: models.PageExchange
    ) -> None:
        """Takes its page's host and the exchange; a program never constructs one."""
        self._request = exchange.request
        self._response = AsyncResponse(host, exchange.response)

    @property
    def request(self) -> models.PageRequest:
        """The request, as the browser sent it."""
        return self._request

    @property
    def response(self) -> AsyncResponse:
        """The response it got."""
        return self._response

    def __repr__(self) -> str:
        """Its status and URL."""
        url = self._response.url
        status = self._response.status
        return f"<{type(self).__name__} url={url!r} status={status}>"


class Exchange:
    """A page request and its response, in the sync API (ADRs 0080 and 0085).

    Answered by `page.wait_for_response`, `page.expect_response`,
    `page.wait_for_request_finished`, and `page.expect_request_finished`.
    Its `response` reads its body as any `Response` does, and one from
    `wait_for_request_finished` or `expect_request_finished` reads it whole
    even once the page has moved on.
    """

    def __init__(
        self, host: HandleHost[models.PageId], exchange: models.PageExchange
    ) -> None:
        """Takes its page's host and the exchange; a program never constructs one."""
        self._request = exchange.request
        self._response = Response(host, exchange.response)

    @property
    def request(self) -> models.PageRequest:
        """The request, as the browser sent it."""
        return self._request

    @property
    def response(self) -> Response:
        """The response it got."""
        return self._response

    def __repr__(self) -> str:
        """Its status and URL."""
        url = self._response.url
        status = self._response.status
        return f"<{type(self).__name__} url={url!r} status={status}>"

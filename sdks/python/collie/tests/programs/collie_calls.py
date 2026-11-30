"""What the integration tests share to call an Attached engine and read its answers.

A Connection opened one of the three ways, a page's locator and a
response whatever the way, the Goodfetch error a call raises, the lines
the engine wrote on its stderr and those a start logged, and a process's
exit code waited for off the event loop.
TypeScript's `failure`, `recordingLogger` and `startRecordingLogger` of
`@goodfetch/test-support` are their twins.
"""

from __future__ import annotations

import logging
from typing import TYPE_CHECKING

import anyio.to_thread
import pytest
from goodfetch_collie import AsyncCollie, Collie, GoodfetchError
from goodfetch_collie_client.handle import NotGiven, not_given
from goodfetch_test_support import FORK_FIX

if TYPE_CHECKING:
    from collections.abc import Awaitable, Callable, Mapping
    from datetime import timedelta

    from goodfetch_collie import (
        AsyncExtractHandler,
        AsyncNotificationHandler,
        AsyncProxyHandler,
        AsyncSecretResolver,
        EngineChoice,
        ExtractHandler,
        Limits,
        NotificationHandler,
        ProxyHandler,
        SecretResolver,
    )
    from goodfetch_collie_client.generated.handles import AsyncLocator, AsyncPage
    from goodfetch_collie_client.response import AsyncResponse
    from goodfetch_test_support import Way

CLIENT_LOGGER = "goodfetch.client"
"""The logger of the engine reached, its stderr lines and a refused log level."""

START_LOGGER = "goodfetch.client.run"
"""The logger a start that resumed or found its Run ended goes to."""


async def open_collie(
    way: Way,
    env: Mapping[str, str],
    limits: Limits | None = None,
    connect_timeout: timedelta | NotGiven | None = not_given,
    engine: EngineChoice = "auto",
    async_resolve_secret: AsyncSecretResolver | None = None,
    sync_resolve_secret: SecretResolver | None = None,
    async_extractors: Mapping[str, AsyncExtractHandler] | None = None,
    sync_extractors: Mapping[str, ExtractHandler] | None = None,
    async_proxy_providers: Mapping[str, AsyncProxyHandler] | None = None,
    sync_proxy_providers: Mapping[str, ProxyHandler] | None = None,
    async_notification_channels: Mapping[str, AsyncNotificationHandler] | None = None,
    sync_notification_channels: Mapping[str, NotificationHandler] | None = None,
) -> AsyncCollie:
    """A Connection this way opened on the engine `engine` and `env` name."""
    return await way.open(
        lambda: AsyncCollie.connect(
            env=env,
            engine=engine,
            limits=limits,
            timeout=connect_timeout,
            resolve_secret=async_resolve_secret,
            extractors=async_extractors,
            proxy_providers=async_proxy_providers,
            notification_channels=async_notification_channels,
        ),
        lambda: Collie.connect(
            env=env,
            engine=engine,
            limits=limits,
            timeout=connect_timeout,
            resolve_secret=sync_resolve_secret,
            extractors=sync_extractors,
            proxy_providers=sync_proxy_providers,
            notification_channels=sync_notification_channels,
        ),
    )


def locator_on(way: Way, page: AsyncPage, selector: str) -> AsyncLocator:
    """`page`'s locator for `selector`, its methods async whatever the way.

    A builder is a plain method in both APIs (ADR 0099), so the sync way's
    proxy hands the sync `Locator` itself, which `way.api` wraps.
    """
    built = page.locator(selector)
    return way.api(built, built)


def response_on(way: Way, response: AsyncResponse) -> AsyncResponse:
    """`response`, its body reads async whatever the way.

    A response has no `close`, so the sync way's proxy hands the sync
    `Response` itself, which `way.api` wraps; its head reads are properties,
    which the wrapper hands as they are.
    """
    return way.api(response, response)


def engine_warnings(caplog: pytest.LogCaptureFixture) -> list[str]:
    """Each line the engines wrote on stderr, which a failed play writes.

    The SDK logs them at warning; the engine `connect()` reached, at info,
    is not one.
    """
    return [
        record.getMessage()
        for record in caplog.records
        if record.name == CLIENT_LOGGER and record.levelno >= logging.WARNING
    ]


def start_lines(
    caplog: pytest.LogCaptureFixture,
) -> list[tuple[int, str, object, object]]:
    """Each line a start that resumed or found its Run ended logged.

    Its level, message, Run ID and how the Run started, from a test that
    set `START_LOGGER`'s level to info.
    """
    return [
        (
            record.levelno,
            record.getMessage(),
            getattr(record, "run_id", None),
            getattr(record, "started_as", None),
        )
        for record in caplog.records
        if record.name == START_LOGGER
    ]


async def failure(call: Awaitable[object]) -> GoodfetchError:
    """The Goodfetch error `call` raises; a call that succeeds fails the test."""
    with pytest.raises(GoodfetchError) as raised:
        await call
    return raised.value


async def exit_code(wait: Callable[[], int]) -> int:
    """The exit code `wait`, a process's blocking wait, returns, off the event loop."""
    return await anyio.to_thread.run_sync(wait)


def seen_fork_error(error: BaseException | None) -> list[object] | None:
    """What a forked child reports of the error a call raised: none when it passed."""
    if error is None:
        return None
    if not isinstance(error, GoodfetchError):
        return [type(error).__name__, str(error)]
    return [
        type(error).__name__,
        error.code,
        error.group,
        error.retryable,
        FORK_FIX in (error.fix or "").lower(),
    ]

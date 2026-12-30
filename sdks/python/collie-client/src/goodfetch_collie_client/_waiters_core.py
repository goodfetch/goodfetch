"""Pure wire-model builders and error helpers for async and sync page waiters.

Shared by `AsyncPageWaiters` and `PageWaiters` (ADRs 0080 and 0081).
Every helper here avoids eager imports of `generated.models`, keeping
`goodfetch_collie_client` import cost lightweight.
"""

from __future__ import annotations

import re
from typing import TYPE_CHECKING, Final, TypeAlias, TypedDict, cast

from goodfetch_collie_client.caller import result_of
from goodfetch_collie_client.generated.errors import (
    DeadlineExceededError,
    RemovedError,
)
from goodfetch_collie_client.handle import NotGiven, timeout_of
from goodfetch_collie_client.url_pattern import translate_regex_pattern

if TYPE_CHECKING:
    from datetime import timedelta

    from goodfetch_collie_client.generated import models

__all__ = [
    "DEFAULT_WAIT_TIMEOUT_MS",
    "WAIT_FOR_TIMEOUT_DEPRECATED",
    "CountBounds",
    "CountInput",
    "URLMatcherInput",
    "count_on_wire",
    "exchange_params",
    "page_on_params",
    "parse_exchange",
    "parse_request",
    "removed_wait_for_timeout_error",
    "request_finished_params",
    "url_matcher_on_wire",
    "wait_event_budget",
    "wait_event_deadline_error",
]

DEFAULT_WAIT_TIMEOUT_MS: Final = 30_000
"""Built-in default for `timeout.wait` (30 s, ADR 0080) when `hello` omits it."""

WAIT_FOR_TIMEOUT_FIX: Final = (
    "Use an app-state wait (`wait_for_url`, `wait_for_response`, `expect_response`, "
    "`wait_for_request`, `expect_request`, `wait_for_request_finished`, "
    "`expect_request_finished`, `wait_for_load_state`, `wait_for_function`, "
    "`wait_for_event`, `expect_event`, `locator.wait_for`, or "
    "`locator.wait_for_count`), or the host's own timer (`asyncio.sleep` / "
    "`anyio.sleep` / `time.sleep`) when a deliberate delay is truly needed."
)

WAIT_FOR_TIMEOUT_DEPRECATED: Final = (
    "Fixed sleeps are removed (ADR 0080): use an app-state wait (`wait_for_url`, "
    "`wait_for_response`, `expect_response`, `wait_for_request`, `expect_request`, "
    "`wait_for_request_finished`, `expect_request_finished`, `wait_for_load_state`, "
    "`wait_for_function`, `wait_for_event`, `expect_event`, `locator.wait_for`, or "
    "`locator.wait_for_count`), or the host's own timer (`asyncio.sleep` / "
    "`anyio.sleep` / `time.sleep`)."
)


class CountBounds(TypedDict, total=False):
    """Lower and/or upper match bounds accepted by `locator.wait_for_count`."""

    min: int | None
    max: int | None


URLMatcherInput: TypeAlias = "str | re.Pattern[str] | models.UrlMatcher"
"""A URL pattern accepted by a page wait (ADRs 0080 and 0081).

Either a glob string, a compiled regular expression (translated to the engine's
Rust `regex` syntax), or an explicit wire `UrlMatcher`.
"""

CountInput: TypeAlias = "int | CountBounds | models.Count"
"""A match count accepted by `locator.wait_for_count` (ADR 0080).

Either an exact integer count (`min == max == count`), a `{"min": ..., "max": ...}`
mapping, or an explicit wire `Count`.
"""


def url_matcher_on_wire(pattern: URLMatcherInput) -> models.UrlMatcher:
    """Converts a glob string, a `re.Pattern`, or a wire `UrlMatcher` to wire form."""
    from goodfetch_collie_client.generated import models

    if isinstance(pattern, str):
        return models.UrlMatcher.model_validate({"kind": "glob", "pattern": pattern})
    if isinstance(pattern, re.Pattern):
        raw = cast("re.Pattern[str] | re.Pattern[bytes]", pattern)
        if not isinstance(raw.pattern, str):
            msg = "URL regex patterns must be compiled from str, not bytes"
            raise TypeError(msg)
        return models.UrlMatcher.model_validate(
            {"kind": "regex", "pattern": translate_regex_pattern(raw)}
        )
    return pattern


def count_on_wire(count: CountInput) -> models.Count:
    """Converts an exact count, a bounds dict, or a wire `Count` to wire form."""
    from goodfetch_collie_client.generated import models

    if isinstance(count, int) and not isinstance(count, bool):
        return models.Count(min=count, max=count)
    if isinstance(count, models.Count):
        return count
    return models.Count.model_validate(count)


def exchange_params(
    page_id: models.PageId,
    url: URLMatcherInput | NotGiven | None,
    timeout: timedelta | NotGiven | None,
) -> models.WaitForExchangeParams:
    """Builds `WaitForExchangeParams` for `wait_for_response` / `wait_for_request`."""
    from goodfetch_collie_client.generated import models

    params = models.WaitForExchangeParams(page_id=page_id)
    if not isinstance(url, NotGiven):
        params.url = None if url is None else url_matcher_on_wire(url)
    if not isinstance(timeout, NotGiven):
        params.timeout = timeout_of(timeout, "timeout.wait")
    return params


def request_finished_params(
    page_id: models.PageId,
    url: URLMatcherInput | NotGiven | None,
    timeout: timedelta | NotGiven | None,
) -> models.WaitForRequestFinishedParams:
    """Builds `WaitForRequestFinishedParams` for `page.wait_for_request_finished`."""
    from goodfetch_collie_client.generated import models

    params = models.WaitForRequestFinishedParams(page_id=page_id)
    if not isinstance(url, NotGiven):
        params.url = None if url is None else url_matcher_on_wire(url)
    if not isinstance(timeout, NotGiven):
        params.timeout = timeout_of(timeout, "timeout.wait")
    return params


def page_on_params(page_id: models.PageId, event: str) -> models.PageOnParams:
    """Builds `PageOnParams` for `page.on`."""
    from goodfetch_collie_client.generated import models

    return models.PageOnParams(page_id=page_id, event=models.PageEventName(event))


def parse_exchange(raw: object) -> models.PageExchange:
    """Reads a wire `PageExchange` answer with deferred `generated.models` import."""
    from goodfetch_collie_client.generated import models

    return result_of(models.PageExchange, raw)


def parse_request(raw: object) -> models.PageRequest:
    """Reads a wire `PageRequest` answer with deferred `generated.models` import."""
    from goodfetch_collie_client.generated import models

    return result_of(models.PageRequest, raw)


def removed_wait_for_timeout_error() -> RemovedError:
    """The runtime `RemovedError` raised by the `page.wait_for_timeout` tombstone."""
    return RemovedError(
        "`page.wait_for_timeout` is removed: a fixed sleep waits for nothing in "
        f"particular (ADR 0080). {WAIT_FOR_TIMEOUT_FIX}",
        fix=WAIT_FOR_TIMEOUT_FIX,
    )


def wait_event_budget(
    given: timedelta | NotGiven | None,
    resolved: models.SettingLimit | None,
) -> models.SettingLimit | None:
    """The `timeout.wait` limit for one `wait_for_event` / `expect_event`, or `None`."""
    from goodfetch_collie_client.generated.models import (
        RunOrigin,
        SettingLimit,
        SettingsLayer,
    )

    if not isinstance(given, NotGiven):
        ms = timeout_of(given, "timeout.wait")
        if ms is None:
            return None
        return SettingLimit(
            key="timeout.wait",
            value=ms,
            layer=SettingsLayer.run,
            origin=RunOrigin.argument,
        )
    if resolved is not None:
        if resolved.value is None:
            return None
        if (
            isinstance(resolved.value, int)
            and not isinstance(resolved.value, bool)
            and resolved.value >= 1
        ):
            return resolved
    return SettingLimit(
        key="timeout.wait",
        value=DEFAULT_WAIT_TIMEOUT_MS,
        layer=SettingsLayer.default,
    )


def wait_event_deadline_error(
    budget: models.SettingLimit,
    event: str,
    elapsed_ms: int,
) -> DeadlineExceededError:
    """Builds `DeadlineExceededError` for a timed-out `wait_for_event`."""
    return DeadlineExceededError(
        f"`{budget.key}` ({budget.value} ms) passed while waiting for `{event}`.",
        code="deadline_exceeded",
        group="deadline_exceeded",
        retryable=True,
        fix=(
            "Raise `timeout` or `timeout.wait`, or wait for the event the page "
            "actually emits."
        ),
        limit=budget,
        details={"elapsed": max(0, elapsed_ms), "waited_for": event},
    )

"""Status-rule and Fetch edge-case errors in Python (ADRs 0092, 0093 and 0118).

Verifies error class, details, retryable flag, and UTC `datetime` `retry_after`
on `BlockedError` and `ResponseUnavailableError`. TypeScript's `errors.test.ts`
of `@goodfetch/foxhound` is its twin.

Covers: story:11-1036, story:11-1037
"""

from __future__ import annotations

from datetime import UTC, datetime

from goodfetch_collie_client._rpc import error_of_reply
from goodfetch_collie_client.generated.errors import (
    ERROR_CLASSES as COLLIE_ERROR_CLASSES,
)
from goodfetch_collie_client.generated.errors import (
    BlockedError,
    NavigationFailedError,
    PageError,
    ResponseTruncatedError,
    TooManyRedirectsError,
)
from goodfetch_foxhound.generated.errors import (
    ERROR_CLASSES as FOXHOUND_ERROR_CLASSES,
)
from goodfetch_foxhound.generated.errors import (
    ResponseNotOKError,
    ResponseUnavailableError,
)

ALL_ERROR_CLASSES = {**COLLIE_ERROR_CLASSES, **FOXHOUND_ERROR_CLASSES}


def test_response_unavailable_reads_its_retry_after_as_a_point_in_time() -> None:
    """A time sent in any offset reads in UTC; a request held unsent has none."""
    asked = ResponseUnavailableError(
        "unavailable",
        details={
            "url": "https://a.test/",
            "status": 503,
            "retry_after": "2026-11-21T10:00:00+02:00",
        },
    )
    held = ResponseUnavailableError(
        "unavailable", details={"url": "https://a.test/", "status": None}
    )

    assert (asked.retry_after, held.retry_after) == (
        datetime(2026, 11, 21, 8, tzinfo=UTC),
        None,
    )


def test_status_rules_and_fetch_edge_errors_are_client_visible() -> None:
    """Covers: story:11-1036, story:11-1037."""
    unavailable_503 = error_of_reply(
        {
            "code": -32003,
            "message": "https://fetch-edge.test/retry-after/503/long answered 503",
            "data": {
                "code": "response_unavailable",
                "retryable": True,
                "url": "https://fetch-edge.test/retry-after/503/long",
                "status": 503,
                "retry_after": "2026-11-21T10:00:00+02:00",
                "fix": "Raise `politeness.retry_after.max` or call `run.retry_failed`.",
            },
        },
        ALL_ERROR_CLASSES,
    )
    assert isinstance(unavailable_503, PageError)
    assert isinstance(unavailable_503, ResponseUnavailableError)
    assert unavailable_503.retryable is True
    assert unavailable_503.typed_details is not None
    assert unavailable_503.typed_details.status == 503
    assert "politeness.retry_after.max" in (unavailable_503.fix or "")
    assert unavailable_503.retry_after is not None
    assert unavailable_503.retry_after == datetime(2026, 11, 21, 8, tzinfo=UTC)
    assert unavailable_503.retry_after.tzinfo == UTC

    unavailable_null = error_of_reply(
        {
            "code": -32003,
            "message": "held unsent",
            "data": {
                "code": "response_unavailable",
                "retryable": True,
                "status": None,
                "retry_after": "2026-11-21T08:00:00Z",
                "fix": "Raise `politeness.retry_after.max`.",
            },
        },
        ALL_ERROR_CLASSES,
    )
    assert isinstance(unavailable_null, ResponseUnavailableError)
    assert unavailable_null.retryable is True
    assert unavailable_null.typed_details is not None
    assert unavailable_null.typed_details.status is None
    assert unavailable_null.retry_after == datetime(2026, 11, 21, 8, tzinfo=UTC)

    not_ok = error_of_reply(
        {
            "code": -32003,
            "message": "https://statuses.test/errors/404 answered 404.",
            "data": {
                "code": "response_not_ok",
                "retryable": False,
                "url": "https://statuses.test/errors/404",
                "status": 404,
                "fix": "List the status in `crawl.handle_statuses`.",
            },
        },
        ALL_ERROR_CLASSES,
    )
    assert isinstance(not_ok, PageError)
    assert isinstance(not_ok, ResponseNotOKError)
    assert not_ok.retryable is False
    assert not_ok.details["status"] == 404
    assert "crawl.handle_statuses" in (not_ok.fix or "")

    blocked = error_of_reply(
        {
            "code": -32003,
            "message": "blocked",
            "data": {
                "code": "blocked",
                "retryable": False,
                "cause": "challenge",
                "url": "https://access.test/corpus/interstitial",
                "status": 403,
                "retry_after": "2026-11-21T08:05:00Z",
            },
        },
        ALL_ERROR_CLASSES,
    )
    assert isinstance(blocked, PageError)
    assert isinstance(blocked, BlockedError)
    assert blocked.retryable is False
    assert blocked.typed_details is not None
    assert blocked.typed_details.cause == "challenge"
    assert blocked.retry_after == datetime(2026, 11, 21, 8, 5, tzinfo=UTC)

    too_many_redirects = error_of_reply(
        {
            "code": -32003,
            "message": "too many redirects",
            "data": {
                "code": "too_many_redirects",
                "retryable": False,
                "url": "https://fetch-edge.test/redirect/loop",
                "hops": ["https://fetch-edge.test/redirect/loop"],
                "limit": {"kind": "setting", "name": "fetch.redirect.max", "count": 19},
            },
        },
        ALL_ERROR_CLASSES,
    )
    assert isinstance(too_many_redirects, PageError)
    assert isinstance(too_many_redirects, TooManyRedirectsError)
    assert too_many_redirects.retryable is False
    assert too_many_redirects.typed_details is not None
    limit = too_many_redirects.typed_details.limit.root
    assert limit.kind == "setting"
    assert limit.name == "fetch.redirect.max"
    assert limit.count == 19

    truncated = error_of_reply(
        {
            "code": -32003,
            "message": "response truncated",
            "data": {
                "code": "response_truncated",
                "retryable": True,
                "url": "https://fetch-edge.test/cut/content-length",
                "received": 512,
                "expected": 4096,
            },
        },
        ALL_ERROR_CLASSES,
    )
    assert isinstance(truncated, PageError)
    assert isinstance(truncated, ResponseTruncatedError)
    assert truncated.retryable is True
    assert truncated.typed_details is not None
    assert truncated.url == "https://fetch-edge.test/cut/content-length"
    assert (truncated.typed_details.received, truncated.typed_details.expected) == (
        512,
        4096,
    )

    bad_encoding = error_of_reply(
        {
            "code": -32003,
            "message": "decoding failed",
            "data": {
                "code": "navigation_failed",
                "retryable": True,
                "url": "https://1.content-coding.test/page",
                "error": "net::ERR_CONTENT_DECODING_FAILED",
            },
        },
        ALL_ERROR_CLASSES,
    )
    assert isinstance(bad_encoding, PageError)
    assert isinstance(bad_encoding, NavigationFailedError)
    assert bad_encoding.retryable is True
    assert bad_encoding.details["error"] == "net::ERR_CONTENT_DECODING_FAILED"

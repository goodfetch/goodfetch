"""The testing kit's isolations (ADR 0105): the test engine's settings and environment.

Rust's unit tests of `goodfetch-collie-client`'s and `goodfetch-collie`'s
`testing` modules are their twins.
"""

from __future__ import annotations

import os
import sys
from datetime import UTC, datetime, timedelta
from typing import TYPE_CHECKING, TypeVar

import pytest
from goodfetch_collie_client import testing
from goodfetch_collie_client.generated.errors import (
    BlockedError,
    EffectUncertainError,
    NavigationFailedError,
    PageError,
    ProgramError,
    SettingInvalidError,
)
from goodfetch_collie_client.generated.models import (
    PageRead,
    SettingInvalidDetails,
    UncertainEffect,
)
from goodfetch_collie_client.goodfetch_error import GoodfetchError
from goodfetch_collie_client.settings import settings_on_wire

if TYPE_CHECKING:
    from collections.abc import Callable

    from goodfetch_collie_client.generated.settings import Settings

_T = TypeVar("_T")

ENGINE_PATH = "GOODFETCH_COLLIE_ENGINE_PATH"
"""Collie's engine-path variable."""

RUNTIME: dict[str, dict[str, str]] = {
    "linux": {"XDG_RUNTIME_DIR": "/tmp/test-home"},
    "darwin": {},
    "win32": {},
}
"""Runtime variables in the private home on each supported OS (ADR 0024)."""

SHORT_TIMEOUTS = {
    "action": 5_000,
    "navigation": 5_000,
    "wait": 5_000,
    "first_byte": 5_000,
    "close": 5_000,
}
"""The kit's five durations on the wire, in milliseconds."""


def test_only_the_hosts_resolve_maps_to_loopback_are_allowed_and_reached() -> None:
    """A host with one address that is not loopback is neither."""
    settings = testing.isolated(
        {
            "network": {
                "resolve": {
                    "app.test": ["127.0.0.1"],
                    "api.test": ["::1"],
                    "mapped.test": ["::ffff:127.0.0.1"],
                    "mixed.test": ["127.0.0.1", "192.0.2.1"],
                    "public.test": ["192.0.2.7"],
                    "empty.test": [],
                }
            }
        }
    )

    loopback = ["api.test", "app.test", "mapped.test"]
    assert settings_on_wire(settings)["egress"] == {
        "offline": True,
        "allowed_domains": loopback,
        "private_ranges": loopback,
    }


def test_with_no_resolve_no_host_is_allowed_and_the_durations_are_short() -> None:
    """Every host is refused, and each of the five durations is 5 s."""
    wire = settings_on_wire(testing.isolated({}))

    assert wire == {
        "browser_cache": {"read_only": True},
        "egress": {"offline": True, "allowed_domains": [], "private_ranges": []},
        "timeout": SHORT_TIMEOUTS,
    }


def test_a_test_s_own_setting_takes_the_place_of_the_kit_s() -> None:
    """Key by key, the test's settings left unchanged."""
    given: Settings = {
        "browser_cache": {"read_only": False},
        "egress": {"offline": False, "allowed_domains": ["*"]},
        "timeout": {"navigation": timedelta(minutes=1)},
    }

    wire = settings_on_wire(testing.isolated(given))

    assert wire == {
        "browser_cache": {"read_only": False},
        "egress": {"offline": False, "allowed_domains": ["*"], "private_ranges": []},
        "timeout": {**SHORT_TIMEOUTS, "navigation": 60_000},
    }
    assert given == {
        "browser_cache": {"read_only": False},
        "egress": {"offline": False, "allowed_domains": ["*"]},
        "timeout": {"navigation": timedelta(minutes=1)},
    }


def test_the_engine_reads_its_home_and_the_caller_s_browsers_and_engine_alone() -> None:
    """Every other variable of the caller is left out, `GOODFETCH_URL` included."""
    caller = {
        "GOODFETCH_HOME": "/caller/home",
        ENGINE_PATH: "/opt/goodfetch-collie",
        "GOODFETCH_URL": "ws://127.0.0.1:1",
        "PATH": "/usr/bin",
        "XDG_RUNTIME_DIR": "/caller/runtime",
        "DBUS_SESSION_BUS_ADDRESS": "unix:path=/caller/runtime/bus",
    }

    environment = testing.engine_environment(caller, "/tmp/test-home", ENGINE_PATH)

    assert environment == {
        "GOODFETCH_HOME": "/tmp/test-home",
        **RUNTIME[sys.platform],
        "GOODFETCH_BROWSERS_PATH": os.path.join("/caller/home", "browsers"),
        ENGINE_PATH: "/opt/goodfetch-collie",
    }


def test_the_caller_s_browsers_path_takes_the_place_of_its_home_s_cache() -> None:
    """`GOODFETCH_BROWSERS_PATH` names the cache, an engine path left unset."""
    caller = {
        "GOODFETCH_HOME": "/caller/home",
        "GOODFETCH_BROWSERS_PATH": "/prepared/browsers",
    }

    environment = testing.engine_environment(caller, "/tmp/test-home", ENGINE_PATH)

    assert environment == {
        "GOODFETCH_HOME": "/tmp/test-home",
        **RUNTIME[sys.platform],
        "GOODFETCH_BROWSERS_PATH": "/prepared/browsers",
    }


def test_windows_engine_environment_forwards_system_root_case_insensitively() -> None:
    """`win32` forwards a non-empty `SystemRoot` (any case) and keeps other vars out."""
    caller = {
        "GOODFETCH_HOME": "/caller/home",
        "SYSTEMROOT": r"C:\Windows",
        "PATH": r"C:\Windows\System32",
        "GOODFETCH_URL": "ws://127.0.0.1:1",
    }

    win_env = testing.engine_environment(
        caller, "/tmp/test-home", ENGINE_PATH, platform="win32"
    )
    assert win_env == {
        "GOODFETCH_HOME": "/tmp/test-home",
        "SystemRoot": r"C:\Windows",
        "GOODFETCH_BROWSERS_PATH": os.path.join("/caller/home", "browsers"),
    }

    empty_then_set = testing.engine_environment(
        {"systemroot": "", "SystemRoot": r"D:\Win"},
        "/tmp/test-home",
        ENGINE_PATH,
        platform="win32",
    )
    assert empty_then_set["SystemRoot"] == r"D:\Win"

    empty_only = testing.engine_environment(
        {"SystemRoot": ""}, "/tmp/test-home", ENGINE_PATH, platform="win32"
    )
    assert "SystemRoot" not in empty_only

    linux_env = testing.engine_environment(
        caller, "/tmp/test-home", ENGINE_PATH, platform="linux"
    )
    assert "SystemRoot" not in linux_env
    assert linux_env["XDG_RUNTIME_DIR"] == "/tmp/test-home"


def _retry_by_code(op: Callable[[int], _T]) -> _T:
    attempt = 0
    while True:
        attempt += 1
        try:
            return op(attempt)
        except GoodfetchError as err:
            if err.retryable and attempt < 3:
                continue
            raise


@pytest.mark.covers("story:11-167")
def test_fake_error_and_generated_models_work_in_unit_tests_without_an_engine() -> None:
    """`fake_error` produces typed instances with group, retryable and typed_details."""
    attempts = 0

    def flaky(n: int) -> PageRead:
        nonlocal attempts
        attempts += 1
        if n < 3:
            raise testing.fake_error(
                NavigationFailedError,
                message="transient navigation failure",
                details={"url": "https://shop.test/item", "reason": "connection_reset"},
            )
        # Python results are generated constructible models (ADR 0105).
        return PageRead(values={"title": "Widget"}, unread=[])

    result = _retry_by_code(flaky)
    assert attempts == 3
    assert result.values == {"title": "Widget"}

    non_retryable_attempts = 0
    details_model = SettingInvalidDetails(
        key="timeout.navigation",
        reason="must be positive",
    )

    def bad_setting(_n: int) -> PageRead:
        nonlocal non_retryable_attempts
        non_retryable_attempts += 1
        raise testing.fake_error(
            SettingInvalidError,
            message="timeout.navigation must be positive",
            details=details_model,
        )

    with pytest.raises(SettingInvalidError) as exc_info:
        _retry_by_code(bad_setting)
    err = exc_info.value
    assert non_retryable_attempts == 1
    assert isinstance(err, SettingInvalidError)
    assert isinstance(err, ProgramError)
    assert isinstance(err, GoodfetchError)
    assert (err.code, err.group, err.retryable) == ("setting_invalid", "program", False)
    assert err.typed_details is not None
    assert err.typed_details.key == "timeout.navigation"
    assert err.typed_details.reason == "must be positive"

    since = datetime(2026, 11, 29, 0, 0, tzinfo=UTC)
    uncertain = testing.fake_error(
        EffectUncertainError,
        message="effect may have happened",
        details=UncertainEffect(
            entry="1",
            key="charge-1",
            reason="failed_after_send",
            first_command="page.goto",
            since=since,
        ),
    )
    assert isinstance(uncertain, EffectUncertainError)
    assert isinstance(uncertain, PageError)
    assert (uncertain.code, uncertain.group, uncertain.retryable) == (
        "effect_uncertain",
        "page",
        False,
    )
    assert uncertain.typed_details is not None
    assert uncertain.typed_details.first_command == "page.goto"
    assert uncertain.typed_details.since == since

    retry_at = datetime(2026, 11, 29, 1, 0, tzinfo=UTC)
    blocked = testing.fake_error(
        BlockedError,
        message="rate limited",
        details={
            "cause": "rate_limited",
            "url": "https://shop.test/",
            "status": 429,
            "retry_after": retry_at.isoformat().replace("+00:00", "Z"),
        },
    )
    assert isinstance(blocked, BlockedError)
    assert blocked.retry_after == retry_at
    assert blocked.typed_details is not None
    assert blocked.typed_details.cause == "rate_limited"

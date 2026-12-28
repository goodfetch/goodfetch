"""Human pause and its endings (ADRs 0080, 0092 and 0113; issue 1313).

On an Attached engine and a Daemon playing the Scripted engine's script
(ADR 0069), three ways: async on asyncio, async on Trio and through the sync
`Collie`. `page.pause` takes `reason`, `until` (URL glob, regex, `UrlMatcher`,
or visible `Locator`, including semantic and chained locators) and `timeout`
(`None` for no limit; zero refused locally with `SettingInvalidError` naming
`timeout.human_pause`), stops enclosing clocks so a pause longer than
a pause longer than `timeout.action` leaves following reads and clicks
succeeding, returns `HumanPauseResult`, surfaces `HumanPauseDeclinedError`
(`person` and `note`), `DeadlineExceededError` naming `timeout.human_pause` in
`limit`, sends `$/cancel` when the program cancels an in-flight pause without
raising `CallCancelledError`, and surfaces `CallCancelledError` (`by="browser"`,
`closed="page"` or `"browser"`) when the browser closes the page or quits —
never `HumanPauseDeclinedError`. TypeScript's `human-pause.test.ts` is its twin.
"""

from __future__ import annotations

import json
import subprocess
import sys
from datetime import timedelta
from pathlib import Path
from typing import TYPE_CHECKING, cast

import anyio
import anyio.to_thread
import goodfetch_collie
import pytest
from collie_calls import engine_warnings, exit_code, failure, locator_on, open_collie
from goodfetch_collie import (
    CallCancelledDetails,
    CallCancelledError,
    CancelledBy,
    ClosedValue,
    DeadlineExceededDetails,
    DeadlineExceededError,
    HumanPause,
    HumanPauseDeclinedDetails,
    HumanPauseDeclinedError,
    HumanPauseResult,
    PauseResolvedBy,
    PauseUntil,
    RefusedError,
    RunOrigin,
    SettingInvalidError,
    SettingsLayer,
    UnavailableError,
    UrlMatcher,
    WaitedFor,
)
from goodfetch_test_support import (
    ClientCaseRecord,
    TestEnv,
    Way,
    scripted_engine_client_methods,
    scripted_engine_env,
    start_scripted_daemon,
    three_ways,
    until_scripted_engine_read,
)
from goodfetch_test_support import Product as ToolProduct

if TYPE_CHECKING:
    from collections.abc import Awaitable, Callable, Mapping

    from goodfetch_collie import EngineChoice

PROGRAMS = Path(__file__).parents[1] / "programs"
"""The folder of the host programs the sync cancellation tests start."""

PROGRAM_DEADLINE_SECONDS = 60.0
"""How long the sync host program may take."""

CANCELLED_PAUSE_COUNT = 5
"""The 1-based `page.pause` call index that the program cancels."""

COVERS_ALL = pytest.mark.covers(
    "story:11-49",
    "story:11-94",
    "story:11-96",
    "operation:page.pause",
    "error:human_pause_declined",
    "error:call_cancelled",
    "error:deadline_exceeded",
    "setting:timeout.human_pause",
)

EXPORTED_PAUSE_MODELS: tuple[tuple[str, object], ...] = (
    ("CallCancelledDetails", CallCancelledDetails),
    ("CancelledBy", CancelledBy),
    ("ClosedValue", ClosedValue),
    ("DeadlineExceededDetails", DeadlineExceededDetails),
    ("HumanPause", HumanPause),
    ("HumanPauseDeclinedDetails", HumanPauseDeclinedDetails),
    ("HumanPauseResult", HumanPauseResult),
    ("PauseResolvedBy", PauseResolvedBy),
    ("PauseUntil", PauseUntil),
    ("UrlMatcher", UrlMatcher),
    ("WaitedFor", WaitedFor),
)

LEAKED_CODEGEN_UNION_CLASSES = (
    "PauseUntil1",
    "PauseUntil2",
    "UrlMatcher1",
    "UrlMatcher2",
)

CLIENT_METHODS = [
    "hello",
    "run.start",
    "run.new_page",
    "page.pause",
    "page.evaluate",
    "locator.click",
    "page.pause",
    "page.pause",
    "page.pause",
    "page.pause",
    "$/cancel",
    "page.pause",
    "run.new_page",
    "page.pause",
    "run.finish",
]
"""Exact JSON-RPC method sequence expected by the Scripted engine."""


async def _cancelled_once_read(
    call: Callable[[], Awaitable[object]],
    home: Path,
    method: str,
    count: int,
) -> tuple[bool, bool]:
    """Cancels `call` once `home`'s engine has read `count` calls of `method`.

    Returns `(propagated_cancel, raised_call_cancelled)`.
    """
    propagated = False
    raised_call_cancelled = False

    async def calling() -> None:
        nonlocal propagated, raised_call_cancelled
        try:
            await call()
        except anyio.get_cancelled_exc_class():
            propagated = True
            raise
        except CallCancelledError:
            raised_call_cancelled = True

    async with anyio.create_task_group() as calls:
        calls.start_soon(calling)
        await until_scripted_engine_read(home, method, count=count)
        calls.cancel_scope.cancel()
    return propagated, raised_call_cancelled


def _check_exports_and_warnings(
    client_case: ClientCaseRecord,
    warnings_seen: list[str],
) -> None:
    """Checks canonical `__all__` exports, codegen leakage, and engine warnings."""
    with client_case.check(
        "canonical pause/ending model types are in goodfetch_collie.__all__"
        " without numbered codegen classes and engine emitted no warnings"
    ):
        for name, imported in EXPORTED_PAUSE_MODELS:
            assert name in goodfetch_collie.__all__
            assert getattr(goodfetch_collie, name) is imported
        for leaked in LEAKED_CODEGEN_UNION_CLASSES:
            assert leaked not in goodfetch_collie.__all__
        regex_matcher = UrlMatcher.model_validate(
            {"kind": "regex", "pattern": r"/dashboard$"}
        )
        assert regex_matcher.root.kind == "regex"
        assert warnings_seen == []


def _run_sync_host(
    test_env: TestEnv, env: Mapping[str, str], engine: str
) -> tuple[int, bytes, bytes, dict[str, object]]:
    """Runs the sync `Collie` host program on its main thread and returns its report."""
    out = test_env.folder / "human-pause-sync.json"
    host = subprocess.Popen(
        [
            sys.executable,
            str(PROGRAMS / "collie_human_pause.py"),
            str(out),
            str(test_env.home),
            engine,
        ],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        cwd=test_env.folder,
        env=dict(env),
    )
    try:
        stdout, stderr = host.communicate(timeout=PROGRAM_DEADLINE_SECONDS)
    finally:
        if host.poll() is None:
            host.kill()
            host.communicate()
    seen: dict[str, object] = (
        json.loads(out.read_text("utf-8")) if host.returncode == 0 else {}
    )
    return host.returncode, stdout, stderr, seen


async def _play_human_pause_sync(
    test_env: TestEnv,
    env: Mapping[str, str],
    client_case: ClientCaseRecord,
    *,
    engine: EngineChoice = "auto",
) -> None:
    """Runs the sync way in a child host so Ctrl+C cancels the 5th `page.pause`."""
    returncode, stdout, stderr, seen = await anyio.to_thread.run_sync(
        _run_sync_host, test_env, env, str(engine)
    )
    with client_case.check("the sync host played its calls cleanly and exited 0"):
        assert returncode == 0, stderr.decode(errors="replace")
        assert (stdout, stderr) == (b"", b"")

    with client_case.check(
        "zero timeout is refused locally with SettingInvalidError naming"
        " timeout.human_pause and timeout=None"
    ):
        zero_raw = seen["zero_timeout"]
        assert isinstance(zero_raw, dict)
        zero = cast("dict[str, object]", zero_raw)
        assert zero["code"] == "setting_invalid"
        assert zero["limit"] == ["timeout.human_pause", 0, "run", "argument"]
        fix = zero["fix"]
        assert isinstance(fix, str)
        assert "`timeout=None`" in fix

    with client_case.check(
        "pause resolved by a person reports resolved_by, person and timedelta"
        " waited > timeout.action while following evaluate and click succeed"
    ):
        assert seen["by_person"] == {
            "resolved_by": "person",
            "person": "alice",
            "waited_ms": 5000,
            "waited_is_timedelta": True,
            "title": "Dashboard",
        }

    with client_case.check(
        "pause resolved by a visible semantic/chained locator condition with"
        " timeout=None reports condition, timedelta waited and no person"
    ):
        assert seen["by_condition"] == {
            "resolved_by": "condition",
            "person": None,
            "waited_ms": 1200,
            "waited_is_timedelta": True,
        }

    with client_case.check(
        "a declined pause raises HumanPauseDeclinedError under RefusedError"
        " with typed person and note"
    ):
        assert seen["declined"] == {
            "code": "human_pause_declined",
            "group": "refused",
            "retryable": False,
            "person": "alice",
            "note": "wrong account",
        }

    with client_case.check(
        "a timed-out pause raises retryable DeadlineExceededError naming"
        " timeout.human_pause in limit"
    ):
        assert seen["timed_out"] == {
            "code": "deadline_exceeded",
            "group": "deadline_exceeded",
            "retryable": True,
            "limit": ["timeout.human_pause", 5000, "run"],
            "details": {"elapsed": 5000, "waited_for": "answer"},
            "elapsed": 5000,
            "waited_for": "answer",
        }

    with client_case.check(
        "cancelling an in-flight pause sends $/cancel and propagates cancellation,"
        " never CallCancelledError"
    ):
        assert seen["program_cancelled"] is True
        assert seen["program_cancel_raised_call_cancelled"] is False
        assert scripted_engine_client_methods(test_env.home) == CLIENT_METHODS

    with client_case.check(
        "closing the page or quitting the browser raises CallCancelledError"
        " with by='browser', closed='page'|'browser' and person=None, never"
        " HumanPauseDeclinedError"
    ):
        assert seen["page_closed"] == {
            "code": "call_cancelled",
            "group": "unavailable",
            "retryable": False,
            "by": "browser",
            "closed": "page",
            "person": None,
        }
        assert seen["browser_quit"] == {
            "code": "call_cancelled",
            "group": "unavailable",
            "retryable": False,
            "by": "browser",
            "closed": "browser",
            "person": None,
        }

    raw_warnings = seen["warnings"]
    assert isinstance(raw_warnings, list)
    warnings_list = cast("list[object]", raw_warnings)
    _check_exports_and_warnings(client_case, [str(item) for item in warnings_list])


async def _play_human_pause(
    way: Way,
    test_env: TestEnv,
    env: Mapping[str, str],
    client_case: ClientCaseRecord,
    caplog: pytest.LogCaptureFixture,
    *,
    engine: EngineChoice = "auto",
) -> None:
    if way is Way.SYNC:
        await _play_human_pause_sync(test_env, env, client_case, engine=engine)
        return

    collie = await open_collie(way, env, engine=engine)
    run = await collie.start(
        settings={
            "timeout": {
                "action": timedelta(seconds=1),
                "human_pause": timedelta(seconds=5),
            }
        }
    )
    page = await run.new_page()

    # Zero timeout is refused locally before anything is sent.
    zero_timeout = await failure(page.pause(timeout=timedelta(0)))

    # (a) Pause resolved by a person, passing a URL glob string directly,
    # lasting longer than `timeout.action`, followed by a read and a click
    # that succeed because enclosing clocks stopped.
    by_person = await page.pause(
        reason="Complete MFA in the browser",
        until="**/dashboard**",
        timeout=timedelta(seconds=30),
    )
    title = await page.evaluate("() => document.title")
    await locator_on(way, page, "#continue").click()

    # (b) Pause resolved by a semantic/chained visible locator passed directly
    # with no timeout (`None`).
    by_condition = await page.pause(
        until=page.get_by_role("button", name="Continue").first,
        timeout=None,
    )

    # (c) Person declines the pause.
    declined = await failure(page.pause(reason="Approve payment transfer"))

    # (d) Pause times out against `timeout.human_pause`.
    timed_out = await failure(page.pause(reason="Wait for operator review"))

    # (e) Program cancels an in-flight pause -> sends `$/cancel` naming its id
    # and propagates task cancellation without raising `CallCancelledError`.
    (
        program_cancelled,
        program_cancel_raised_call_cancelled,
    ) = await _cancelled_once_read(
        lambda: page.pause(reason="Wait for check the program cancels"),
        test_env.home,
        "page.pause",
        CANCELLED_PAUSE_COUNT,
    )

    # (f) Browser closes the page, then browser quits on a second page —
    # both raise `call_cancelled`, never `human_pause_declined`.
    page_closed = await failure(page.pause(reason="Complete login"))
    page2 = await run.new_page()
    browser_quit = await failure(page2.pause(reason="Complete verification"))

    await run.finish()
    await collie.close()

    with client_case.check(
        "zero timeout is refused locally with SettingInvalidError naming"
        " timeout.human_pause and timeout=None"
    ):
        assert isinstance(zero_timeout, SettingInvalidError)
        assert zero_timeout.code == "setting_invalid"
        assert zero_timeout.limit is not None
        assert (
            zero_timeout.limit.key,
            zero_timeout.limit.value,
            zero_timeout.limit.layer,
            zero_timeout.limit.origin,
        ) == ("timeout.human_pause", 0, SettingsLayer.run, RunOrigin.argument)
        assert zero_timeout.fix is not None
        assert "`timeout=None`" in zero_timeout.fix

    with client_case.check(
        "pause resolved by a person reports resolved_by, person and timedelta"
        " waited > timeout.action while following evaluate and click succeed"
    ):
        assert isinstance(by_person, HumanPauseResult)
        assert by_person.resolved_by == PauseResolvedBy.person
        assert by_person.person == "alice"
        assert isinstance(by_person.waited, timedelta)
        assert by_person.waited == timedelta(seconds=5)
        assert by_person.waited > timedelta(seconds=1)
        assert title == "Dashboard"

    with client_case.check(
        "pause resolved by a visible semantic/chained locator condition with"
        " timeout=None reports condition, timedelta waited and no person"
    ):
        assert isinstance(by_condition, HumanPauseResult)
        assert by_condition.resolved_by == PauseResolvedBy.condition
        assert isinstance(by_condition.waited, timedelta)
        assert by_condition.waited == timedelta(milliseconds=1200)
        assert by_condition.person is None

    with client_case.check(
        "a declined pause raises HumanPauseDeclinedError under RefusedError"
        " with typed person and note"
    ):
        assert isinstance(declined, HumanPauseDeclinedError)
        assert isinstance(declined, RefusedError)
        assert (declined.code, declined.group, declined.retryable) == (
            "human_pause_declined",
            "refused",
            False,
        )
        assert isinstance(declined.typed_details, HumanPauseDeclinedDetails)
        assert declined.typed_details.person == "alice"
        assert declined.typed_details.note == "wrong account"

    with client_case.check(
        "a timed-out pause raises retryable DeadlineExceededError naming"
        " timeout.human_pause in limit"
    ):
        assert isinstance(timed_out, DeadlineExceededError)
        assert (timed_out.code, timed_out.group, timed_out.retryable) == (
            "deadline_exceeded",
            "deadline_exceeded",
            True,
        )
        assert timed_out.limit is not None
        assert (
            timed_out.limit.key,
            timed_out.limit.value,
            timed_out.limit.layer,
        ) == ("timeout.human_pause", 5000, SettingsLayer.run)
        assert timed_out.details == {"elapsed": 5000, "waited_for": "answer"}
        parsed_deadline = DeadlineExceededDetails.model_validate(timed_out.details)
        assert parsed_deadline.elapsed == 5000
        assert parsed_deadline.waited_for == WaitedFor("answer")

    with client_case.check(
        "cancelling an in-flight pause sends $/cancel and propagates cancellation,"
        " never CallCancelledError"
    ):
        assert program_cancelled is True
        assert program_cancel_raised_call_cancelled is False
        assert scripted_engine_client_methods(test_env.home) == CLIENT_METHODS

    with client_case.check(
        "closing the page or quitting the browser raises CallCancelledError"
        " with by='browser', closed='page'|'browser' and person=None, never"
        " HumanPauseDeclinedError"
    ):
        for err, expected_closed in (
            (page_closed, "page"),
            (browser_quit, "browser"),
        ):
            assert isinstance(err, CallCancelledError)
            assert isinstance(err, UnavailableError)
            assert not isinstance(err, HumanPauseDeclinedError)
            assert (err.code, err.group, err.retryable) == (
                "call_cancelled",
                "unavailable",
                False,
            )
            assert isinstance(err.typed_details, CallCancelledDetails)
            assert err.typed_details.by == "browser"
            assert err.typed_details.closed == expected_closed
            assert err.typed_details.person is None

    _check_exports_and_warnings(client_case, engine_warnings(caplog))


@COVERS_ALL
@pytest.mark.client_case(id="human-pause-and-endings", mode="attached")
@three_ways
async def test_human_pause_and_endings_attached(
    way: Way,
    test_env: TestEnv,
    product: ToolProduct,
    client_case: ClientCaseRecord,
    caplog: pytest.LogCaptureFixture,
) -> None:
    """Human pause and its endings (attached)."""
    env = scripted_engine_env(
        test_env, product, "sdk-python/run/human-pause-and-endings.json"
    )
    await _play_human_pause(way, test_env, env, client_case, caplog)


@COVERS_ALL
@pytest.mark.client_case(id="human-pause-and-endings", mode="daemon")
@three_ways
async def test_human_pause_and_endings_daemon(
    way: Way,
    test_env: TestEnv,
    client_case: ClientCaseRecord,
    caplog: pytest.LogCaptureFixture,
) -> None:
    """Human pause and its endings (daemon)."""
    daemon = start_scripted_daemon(
        test_env,
        "sdk-python/run/human-pause-and-endings-from-a-daemon.json",
        "socket",
        recorded=True,
    )
    await _play_human_pause(
        way, test_env, test_env.env, client_case, caplog, engine="daemon"
    )
    code = await exit_code(daemon.wait)
    with client_case.check("the Daemon played its script through"):
        assert code == 0

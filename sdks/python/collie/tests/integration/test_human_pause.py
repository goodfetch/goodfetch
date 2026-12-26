"""Human pause and its endings (ADRs 0080, 0092 and 0113; issue 1313).

On an Attached engine and a Daemon playing the Scripted engine's script
(ADR 0069), three ways: async on asyncio, async on Trio and through the sync
`Collie`. `page.pause` takes `reason`, `until` (URL matcher or visible
selector) and `timeout` (`None` for no limit; zero refused locally with
`SettingInvalidError` naming `timeout.human_pause`), stops enclosing clocks so
a pause longer than `timeout.action` leaves following reads and clicks
succeeding, returns `HumanPauseResult`, and surfaces `HumanPauseDeclinedError`
(`person` and `note`), `DeadlineExceededError` naming `timeout.human_pause` in
`limit`, and `CallCancelledError` (`by="browser"`, `closed="page"` or
`"browser"`) when the browser closes the page or quits — never
`HumanPauseDeclinedError`. TypeScript's `human-pause.test.ts` is its twin.
"""

from __future__ import annotations

from datetime import timedelta
from typing import TYPE_CHECKING

import pytest
from collie_calls import engine_warnings, exit_code, failure, open_collie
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
    PauseUntil1,
    PauseUntil2,
    RefusedError,
    RunOrigin,
    SettingInvalidError,
    SettingsLayer,
    UnavailableError,
    UrlMatcher,
    UrlMatcher1,
    UrlMatcher2,
    WaitedFor,
)
from goodfetch_test_support import (
    ClientCaseRecord,
    TestEnv,
    Way,
    scripted_engine_env,
    start_scripted_daemon,
    three_ways,
)
from goodfetch_test_support import Product as ToolProduct

if TYPE_CHECKING:
    from collections.abc import Mapping

    from goodfetch_collie import EngineChoice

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

EXPORTED_PAUSE_MODELS = (
    CallCancelledDetails,
    CancelledBy,
    ClosedValue,
    DeadlineExceededDetails,
    HumanPause,
    HumanPauseDeclinedDetails,
    HumanPauseResult,
    PauseResolvedBy,
    PauseUntil,
    PauseUntil1,
    PauseUntil2,
    UrlMatcher,
    UrlMatcher1,
    UrlMatcher2,
    WaitedFor,
)


async def _play_human_pause(
    way: Way,
    env: Mapping[str, str],
    client_case: ClientCaseRecord,
    caplog: pytest.LogCaptureFixture,
    *,
    engine: EngineChoice = "auto",
) -> None:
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

    # (a) Pause resolved by a person, lasting longer than `timeout.action`,
    # followed by a read and a click that succeed because enclosing clocks stopped.
    until_url = PauseUntil(
        PauseUntil2(
            kind="url",
            url=UrlMatcher(UrlMatcher1(kind="glob", pattern="**/dashboard**")),
        )
    )
    by_person = await page.pause(
        reason="Complete MFA in the browser",
        until=until_url,
        timeout=timedelta(seconds=30),
    )
    title = await page.evaluate("() => document.title")
    continue_button_raw = page.locator("#continue")
    await way.api(continue_button_raw, continue_button_raw).click()

    # (b) Pause resolved by its visible-selector `until` condition with no
    # timeout (`None`).
    until_visible = PauseUntil(PauseUntil1(kind="visible", selector="#dashboard-ready"))
    by_condition = await page.pause(until=until_visible, timeout=None)

    # (c) Person declines the pause.
    declined = await failure(page.pause(reason="Approve payment transfer"))

    # (d) Pause times out against `timeout.human_pause`.
    timed_out = await failure(page.pause(reason="Wait for operator review"))

    # (e) Browser closes the page, then browser quits on a second page —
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
        "pause resolved by a person reports resolved_by, person and waited >"
        " timeout.action while following evaluate and click succeed"
    ):
        assert isinstance(by_person, HumanPauseResult)
        assert by_person.resolved_by == PauseResolvedBy.person
        assert by_person.person == "alice"
        assert by_person.waited == 5000
        assert by_person.waited > 1000
        assert title == "Dashboard"

    with client_case.check(
        "pause resolved by a visible-selector condition with timeout=None"
        " reports condition, waited ms and no person"
    ):
        assert isinstance(by_condition, HumanPauseResult)
        assert by_condition.resolved_by == PauseResolvedBy.condition
        assert by_condition.waited == 1200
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
        "closing the page or quitting the browser raises CallCancelledError"
        " with by='browser' and closed='page'|'browser', never"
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

    with client_case.check(
        "all pause/ending model types are exported and engine emitted no warnings"
    ):
        assert len(EXPORTED_PAUSE_MODELS) == 15
        regex_matcher = UrlMatcher(UrlMatcher2(kind="regex", pattern=r"/dashboard$"))
        assert regex_matcher.root.kind == "regex"
        assert engine_warnings(caplog) == []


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
    await _play_human_pause(way, env, client_case, caplog)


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
    )
    await _play_human_pause(way, test_env.env, client_case, caplog, engine="daemon")
    code = await exit_code(daemon.wait)
    with client_case.check("the Daemon played its script through"):
        assert code == 0

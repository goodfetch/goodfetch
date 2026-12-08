"""The Human pause and how it ends (ADRs 0080, 0092 and 0113; issue 1313).

On an Attached engine and a Daemon playing the Scripted engine's script
(ADR 0069), three ways: async on asyncio, async on Trio and through the sync
`Collie`. `page.pause` takes `reason`, `until` (URL glob, `re.Pattern`, or
composed `Locator`), and `timeout` (`timedelta` or `None`), returns
`HumanPauseResult` with `waited` as a `timedelta`, raises
`HumanPauseDeclinedError` carrying `person` and `note`, raises
`DeadlineExceededError` naming `timeout.human_pause`, and raises
`CallCancelledError` with `by == "browser"` and `closed == "page"` (never
`HumanPauseDeclinedError`) when the page window closes in the browser.
TypeScript's `human-pause.test.ts` is its twin.
"""

from __future__ import annotations

import re
from datetime import timedelta
from typing import TYPE_CHECKING

import pytest
from collie_calls import engine_warnings, exit_code, failure, open_collie
from goodfetch_collie import (
    CallCancelledError,
    DeadlineExceededError,
    HumanPauseDeclinedError,
    PauseResolvedBy,
    RefusedError,
    UnavailableError,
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


async def _play_human_pause(
    way: Way,
    env: Mapping[str, str],
    client_case: ClientCaseRecord,
    caplog: pytest.LogCaptureFixture,
    *,
    engine: EngineChoice = "auto",
) -> None:
    collie = await open_collie(way, env, engine=engine)
    run = await collie.start()
    page = await run.new_page()

    by_person = await page.pause(reason="Complete sign-in", until="**/account")

    heading = page.get_by_role("heading", name="Welcome").first
    by_condition = await page.pause(until=heading)

    declined = await failure(
        page.pause(reason="Approve transfer", until=re.compile(r"/confirm$"))
    )

    timed_out = await failure(
        page.pause(reason="Solve challenge", timeout=timedelta(seconds=5))
    )

    browser_closed = await failure(
        page.pause(reason="Sign in in browser window", timeout=None)
    )

    await run.finish()
    await collie.close()

    with client_case.check(
        "page.pause returns HumanPauseResult with resolved_by, person, and waited"
        " as timedelta for both person and composed-locator condition endings"
    ):
        assert by_person.resolved_by == PauseResolvedBy.person
        assert by_person.person == "alice"
        assert by_person.waited == timedelta(milliseconds=5250)
        assert isinstance(by_person.waited, timedelta)

        assert by_condition.resolved_by == PauseResolvedBy.condition
        assert by_condition.person is None
        assert by_condition.waited == timedelta(milliseconds=1500)
        assert isinstance(by_condition.waited, timedelta)

    with client_case.check(
        "a person's decline raises HumanPauseDeclinedError carrying person and note"
    ):
        assert isinstance(declined, HumanPauseDeclinedError)
        assert isinstance(declined, RefusedError)
        assert (declined.code, declined.group, declined.retryable) == (
            "human_pause_declined",
            "refused",
            False,
        )
        assert declined.typed_details is not None
        assert declined.typed_details.person == "alice"
        assert declined.typed_details.note == "wrong account"

    with client_case.check(
        "a timed-out pause raises DeadlineExceededError naming timeout.human_pause"
    ):
        assert isinstance(timed_out, DeadlineExceededError)
        assert (timed_out.code, timed_out.group, timed_out.retryable) == (
            "deadline_exceeded",
            "deadline_exceeded",
            True,
        )
        assert timed_out.limit is not None
        assert timed_out.limit.key == "timeout.human_pause"

    with client_case.check(
        "a page closed in the browser outside every Client raises"
        " CallCancelledError with by='browser' and never HumanPauseDeclinedError"
    ):
        assert isinstance(browser_closed, CallCancelledError)
        assert isinstance(browser_closed, UnavailableError)
        assert not isinstance(browser_closed, HumanPauseDeclinedError)
        assert (
            browser_closed.code,
            browser_closed.group,
            browser_closed.retryable,
        ) == ("call_cancelled", "unavailable", False)
        assert browser_closed.typed_details is not None
        assert browser_closed.typed_details.by == "browser"
        assert browser_closed.typed_details.closed == "page"
        assert engine_warnings(caplog) == []


@pytest.mark.covers(
    "story:11-49",
    "story:11-94",
    "story:11-96",
    "operation:page.pause",
    "error:human_pause_declined",
    "error:call_cancelled",
    "error:deadline_exceeded",
    "setting:timeout.human_pause",
)
@pytest.mark.client_case(id="human-pause-and-ending", mode="attached")
@three_ways
async def test_human_pause_and_ending_attached(
    way: Way,
    test_env: TestEnv,
    product: ToolProduct,
    client_case: ClientCaseRecord,
    caplog: pytest.LogCaptureFixture,
) -> None:
    """Human pause and how it ends (attached)."""
    env = scripted_engine_env(
        test_env, product, "sdk-python/run/human-pause-and-ending.json"
    )
    await _play_human_pause(way, env, client_case, caplog)


@pytest.mark.covers(
    "story:11-49",
    "story:11-94",
    "story:11-96",
    "operation:page.pause",
    "error:human_pause_declined",
    "error:call_cancelled",
    "error:deadline_exceeded",
    "setting:timeout.human_pause",
)
@pytest.mark.client_case(id="human-pause-and-ending", mode="daemon")
@three_ways
async def test_human_pause_and_ending_daemon(
    way: Way,
    test_env: TestEnv,
    client_case: ClientCaseRecord,
    caplog: pytest.LogCaptureFixture,
) -> None:
    """Human pause and how it ends (daemon)."""
    daemon = start_scripted_daemon(
        test_env,
        "sdk-python/run/human-pause-and-ending-from-a-daemon.json",
        "socket",
    )
    await _play_human_pause(way, test_env.env, client_case, caplog, engine="daemon")
    code = await exit_code(daemon.wait)
    with client_case.check("the Daemon played its script through"):
        assert code == 0

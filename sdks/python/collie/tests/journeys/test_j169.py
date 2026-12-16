"""J-169, unattended Challenge raises challenge_unsolved at once.

"An unattended program meets a Challenge and gets challenge_unsolved at once,
then a person completes one in the Live view", on the `sdk-python` surface
(ADRs 0006, 0035, 0063, 0092 and 0102; spec #599, ticket #1067). Rust's
`tests/it/journeys/j169.rs` and TypeScript's `tests/journeys/J-169.test.ts`
are its twins.
"""

from __future__ import annotations

from datetime import timedelta
from typing import TYPE_CHECKING

import pytest
from goodfetch_collie import AsyncCollie, ChallengeUnsolvedError
from goodfetch_test_support import JourneyRun, journey

if TYPE_CHECKING:
    from goodfetch_collie_client.generated.settings import RunSettings


@pytest.mark.covers("story:8-72", "story:8-73", "story:8-74")
@journey("J-169", "sdk-python", browser=True)
async def test_j169(run: JourneyRun) -> None:
    """Unattended Challenge raises challenge_unsolved at once with no Human pause."""
    proving_ground = run.proving_ground
    assert proving_ground is not None, "J-169 has a Proving ground"
    challenge_url = proving_ground.url("5.access.test", "/corpus/interstitial")
    version_url = proving_ground.url("5.access.test", "/version")
    resolve = {host: [address] for host, address in proving_ground.resolve.items()}
    unattended_settings: RunSettings = {
        "network": {"resolve": resolve},
        "egress": {"private_ranges": list(proving_ground.resolve)},
        "session": {"recovery": {"human_pause": False}},
        "timeout": {
            "challenge_wait": timedelta(milliseconds=150),
            "human_pause": timedelta(seconds=60),
        },
    }

    caught: BaseException | None = None
    has_steps = False
    has_human_pause_step = True
    session_stayed_open = False

    collie = await AsyncCollie.connect(env=run.env)
    try:

        async def step_unattended_challenge() -> None:
            nonlocal caught, has_steps, has_human_pause_step, session_stayed_open
            active_run = await collie.start(settings=unattended_settings)
            page = await active_run.new_page()
            try:
                await page.goto(challenge_url)
            except ChallengeUnsolvedError as error:
                caught = error
                steps = (
                    (error.typed_details.steps or [])
                    if error.typed_details is not None
                    else []
                )
                has_steps = len(steps) > 0
                has_human_pause_step = any(step.step == "human_pause" for step in steps)
            after = await page.goto(version_url)
            session_stayed_open = after is not None and after.status == 200
            await active_run.finish()

        async def check_unattended_challenge() -> None:
            assert isinstance(caught, ChallengeUnsolvedError)
            assert has_steps
            assert not has_human_pause_step
            assert session_stayed_open

        await run.step(
            "Start an unattended Run with `session.recovery.human_pause: false`, "
            "navigate to a Proving ground Challenge that no earlier step clears, "
            "and verify `challenge_unsolved` is raised at once with no Human pause "
            "step while the Session stays open",
            step_unattended_challenge,
        )

        await run.check(
            "The unattended Challenge raises typed `challenge_unsolved` at once "
            "with `steps` showing no `human_pause`, and the Session remains open "
            "for the next navigation",
            check_unattended_challenge,
        )
    finally:
        await collie.close()

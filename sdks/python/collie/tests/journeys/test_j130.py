"""J-130, open a Session from a Saved identity, keep Sessions isolated.

"Open a Session from a Saved identity, keep Sessions isolated, and close each
with its pages", on the `sdk-python` surface (ADRs 0056, 0063, 0078 and 0092;
issue 1310). Rust's `tests/it/journeys/j130.rs` and TypeScript's
`tests/journeys/J-130.test.ts` are its twins.
"""

from __future__ import annotations

from typing import TYPE_CHECKING, cast

import anyio.to_thread
import pytest
from goodfetch_collie import AsyncCollie, ClosedError
from goodfetch_test_support import JourneyRun, journey

if TYPE_CHECKING:
    from collections.abc import Mapping, Sequence

    from goodfetch_collie import AsyncRun
    from goodfetch_collie_client.generated.handles import AsyncPage, AsyncSession
    from goodfetch_collie_client.generated.settings import RunSettings

IDENTITY_NAME = "j130-portal"
LOGIN_TOKEN = "j130-login-session-token"
SET_COOKIE_FN = (
    "({ tok }) => { "
    "document.cookie = 'j130_sid=' + tok + '; Path=/; Max-Age=86400; SameSite=Lax'; "
    "return true; "
    "}"
)


def _cookie_header(observations: Mapping[str, object], target: str) -> str | None:
    requests = cast("Sequence[Mapping[str, object]]", observations["requests"])
    for request in requests:
        if request.get("host") == "scope.test" and request.get("target") == target:
            headers = cast("Sequence[Sequence[str]]", request.get("headers", ()))
            for name, value in headers:
                if name.lower() == "cookie":
                    return value
    return None


@pytest.mark.covers("story:11-92")
@journey("J-130", "sdk-python", browser=True)
async def test_j130(run: JourneyRun) -> None:
    """Open a Session from a Saved identity, stay isolated, and close with pages."""
    proving_ground = run.proving_ground
    assert proving_ground is not None, "J-130 has a Proving ground"
    login_url = proving_ground.url("scope.test", "/storage?mark=j130-login")
    saved_check_url = proving_ground.url("scope.test", "/?pass=saved")
    fresh_check_url = proving_ground.url("scope.test", "/?pass=fresh")
    resolve = {host: [address] for host, address in proving_ground.resolve.items()}
    live_site: RunSettings = {
        "network": {"resolve": resolve},
        "egress": {"private_ranges": list(proving_ground.resolve)},
    }

    saved_cookie_header: str | None = None
    fresh_cookie_header: str | None = None
    closed_error: BaseException | None = None
    fresh_and_default_ok = False
    second_run: AsyncRun | None = None
    saved_session: AsyncSession | None = None
    saved_page: AsyncPage | None = None
    fresh_session: AsyncSession | None = None

    collie = await AsyncCollie.connect(env=run.env)
    try:

        async def step_login_and_save() -> None:
            first_run = await collie.start(settings=live_site)
            session = await first_run.new_session(source=None)
            page = await session.new_page()
            await page.goto(login_url)
            await page.evaluate(SET_COOKIE_FN, arg={"tok": LOGIN_TOKEN})
            saved_name = await session.save_identity(IDENTITY_NAME)
            assert saved_name == IDENTITY_NAME
            await first_run.finish()

        async def step_open_saved_and_fresh() -> None:
            nonlocal saved_cookie_header, fresh_cookie_header
            nonlocal second_run, saved_session, saved_page, fresh_session
            opened_run = await collie.start(settings=live_site)
            opened_saved = await opened_run.new_session(
                source={"kind": "saved_identity", "name": IDENTITY_NAME}
            )
            opened_saved_page = await opened_saved.new_page()
            await opened_saved_page.goto(saved_check_url)

            opened_fresh = await opened_run.new_session(source=None)
            opened_fresh_page = await opened_fresh.new_page()
            await opened_fresh_page.goto(fresh_check_url)

            second_run = opened_run
            saved_session = opened_saved
            saved_page = opened_saved_page
            fresh_session = opened_fresh

            observations = await anyio.to_thread.run_sync(proving_ground.observations)
            saved_cookie_header = _cookie_header(observations, "/?pass=saved")
            fresh_cookie_header = _cookie_header(observations, "/?pass=fresh")

        async def step_close_and_verify() -> None:
            nonlocal closed_error, fresh_and_default_ok
            assert second_run is not None
            assert saved_session is not None
            assert saved_page is not None
            assert fresh_session is not None

            await saved_session.close()
            try:
                await saved_page.goto(saved_check_url)
            except ClosedError as error:
                closed_error = error

            fresh_second = await fresh_session.new_page()
            default_first = await second_run.new_page()
            default_second = await second_run.new_page()
            fresh_and_default_ok = (
                default_first.session is default_second.session
                and fresh_second.session is fresh_session
                and default_first.session is not fresh_session
            )
            await second_run.finish()

        await run.step(
            "Log in on the Proving ground in a fresh Session and save the "
            "Saved identity",
            step_login_and_save,
        )
        await run.step(
            "Start a second Run, open one Session from the Saved identity and "
            "a second fresh Session, and load the Proving ground in each",
            step_open_saved_and_fresh,
        )
        await run.step(
            "Close the Saved identity Session and verify its page refuses "
            "calls with `closed` while the fresh Session and the Run's "
            "default Session keep working",
            step_close_and_verify,
        )

        async def check_saved_and_isolated() -> None:
            assert saved_cookie_header is not None
            assert LOGIN_TOKEN in saved_cookie_header
            assert fresh_cookie_header is None or (
                LOGIN_TOKEN not in fresh_cookie_header
            )

        async def check_closed_and_others_open() -> None:
            assert isinstance(closed_error, ClosedError)
            assert closed_error.code == "closed"
            assert fresh_and_default_ok

        await run.check(
            "The Session opened from the Saved identity sends the saved login "
            "cookie to the Proving ground while the fresh Session in the same "
            "Run is isolated from it",
            check_saved_and_isolated,
        )
        await run.check(
            "Closing the Saved identity Session closes its pages, while the "
            "fresh Session and the Run's default Session (reached through "
            "`page.session()`) still open pages",
            check_closed_and_others_open,
        )
    finally:
        await collie.close()

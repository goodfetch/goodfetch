"""`blocked` and `challenge_unsolved`: typed facts and Session stays open.

- Scripted engine (attached and daemon, three ways: asyncio, Trio, generated
  sync API): `BlockedError` (`PageError`) from a waiting navigation (`goto`,
  `wait_for_url`) and from the page's next call after a non-waiting click
  (once, then the next call succeeds), carrying Block cause (keeping an unknown
  cause as received), URL, status and `retry_after` as a UTC `datetime` (or
  `None`); `ChallengeUnsolvedError` (`PageError`) with Block cause (`challenge`,
  `captcha`), URL, status and ladder `steps`; and the Session stays open with
  its cookies.
- Proving ground (attached): real Proving ground block pages (rate limit with
  `Retry-After`, IP block via `goto`, click -> next-call, and `wait_for_url`)
  and an unsolved challenge raise `BlockedError` and `ChallengeUnsolvedError`,
  keeping the Session open and its cookies intact.

TypeScript's `blocked-and-challenge-unsolved.test.ts` is its twin (issue 1320).
"""

from __future__ import annotations

from datetime import UTC, datetime, timedelta
from typing import TYPE_CHECKING, cast

import pytest
from collie_calls import (
    engine_warnings,
    exit_code,
    failure,
    locator_on,
    open_collie,
    response_on,
)
from goodfetch_collie import (
    AsyncCollie,
    BlockedDetails,
    BlockedError,
    ChallengeStep,
    ChallengeStepOutcome,
    ChallengeUnsolvedDetails,
    ChallengeUnsolvedError,
    PageError,
    UrlMatcher,
)
from goodfetch_collie_client.generated.models import (
    CookieSameSite,
    NewCookie,
)
from goodfetch_test_support import (
    ClientCaseRecord,
    ProvingGround,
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

SITE_ASKS_FOR = datetime(2026, 11, 21, 8, 0, tzinfo=UTC)
RETRY_AFTER_LONG = timedelta(hours=1)

COVERS_PROVING_GROUND = pytest.mark.covers(
    "story:11-102",
    "error:blocked",
    "error:challenge_unsolved",
    "block-cause:rate_limit",
    "block-cause:ip_block",
    "block-cause:challenge",
)

COVERS_ALL = pytest.mark.covers(
    "story:11-102",
    "error:blocked",
    "error:challenge_unsolved",
    "block-cause:rate_limit",
    "block-cause:ip_block",
    "block-cause:challenge",
    "block-cause:captcha",
)


def _glob(pattern: str) -> UrlMatcher:
    return UrlMatcher.model_validate({"kind": "glob", "pattern": pattern})


async def _play_blocked_and_challenge_unsolved(
    way: Way,
    env: Mapping[str, str],
    client_case: ClientCaseRecord,
    caplog: pytest.LogCaptureFixture,
    *,
    engine: EngineChoice = "auto",
) -> None:
    collie = await open_collie(way, env, engine=engine)
    run = await collie.start()
    session = await run.new_session(source=None)
    await session.add_cookies(
        [
            NewCookie(
                name="session_tok",
                value="kept-1320",
                domain="shop.test",
                path="/",
                http_only=False,
                secure=False,
                same_site=CookieSameSite.lax,
            )
        ]
    )

    page = await session.new_page()

    rate_limited = await failure(page.goto("https://shop.test/deals"))

    await locator_on(way, page, 'a[href="/blocked"]').click()
    next_call_blocked = await failure(page.evaluate("() => document.title"))
    after_block_title = await page.evaluate("() => document.title")

    unknown_cause = await failure(page.wait_for_url(_glob("**/abroad")))

    unsolved_challenge = await failure(page.goto("https://shop.test/interstitial"))
    unsolved_captcha = await failure(page.goto("https://shop.test/captcha"))

    kept_cookies = await session.cookies(urls=["https://shop.test/"])
    ok_raw = await page.goto("https://shop.test/ok")
    ok_status = None if ok_raw is None else response_on(way, ok_raw).status

    await run.finish()
    await collie.close()

    with client_case.check(
        "waiting navigation raises BlockedError with cause, URL, status and"
        " retry_after as a UTC datetime"
    ):
        assert isinstance(rate_limited, BlockedError)
        assert isinstance(rate_limited, PageError)
        assert (
            rate_limited.code,
            rate_limited.group,
            rate_limited.retryable,
            rate_limited.url,
            rate_limited.retry_after,
        ) == ("blocked", "page", False, "https://shop.test/deals", SITE_ASKS_FOR)
        typed_rate = rate_limited.typed_details
        assert isinstance(typed_rate, BlockedDetails)
        assert (typed_rate.cause, typed_rate.status, typed_rate.retry_after) == (
            "rate_limit",
            429,
            SITE_ASKS_FOR,
        )

    with client_case.check(
        "non-waiting click surfaces BlockedError on the page's next call once"
        " and the following call succeeds"
    ):
        assert isinstance(next_call_blocked, BlockedError)
        assert isinstance(next_call_blocked, PageError)
        assert (
            next_call_blocked.code,
            next_call_blocked.group,
            next_call_blocked.retryable,
            next_call_blocked.url,
            next_call_blocked.retry_after,
        ) == ("blocked", "page", False, "https://shop.test/blocked", None)
        assert next_call_blocked.typed_details is not None
        assert (
            next_call_blocked.typed_details.cause,
            next_call_blocked.typed_details.status,
            next_call_blocked.typed_details.retry_after,
        ) == ("ip_block", 403, None)
        assert after_block_title == "After block"

    with client_case.check(
        "wait_for_url raises BlockedError keeping an unknown Block cause as received"
    ):
        assert isinstance(unknown_cause, BlockedError)
        assert isinstance(unknown_cause, PageError)
        assert (
            unknown_cause.code,
            unknown_cause.group,
            unknown_cause.retryable,
            unknown_cause.url,
            unknown_cause.retry_after,
        ) == ("blocked", "page", False, "https://shop.test/abroad", None)
        assert unknown_cause.typed_details is not None
        assert (
            unknown_cause.typed_details.cause,
            unknown_cause.typed_details.status,
            unknown_cause.typed_details.retry_after,
        ) == ("geo_block", 451, None)

    with client_case.check(
        "unsolved challenge and captcha raise ChallengeUnsolvedError (PageError)"
        " with Block cause and ladder steps"
    ):
        assert isinstance(unsolved_challenge, ChallengeUnsolvedError)
        assert isinstance(unsolved_challenge, PageError)
        assert (
            unsolved_challenge.code,
            unsolved_challenge.group,
            unsolved_challenge.retryable,
            unsolved_challenge.url,
        ) == ("challenge_unsolved", "page", False, "https://shop.test/interstitial")
        chal_details = unsolved_challenge.typed_details
        assert isinstance(chal_details, ChallengeUnsolvedDetails)
        assert (chal_details.block_cause, chal_details.status) == ("challenge", 403)
        assert chal_details.steps is not None
        assert [(s.step, s.outcome, s.reason) for s in chal_details.steps] == [
            (ChallengeStep.filter_retry, ChallengeStepOutcome.skipped, "no_filter_hit"),
            (
                ChallengeStep.timed_wait,
                ChallengeStepOutcome.timed_out,
                "timeout.challenge_wait",
            ),
            (
                ChallengeStep.human_pause,
                ChallengeStepOutcome.skipped,
                "human_pause_disabled",
            ),
        ]

        assert isinstance(unsolved_captcha, ChallengeUnsolvedError)
        assert isinstance(unsolved_captcha, PageError)
        assert (
            unsolved_captcha.code,
            unsolved_captcha.group,
            unsolved_captcha.retryable,
            unsolved_captcha.url,
        ) == ("challenge_unsolved", "page", False, "https://shop.test/captcha")
        cap_details = unsolved_captcha.typed_details
        assert isinstance(cap_details, ChallengeUnsolvedDetails)
        assert (cap_details.block_cause, cap_details.status) == ("captcha", 200)
        assert cap_details.steps is not None
        assert [(s.step, s.outcome, s.reason) for s in cap_details.steps] == [
            (
                ChallengeStep.timed_wait,
                ChallengeStepOutcome.not_cleared,
                "captcha_requires_solve",
            )
        ]

    with client_case.check(
        "the Session stays open with its cookies and continues navigating"
    ):
        assert len(kept_cookies) == 1
        assert (
            kept_cookies[0].name,
            kept_cookies[0].value,
            kept_cookies[0].domain,
            kept_cookies[0].expires,
        ) == ("session_tok", "kept-1320", "shop.test", None)
        assert ok_status == 200

    with client_case.check("the Scripted engine saw the exact wire sequence"):
        assert engine_warnings(caplog) == []


@COVERS_ALL
@pytest.mark.client_case(id="blocked-and-challenge-unsolved", mode="attached")
@three_ways
async def test_blocked_and_challenge_unsolved_attached(
    way: Way,
    test_env: TestEnv,
    product: ToolProduct,
    client_case: ClientCaseRecord,
    caplog: pytest.LogCaptureFixture,
) -> None:
    """`blocked` and `challenge_unsolved` conformance (attached, three ways)."""
    env = scripted_engine_env(
        test_env, product, "sdk-python/run/blocked-and-challenge-unsolved.json"
    )
    await _play_blocked_and_challenge_unsolved(way, env, client_case, caplog)


@COVERS_ALL
@pytest.mark.client_case(id="blocked-and-challenge-unsolved", mode="daemon")
@three_ways
async def test_blocked_and_challenge_unsolved_daemon(
    way: Way,
    test_env: TestEnv,
    client_case: ClientCaseRecord,
    caplog: pytest.LogCaptureFixture,
) -> None:
    """`blocked` and `challenge_unsolved` conformance (daemon, three ways)."""
    daemon = start_scripted_daemon(
        test_env,
        "sdk-python/run/blocked-and-challenge-unsolved-from-a-daemon.json",
        "socket",
    )
    await _play_blocked_and_challenge_unsolved(
        way, test_env.env, client_case, caplog, engine="daemon"
    )
    code = await exit_code(daemon.wait)
    with client_case.check("the Daemon played its script through"):
        assert code == 0


class TestBlockedAndChallengeUnsolvedOnProvingGround:
    """Proving ground tests for `blocked`, `challenge_unsolved`, and Session cookies."""

    @pytest.fixture
    def proving_ground_seed(self) -> int:
        """Seed for this test class's Proving ground."""
        return 1320

    @pytest.fixture
    def with_browser(self) -> bool:
        """Use the pre-installed browser cache in this test's home."""
        return True

    @COVERS_PROVING_GROUND
    @pytest.mark.anyio
    async def test_blocks_and_unsolved_challenge_keep_session_open_with_cookies(
        self,
        env: Mapping[str, str],
        proving_ground: ProvingGround,
    ) -> None:
        """Proving ground blocks and challenges keep the Session open with cookies."""
        storage_url = proving_ground.url("scope.test", "/storage?mark=py1320")
        rate_limit_url = proving_ground.url(
            "fetch-edge.test", "/retry-after/429/seconds/long"
        )
        ip_block_url = proving_ground.url("5.access.test", "/corpus/ip-block")
        corpus_index_url = proving_ground.url("5.access.test", "/corpus")
        interstitial_url = proving_ground.url("5.access.test", "/corpus/interstitial")

        collie = await AsyncCollie.connect(env=env)
        try:
            run = await collie.start(
                settings={
                    "timeout": {"challenge_wait": timedelta(milliseconds=150)},
                    "session": {"recovery": {"human_pause": False}},
                }
            )
            session = await run.new_session(source=None)
            page = await session.new_page()

            stored = await page.goto(storage_url)
            assert stored is not None
            assert stored.status == 200

            before = datetime.now(UTC)
            with pytest.raises(BlockedError) as rate_exc:
                await page.goto(rate_limit_url)
            after = datetime.now(UTC)
            rate_err = rate_exc.value
            assert isinstance(rate_err, PageError)
            assert (
                rate_err.code,
                rate_err.group,
                rate_err.retryable,
                rate_err.url,
            ) == ("blocked", "page", False, rate_limit_url)
            assert rate_err.retry_after is not None
            assert rate_err.retry_after.tzinfo == UTC
            assert (
                before + RETRY_AFTER_LONG - timedelta(seconds=2)
                <= rate_err.retry_after
                <= after + RETRY_AFTER_LONG + timedelta(seconds=2)
            )
            assert rate_err.typed_details is not None
            assert (
                rate_err.typed_details.cause,
                rate_err.typed_details.status,
                rate_err.typed_details.retry_after,
            ) == ("rate_limit", 429, rate_err.retry_after)

            with pytest.raises(BlockedError) as ip_exc:
                await page.goto(ip_block_url)
            ip_err = ip_exc.value
            assert (
                ip_err.code,
                ip_err.group,
                ip_err.retryable,
                ip_err.url,
                ip_err.retry_after,
            ) == ("blocked", "page", False, ip_block_url, None)
            assert ip_err.typed_details is not None
            assert (ip_err.typed_details.cause, ip_err.typed_details.status) == (
                "ip_block",
                403,
            )

            listed = await page.goto(corpus_index_url)
            assert listed is not None
            assert listed.status == 200
            await page.locator('a[href="/corpus/cloudflare-block"]').click()
            try:
                await page.wait_for_function(
                    "() => location.pathname === '/corpus/cloudflare-block'"
                    " && document.readyState === 'complete'"
                )
                with pytest.raises(BlockedError) as next_exc:
                    await page.evaluate("() => document.title")
                next_err = next_exc.value
            except BlockedError as caught:
                next_err = caught
            assert (next_err.code, next_err.group, next_err.retryable) == (
                "blocked",
                "page",
                False,
            )
            assert next_err.url is not None
            assert next_err.url.endswith("/corpus/cloudflare-block")
            assert next_err.typed_details is not None
            assert (next_err.typed_details.cause, next_err.typed_details.status) == (
                "ip_block",
                403,
            )
            after_title = await page.evaluate("() => document.title")
            assert isinstance(after_title, str)

            await page.goto(corpus_index_url)
            await page.locator('a[href="/corpus/incapsula-block"]').click()
            with pytest.raises(BlockedError) as wait_exc:
                await page.wait_for_url(_glob("**/corpus/incapsula-block"))
            wait_err = wait_exc.value
            assert wait_err.url is not None
            assert wait_err.url.endswith("/corpus/incapsula-block")
            assert wait_err.typed_details is not None
            assert (wait_err.typed_details.cause, wait_err.typed_details.status) == (
                "ip_block",
                403,
            )

            with pytest.raises(ChallengeUnsolvedError) as chal_exc:
                await page.goto(interstitial_url)
            chal_err = chal_exc.value
            assert isinstance(chal_err, PageError)
            assert (
                chal_err.code,
                chal_err.group,
                chal_err.retryable,
                chal_err.url,
            ) == ("challenge_unsolved", "page", False, interstitial_url)
            assert chal_err.typed_details is not None
            assert (
                chal_err.typed_details.block_cause,
                chal_err.typed_details.status,
            ) == ("challenge", 403)
            assert chal_err.typed_details.steps is not None
            assert any(
                s.step == ChallengeStep.timed_wait
                and s.outcome == ChallengeStepOutcome.timed_out
                and s.reason == "timeout.challenge_wait"
                for s in chal_err.typed_details.steps
            )

            cookies = await session.cookies(urls=[storage_url])
            assert any(c.name == "mark" and c.value == "py1320" for c in cookies)
            back = await page.goto(storage_url)
            assert back is not None
            assert back.status == 200

            await run.finish()
        finally:
            await collie.close()

        observations = proving_ground.observations()
        requests = cast("list[dict[str, object]]", observations["requests"])
        sent_cookies = [
            req["cookies"]
            for req in requests
            if req["host"] == "scope.test" and req["target"] == "/storage?mark=py1320"
        ]
        assert sent_cookies == [[], [["mark", "py1320"]]]

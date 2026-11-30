"""Locators by what a user sees and guarded actions (ADRs 0085, 0092, 0121).

- Scripted engine (attached and daemon, three ways): composed semantic
  constructors, SecretPlaceholder, immediate queries (`is_visible`,
  `is_hidden`, `count`, `all`), and `target_not_unique` / `target_unsupported`
  / `selector_invalid` errors (`locators-wire-and-errors`).
- Proving ground (attached, three ways): fills and reads `quotes/1` without a
  sleep (oracle verified), verifies `target_not_unique` in Python spelling,
  immediate queries, `target_unsupported` with its three fields, `force`, and
  `selector_invalid` for `text=` and `:has-text()`
  (`locators-dependent-form-and-actionability`).
"""

import re
from collections.abc import Mapping
from datetime import timedelta
from typing import Any, cast

import anyio.to_thread
import pytest
from collie_calls import engine_warnings, exit_code, failure, open_collie
from goodfetch_collie import (
    AsyncCollie,
    AsyncLocator,
    SelectorInvalidError,
    TargetNotUniqueError,
    TargetUnsupportedError,
    secret,
)
from goodfetch_test_support import (
    ClientCaseRecord,
    ProvingGround,
    TestEnv,
    Way,
    judge_task,
    scripted_engine_env,
    start_scripted_daemon,
    three_ways,
)
from goodfetch_test_support import Product as ToolProduct

COVERS_WIRE = pytest.mark.covers(
    "story:11-78",
    "story:11-79",
    "story:11-80",
    "operation:locator.count",
    "operation:locator.is_visible",
    "operation:locator.is_hidden",
    "operation:locator.select_option",
    "operation:locator.drag_to",
    "operation:locator.press_sequentially",
    "error:selector_invalid",
    "error:target_not_unique",
    "error:target_unsupported",
)

COVERS_LIVE = pytest.mark.covers(
    "story:11-78",
    "story:11-79",
    "story:11-80",
    "operation:locator.count",
    "operation:locator.is_visible",
    "operation:locator.is_hidden",
    "operation:locator.select_option",
    "error:selector_invalid",
    "error:target_not_unique",
    "error:target_unsupported",
)


def _wrap(way: Way, locator: AsyncLocator) -> AsyncLocator:
    """Wraps a locator handle so its methods are awaitable across all 3 ways."""
    return way.api(locator, locator)


async def _exercise_scripted_locators(way: Way, collie: AsyncCollie) -> dict[str, Any]:
    run = await collie.start()
    page = await run.new_page()

    composed = (
        page.get_by_role("button", name=re.compile("Search", re.IGNORECASE))
        .and_(page.get_by_text("Search"))
        .filter(visible=True)
        .first
    )
    await _wrap(way, composed).click(force=True)
    await _wrap(way, page.get_by_label("Password")).fill(secret("account_pw"))
    await _wrap(way, page.get_by_placeholder("Code")).press_sequentially(
        secret("account_otp")
    )
    selected = await _wrap(way, page.get_by_label("Author")).select_option("Cleo Marsh")
    drop_target = page.locator("#drop")
    await _wrap(way, page.get_by_test_id("card")).drag_to(drop_target)

    visible = await _wrap(way, page.locator("li.quote")).is_visible()
    hidden = await _wrap(way, page.locator("#gone")).is_hidden()
    total = await _wrap(way, page.locator("li.quote")).count()
    items = await _wrap(way, page.locator("li.quote")).all()
    second_visible = await _wrap(way, items[1]).is_visible()

    not_unique = await failure(_wrap(way, page.locator("select")).is_visible())
    unsupported = await failure(_wrap(way, page.get_by_role("button")).check())
    invalid_selector = await failure(_wrap(way, page.locator("text=Search")).click())

    await page.close()
    await run.finish()
    await collie.close()
    return {
        "selected": selected,
        "visible": visible,
        "hidden": hidden,
        "total": total,
        "items_length": len(items),
        "second_visible": second_visible,
        "not_unique": not_unique,
        "unsupported": unsupported,
        "invalid_selector": invalid_selector,
    }


@COVERS_WIRE
@pytest.mark.client_case(id="locators-wire-and-errors", mode="attached")
@three_ways
async def test_locators_wire_and_errors_attached(
    way: Way,
    test_env: TestEnv,
    product: ToolProduct,
    client_case: ClientCaseRecord,
    caplog: pytest.LogCaptureFixture,
) -> None:
    """Composed locators, SecretPlaceholder, immediate queries, and errors."""
    env = scripted_engine_env(
        test_env, product, "sdk-python/run/locators-wire-and-errors.json"
    )
    collie = await open_collie(way, env)
    res = await _exercise_scripted_locators(way, collie)

    with client_case.check("script played cleanly with zero engine warnings"):
        assert engine_warnings(caplog) == []
    with client_case.check("select_option and immediate queries answered"):
        assert res["selected"] == ["Cleo Marsh"]
        assert (
            res["visible"],
            res["hidden"],
            res["total"],
            res["items_length"],
            res["second_visible"],
        ) == (True, True, 2, 2, True)
    with client_case.check("locator errors carry typed details"):
        assert isinstance(res["not_unique"], TargetNotUniqueError)
        assert res["not_unique"].typed_details is not None
        assert len(res["not_unique"].typed_details.matches) == 2
        assert isinstance(res["unsupported"], TargetUnsupportedError)
        assert res["unsupported"].typed_details is not None
        assert res["unsupported"].typed_details.action == "locator.check"
        assert res["unsupported"].typed_details.found == "<button>Search</button>"
        assert isinstance(res["invalid_selector"], SelectorInvalidError)
        assert res["invalid_selector"].fix is not None
        assert "get_by_text" in res["invalid_selector"].fix


@COVERS_WIRE
@pytest.mark.client_case(id="locators-wire-and-errors", mode="daemon")
@three_ways
async def test_locators_wire_and_errors_daemon(
    way: Way,
    test_env: TestEnv,
    client_case: ClientCaseRecord,
) -> None:
    """Composed locators, SecretPlaceholder, immediate queries, and errors (daemon)."""
    daemon = start_scripted_daemon(
        test_env,
        "sdk-python/run/locators-wire-and-errors-from-a-daemon.json",
        "socket",
    )
    collie = await open_collie(way, test_env.env, engine="daemon")
    res = await _exercise_scripted_locators(way, collie)
    code = await exit_code(daemon.wait)

    with client_case.check("the Daemon played its script through"):
        assert code == 0
    with client_case.check("select_option, queries, and errors matched across Daemon"):
        assert res["selected"] == ["Cleo Marsh"]
        assert res["items_length"] == 2
        assert isinstance(res["not_unique"], TargetNotUniqueError)
        assert isinstance(res["unsupported"], TargetUnsupportedError)
        assert isinstance(res["invalid_selector"], SelectorInvalidError)


class TestLocatorsOnProvingGround:
    """Dependent form quotes/1 and actionability on a real Proving ground page."""

    @pytest.fixture
    def proving_ground_seed(self) -> int:
        """The Proving ground's own seed for these tests."""
        return 1237

    @pytest.fixture
    def with_browser(self) -> bool:
        """The engine opens pages on the Browser cache laid out in the test's home."""
        return True

    @COVERS_LIVE
    @pytest.mark.client_case(
        id="locators-dependent-form-and-actionability", mode="attached"
    )
    @three_ways
    async def test_dependent_form_and_actionability(
        self,
        way: Way,
        env: Mapping[str, str],
        proving_ground: ProvingGround,
        client_case: ClientCaseRecord,
    ) -> None:
        """Fills quotes/1 without sleeps and verifies queries, force, and errors."""
        search_url = await anyio.to_thread.run_sync(
            proving_ground.start_url, "quotes/1"
        )
        collie = await open_collie(way, env)
        run = await collie.start()
        page = await run.new_page()
        await page.goto(search_url)

        # 1. Immediate queries answer at once without waiting.
        select_count = await _wrap(way, page.locator("select")).count()
        select_all = await _wrap(way, page.locator("select")).all()
        absent_visible = await _wrap(way, page.locator("#does-not-exist")).is_visible()
        absent_hidden = await _wrap(way, page.locator("#does-not-exist")).is_hidden()
        absent_count = await _wrap(way, page.locator("#does-not-exist")).count()
        absent_all = await _wrap(way, page.locator("#does-not-exist")).all()

        # 2. Two matches raise target_not_unique listing them in Python spelling.
        ambiguous = await failure(_wrap(way, page.locator("select")).is_visible())

        # 3. Wrong-kind target raises target_unsupported with action, accepts, found.
        wrong_kind = await failure(
            _wrap(way, page.get_by_role("button", name="Search")).check()
        )

        # 4. Forbidden Playwright selector syntax fails selector_invalid.
        text_engine = await failure(_wrap(way, page.locator("text=Search")).click())
        has_text_pseudo = await failure(
            _wrap(way, page.locator('button:has-text("Search")')).click()
        )

        # 5. `force` marks a call unguarded (clicking disabled Tag select works).
        await _wrap(way, page.get_by_label("Tag", exact=True)).click(force=True)

        # 6. Dependent form quotes/1 filled and read without any sleep.
        await _wrap(way, page.get_by_label("Author")).select_option("Cleo Marsh")
        await _wrap(way, page.get_by_label("Tag", exact=True)).select_option(
            "inspirational"
        )
        await _wrap(way, page.get_by_label("Confirm the tag")).fill("inspirational")
        await _wrap(way, page.get_by_role("button", name="Search")).click()

        alert_texts = cast(
            "list[str]",
            await _wrap(way, page.get_by_role("alert")).evaluate_all(
                "(els) => els.map((el) => el.textContent ?? '')"
            ),
        )
        matched = re.search(r"Type (\S+) to confirm the tag\.", alert_texts[0])
        assert matched is not None
        confirm_code = matched.group(1)

        await _wrap(way, page.get_by_label("Confirm the tag")).fill(confirm_code)
        await _wrap(way, page.get_by_role("button", name="Search")).click()

        quote_count = await _wrap(way, page.locator("li.quote")).count()
        quote_locators = await _wrap(way, page.locator("li.quote")).all()
        records = cast(
            "list[dict[str, object]]",
            await _wrap(way, page.locator("li.quote")).evaluate_all(
                """(els) => els.map((el) => ({
                    id: el.getAttribute("data-id") ?? "",
                    text: el.querySelector(".text")?.textContent ?? "",
                    author: el.querySelector(".author")?.textContent ?? "",
                    tag: el.querySelector(".tag")?.textContent ?? "",
                }))"""
            ),
        )

        await page.close()
        await run.finish()

        # 7. Waiting action on 2 matches under a short `timeout.action` raises
        # `target_not_unique` (replacing `deadline_exceeded`), naming
        # `timeout.action` in `limit` with `elapsed > 0`.
        short_run = await collie.start(
            settings={"timeout": {"action": timedelta(milliseconds=400)}}
        )
        short_page = await short_run.new_page()
        await short_page.goto(search_url)
        ambiguous_deadline = await failure(
            _wrap(way, short_page.locator("select")).click()
        )
        await short_page.close()
        await short_run.finish()

        await collie.close()

        answer = await anyio.to_thread.run_sync(
            lambda: judge_task(proving_ground, task="quotes/1", records=records)
        )
        client_case.oracle_answer(answer)

        with client_case.check("oracle verifies quotes/1 dependent form records"):
            assert answer.outcome == "verified"
            assert quote_count >= 1
            assert len(quote_locators) == quote_count
        with client_case.check("immediate queries answered at once"):
            assert (select_count, len(select_all)) == (2, 2)
            assert (
                absent_visible,
                absent_hidden,
                absent_count,
                len(absent_all),
            ) == (False, True, 0, 0)
        with client_case.check("target_not_unique lists matches in Python spelling"):
            assert isinstance(ambiguous, TargetNotUniqueError)
            assert ambiguous.typed_details is not None
            assert len(ambiguous.typed_details.matches) == 2
            assert (
                ambiguous.typed_details.matches[0].locator
                == 'page.locator("select").nth(0)'
            )
            assert (
                ambiguous.typed_details.matches[1].locator
                == 'page.locator("select").nth(1)'
            )

            assert isinstance(ambiguous_deadline, TargetNotUniqueError)
            assert ambiguous_deadline.typed_details is not None
            assert len(ambiguous_deadline.typed_details.matches) == 2
            assert (
                ambiguous_deadline.typed_details.matches[0].locator
                == 'page.locator("select").nth(0)'
            )
            assert (
                ambiguous_deadline.typed_details.matches[1].locator
                == 'page.locator("select").nth(1)'
            )
            assert ambiguous_deadline.limit is not None
            assert ambiguous_deadline.limit.key == "timeout.action"
            assert ambiguous_deadline.limit.value == 400
            assert ambiguous_deadline.typed_details.elapsed > 0
        with client_case.check("target_unsupported carries action, accepts, and found"):
            assert isinstance(wrong_kind, TargetUnsupportedError)
            assert wrong_kind.typed_details is not None
            assert "check" in wrong_kind.typed_details.action
            assert len(wrong_kind.typed_details.accepts) > 0
            assert "button" in wrong_kind.typed_details.found.lower()
        with client_case.check(
            "text= and :has-text() fail selector_invalid naming the method"
        ):
            assert isinstance(text_engine, SelectorInvalidError)
            assert text_engine.fix is not None
            assert "getByText" in text_engine.fix or "get_by_text" in text_engine.fix
            assert isinstance(has_text_pseudo, SelectorInvalidError)
            assert has_text_pseudo.fix is not None
            assert (
                "filter" in has_text_pseudo.fix
                or "hasText" in has_text_pseudo.fix
                or "has_text" in has_text_pseudo.fix
            )

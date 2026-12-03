"""Semantic locators, combinators, `fill(secret(...))`, queries and errors.

ADRs 0085, 0092 and 0121; spec #607, issue 1237.
Scripted engine (attached and daemon, three ways): exercises every semantic
constructor, combinator (`filter`, `and_`, `or_`, `first`, `last`, `nth`),
`fill(secret(...))`, instant `is_visible`/`count`/`all`, and typed
`TargetNotUniqueError`, `TargetUnsupportedError`, and `SelectorInvalidError`
(`locators-constructors-combinators-and-errors`).
"""

from __future__ import annotations

import re

import pytest
from collie_calls import engine_warnings, exit_code, failure, open_collie
from goodfetch_collie import (
    AsyncCollie,
    SelectorInvalidError,
    TargetNotUniqueError,
    TargetUnsupportedError,
    secret,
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

COVERS_ALL = pytest.mark.covers(
    "story:11-78",
    "story:11-79",
    "story:11-80",
    "operation:locator.fill",
    "operation:locator.click",
    "operation:locator.count",
    "operation:locator.is_visible",
    "error:target_not_unique",
    "error:target_unsupported",
    "error:selector_invalid",
)


async def _exercise_locators(
    way: Way, collie: AsyncCollie
) -> tuple[bool, int, int, Exception, Exception, Exception]:
    run = await collie.start()
    page = await run.new_page()

    composed = (
        page.get_by_role(
            "button",
            name=re.compile("save", re.IGNORECASE),
            exact=True,
            disabled=False,
        )
        .filter(
            has_text="Save",
            has_not_text=re.compile("draft", re.IGNORECASE),
            has=page.get_by_test_id("icon"),
            has_not=page.locator(".spinner"),
            visible=True,
        )
        .and_(page.get_by_title("Save changes"))
        .or_(page.get_by_text("Submit", exact=True))
        .first.last.nth(0)
    )
    await way.api(composed, composed).click()

    password = page.get_by_label("Password", exact=True)
    await way.api(password, password).fill(secret("account_password"))

    search = page.get_by_placeholder("Search").or_(page.get_by_alt_text("Logo"))
    visible = await way.api(search, search).is_visible()

    items_locator = page.get_by_test_id("item")
    items_api = way.api(items_locator, items_locator)
    count = await items_api.count()
    items = await items_api.all()
    second = items[1]
    await way.api(second, second).click()

    ambiguous = page.locator("#items li")
    not_unique = await failure(way.api(ambiguous, ambiguous).is_visible())

    div = page.locator("#text-wrap")
    unsupported = await failure(way.api(div, div).fill("hello"))

    bad = page.locator("text=Save")
    invalid = await failure(way.api(bad, bad).click())

    await run.finish()
    return visible, count, len(items), not_unique, unsupported, invalid


@COVERS_ALL
@pytest.mark.client_case(
    id="locators-constructors-combinators-and-errors", mode="attached"
)
@three_ways
async def test_locators_scripted_attached(
    way: Way,
    test_env: TestEnv,
    product: ToolProduct,
    client_case: ClientCaseRecord,
    caplog: pytest.LogCaptureFixture,
) -> None:
    """Constructors, combinators, fill(secret), queries and errors on Attached."""
    env = scripted_engine_env(
        test_env,
        product,
        "sdk-python/page/locators-constructors-combinators-and-errors.json",
    )
    collie = await open_collie(way, env)
    (
        visible,
        count,
        all_len,
        not_unique,
        unsupported,
        invalid,
    ) = await _exercise_locators(way, collie)
    await collie.close()

    with client_case.check("the Attached Scripted engine matched every wire step"):
        assert engine_warnings(caplog) == []
    with client_case.check("instant is_visible, count and all answer without waiting"):
        assert (visible, count, all_len) == (True, 2, 2)
    with client_case.check(
        "target_not_unique surfaces matches in Python spelling with elapsed 0"
    ):
        assert isinstance(not_unique, TargetNotUniqueError), not_unique
        assert not_unique.typed_details is not None
        assert not_unique.typed_details.elapsed == 0
        assert not_unique.limit is None
        assert [(m.element, m.locator) for m in not_unique.typed_details.matches] == [
            ('<li id="first">First</li>', 'page.locator("#items li").nth(0)'),
            ('<li id="second">Second</li>', 'page.locator("#items li").nth(1)'),
        ]
    with client_case.check("target_unsupported surfaces action, accepts and found"):
        assert isinstance(unsupported, TargetUnsupportedError), unsupported
        assert unsupported.typed_details is not None
        assert unsupported.typed_details.action == "locator.fill"
        assert "<input>" in unsupported.typed_details.accepts
        assert unsupported.typed_details.found.startswith("<div")
    with client_case.check("selector_invalid surfaces selector, reason and fix"):
        assert isinstance(invalid, SelectorInvalidError), invalid
        assert invalid.typed_details is not None
        assert invalid.typed_details.selector == "text=Save"
        assert invalid.fix is not None
        assert "getByText" in invalid.fix


@COVERS_ALL
@pytest.mark.client_case(
    id="locators-constructors-combinators-and-errors", mode="daemon"
)
@three_ways
async def test_locators_scripted_daemon(
    way: Way,
    test_env: TestEnv,
    client_case: ClientCaseRecord,
) -> None:
    """Constructors, combinators, fill(secret), queries and errors against Daemon."""
    daemon = start_scripted_daemon(
        test_env,
        "sdk-python/page/locators-constructors-combinators-and-errors-from-a-daemon.json",
        "socket",
    )
    collie = await open_collie(way, test_env.env, engine="daemon")
    (
        visible,
        count,
        all_len,
        not_unique,
        unsupported,
        invalid,
    ) = await _exercise_locators(way, collie)
    await collie.close()
    code = await exit_code(daemon.wait)

    with client_case.check("the Daemon played its script through"):
        assert code == 0
    with client_case.check("instant is_visible, count and all answer without waiting"):
        assert (visible, count, all_len) == (True, 2, 2)
    with client_case.check("target_not_unique surfaces matches and elapsed 0"):
        assert isinstance(not_unique, TargetNotUniqueError), not_unique
        assert not_unique.typed_details is not None
        assert len(not_unique.typed_details.matches) == 2
        assert not_unique.typed_details.elapsed == 0
    with client_case.check("target_unsupported surfaces action, accepts and found"):
        assert isinstance(unsupported, TargetUnsupportedError), unsupported
        assert unsupported.typed_details is not None
        assert unsupported.typed_details.action == "locator.fill"
        assert unsupported.typed_details.found.startswith("<div")
    with client_case.check("selector_invalid surfaces selector and fix"):
        assert isinstance(invalid, SelectorInvalidError), invalid
        assert invalid.typed_details is not None
        assert invalid.typed_details.selector == "text=Save"
        assert invalid.fix is not None
        assert "getByText" in invalid.fix

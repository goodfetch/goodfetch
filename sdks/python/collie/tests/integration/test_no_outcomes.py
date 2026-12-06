"""A call whose promise includes "no" returns its outcome and never raises.

Story 11-29, ADR 0079; issue 3160: `count()` of nothing is `0`, `is_visible()`
on an absent or hidden target is `False`, and `goto()` meeting HTTP 404 returns
the `Response`. Played three ways (asyncio, Trio, and the generated sync
`Collie`) against the Scripted engine. TypeScript's `no-outcomes.test.ts` and
Rust's `errors_and_outcomes/no_outcomes.rs` are its twins.
"""

from __future__ import annotations

from typing import Literal, assert_never

import pytest
from collie_calls import engine_warnings, locator_on, open_collie
from goodfetch_test_support import Product as ToolProduct
from goodfetch_test_support import (
    TestEnv,
    Way,
    scripted_engine_env,
    three_ways,
)

NoOutcomeKind = Literal["count_zero", "is_visible_false", "goto_404"]
NoOutcomeValue = int | bool | tuple[int, str]


@pytest.mark.covers("story:11-29")
@pytest.mark.parametrize(
    ("script", "kind", "expected"),
    [
        ("sdk-python/page/no-outcome-count-zero.json", "count_zero", 0),
        ("sdk-python/page/no-outcome-is-visible-false.json", "is_visible_false", False),
        (
            "sdk-python/page/no-outcome-goto-404.json",
            "goto_404",
            (404, "https://shop.test/missing"),
        ),
    ],
    ids=["count-zero", "is-visible-false", "goto-404"],
)
@three_ways
async def test_call_whose_promise_includes_no_returns_its_outcome(
    way: Way,
    test_env: TestEnv,
    product: ToolProduct,
    caplog: pytest.LogCaptureFixture,
    script: str,
    kind: NoOutcomeKind,
    expected: NoOutcomeValue,
) -> None:
    """`count()` 0, `is_visible()` False, and a 404 `goto()` return outcomes."""
    env = scripted_engine_env(test_env, product, script)
    collie = await open_collie(way, env)
    run = await collie.start()
    page = await run.new_page()

    actual: NoOutcomeValue | None
    if kind == "count_zero":
        actual = await locator_on(way, page, "#missing").count()
    elif kind == "is_visible_false":
        actual = await locator_on(way, page, "#hidden").is_visible()
    elif kind == "goto_404":
        response = await page.goto("https://shop.test/missing")
        actual = None if response is None else (response.status, response.url)
    else:
        assert_never(kind)

    await run.finish()
    await collie.close()

    assert actual == expected
    assert type(actual) is type(expected)
    assert engine_warnings(caplog) == [], f"the Scripted engine played {script} whole"

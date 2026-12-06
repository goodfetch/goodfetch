"""Locator type-level guarantees (ADR 0085), checked by pyright and mypy.

Excluded Playwright shortcuts (`page.click`, `page.fill`, `page.wait_for_timeout`),
instant queries taking no `timeout` (`is_visible`, `is_hidden`, `count`, `all`),
closed ARIA roles from the catalog, and `SecretPlaceholder` refused on raw
keyboard input are each rejected; mypy's `--strict` reports an ignore that no
longer silences an error. TypeScript's `locators.test-d.ts` and Rust's
`tests/ui/locators/` are its twins.
Covers: story:11-78, story:11-79, story:11-80
"""

import re
from typing import assert_type

from goodfetch_collie import (
    AriaRoleName,
    AsyncLocator,
    AsyncPage,
    Locator,
    Page,
    TextMatch,
    secret,
)


async def valid_async_locator_api(page: AsyncPage) -> None:
    """Constructors, combinators, instant queries, and secret inputs type-check."""
    role: AriaRoleName = "button"
    pattern: TextMatch = re.compile(r"save", re.IGNORECASE)
    button = (
        page.get_by_role(role, name=pattern, exact=False, pressed=True)
        .or_(page.get_by_text("Save", exact=True))
        .and_(page.get_by_test_id("save-btn"))
        .filter(has_text=re.compile(r"save"), visible=True)
        .first.last.nth(0)
    )
    assert_type(button, AsyncLocator)
    by_label = page.get_by_label("Email")
    by_placeholder = page.get_by_placeholder(re.compile(r"email"))
    by_alt = page.get_by_alt_text("Logo")
    by_title = page.get_by_title("Tooltip")
    scoped = page.locator("form").get_by_role("textbox")

    await button.click()
    await by_label.fill("plain")
    await by_label.fill(secret("account_email"))
    await by_placeholder.press_sequentially("plain")
    await by_placeholder.press_sequentially(secret("account_password"))
    assert_type(await by_alt.is_visible(), bool)
    assert_type(await by_title.is_hidden(), bool)
    assert_type(await scoped.count(), int)
    assert_type(await scoped.all(), list[AsyncLocator])
    await page.keyboard.type("plain")


def valid_sync_locator_api(page: Page) -> None:
    """Sync constructors, combinators, instant queries, and secret inputs type-check."""
    button = (
        page.get_by_role("button", name="Save")
        .or_(page.get_by_text("Save"))
        .and_(page.get_by_test_id("save-btn"))
        .filter(has_text="Save", visible=True)
        .first.last.nth(0)
    )
    assert_type(button, Locator)
    button.click()
    page.get_by_label("Email").fill(secret("account_email"))
    page.get_by_placeholder("Email").press_sequentially(secret("account_password"))
    assert_type(button.is_visible(), bool)
    assert_type(button.is_hidden(), bool)
    assert_type(button.count(), int)
    assert_type(button.all(), list[Locator])
    page.keyboard.type("plain")


async def excluded_async_calls_fail_typecheck(
    page: AsyncPage, locator: AsyncLocator
) -> None:
    """Excluded shortcuts, query timeouts, bad roles, and keyboard secrets fail."""
    await page.click("#go")  # type: ignore[attr-defined]
    await page.fill("#email", "a@example.com")  # type: ignore[attr-defined]
    await page.wait_for_timeout(100)  # type: ignore[attr-defined]
    page.get_by_role("not-a-role")  # type: ignore[arg-type]

    await locator.is_visible(timeout=1_000)  # type: ignore[call-arg]
    await locator.is_hidden(timeout=1_000)  # type: ignore[call-arg]
    await locator.count(timeout=1_000)  # type: ignore[call-arg]
    await locator.all(timeout=1_000)  # type: ignore[call-arg]

    await page.keyboard.type(secret("password"))  # type: ignore[arg-type]
    await page.keyboard.insert_text(secret("password"))  # type: ignore[arg-type]


def excluded_sync_calls_fail_typecheck(page: Page, locator: Locator) -> None:
    """Sync API enforces the same compile-time exclusions."""
    page.click("#go")  # type: ignore[attr-defined]
    page.fill("#email", "a@example.com")  # type: ignore[attr-defined]
    page.wait_for_timeout(100)  # type: ignore[attr-defined]
    page.get_by_role("not-a-role")  # type: ignore[arg-type]

    locator.is_visible(timeout=1_000)  # type: ignore[call-arg]
    locator.is_hidden(timeout=1_000)  # type: ignore[call-arg]
    locator.count(timeout=1_000)  # type: ignore[call-arg]
    locator.all(timeout=1_000)  # type: ignore[call-arg]

    page.keyboard.type(secret("password"))  # type: ignore[arg-type]
    page.keyboard.insert_text(secret("password"))  # type: ignore[arg-type]

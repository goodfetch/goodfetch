"""Locators, non-waiting queries, SecretPlaceholder, and excluded Playwright calls.

Checked by both `pyright` and `mypy --strict`: mypy reports any unused
`type: ignore`, proving every negative line fails the type checker
(ADRs 0085 and 0092, issue #1237). TypeScript's `locators.test-d.ts` is its twin.
"""

import re
from datetime import timedelta

from goodfetch_collie import (
    AriaRole,
    AriaRoleName,
    AsyncLocator,
    AsyncPage,
    Locator,
    Page,
    Permission,
    SelectOption,
    secret,
)


async def valid_locator_calls(page: AsyncPage, sync_page: Page) -> None:
    """Semantic constructors, composition, queries, closed lists, and secret()."""
    role_literal: AriaRoleName = "button"
    role_enum: AriaRole = AriaRole.button
    permission: Permission = "geolocation"
    del permission

    base = page.locator("article", has_text=re.compile("quote", re.IGNORECASE))
    btn = (
        page.get_by_role(role_literal, name="Search", exact=True, disabled=False)
        .and_(page.get_by_text("Search", exact=False))
        .or_(page.get_by_label("Author"))
        .filter(has=page.locator("span"), has_not_text="skip", visible=True)
    )
    narrowed: AsyncLocator = (
        base.locator(".row")
        .get_by_role(role_enum)
        .get_by_placeholder("Confirm")
        .get_by_alt_text("Logo")
        .get_by_title("Details")
        .get_by_test_id("quote-card")
        .first.last.nth(0)
    )

    visible: bool = await narrowed.is_visible()
    hidden: bool = await narrowed.is_hidden()
    total: int = await narrowed.count()
    items: list[AsyncLocator] = await narrowed.all()
    del visible, hidden, total, items

    await btn.click(force=True)
    await btn.fill("hello")
    await btn.fill(secret("account_pw"))
    await btn.press_sequentially("typed")
    await btn.press_sequentially(secret("account_otp"))
    await btn.select_option("inspirational")
    await btn.select_option(label="Cleo Marsh")
    await btn.select_option(index=0)
    await btn.select_option([SelectOption(value="a"), "b"])
    await btn.drag_to(narrowed, force=True)
    await btn.set_checked(True)
    await btn.set_checked(False, force=True)

    sync_loc: Locator = sync_page.get_by_role("button", name="Search").first.last.nth(0)
    sync_loc.set_checked(True)
    _sync_items: list[Locator] = sync_loc.all()
    del _sync_items


async def excluded_playwright_calls_fail_typecheck(
    page: AsyncPage,
    locator: AsyncLocator,
    sync_page: Page,
    sync_locator: Locator,
) -> None:
    """Excluded Playwright calls fail pyright and mypy (ADR 0085)."""
    await page.click("#submit")  # type: ignore[attr-defined]
    await page.fill("#name", "Goodfetch")  # type: ignore[attr-defined]
    await page.dblclick("#item")  # type: ignore[attr-defined]
    await page.hover("#item")  # type: ignore[attr-defined]
    await page.check("#box")  # type: ignore[attr-defined]
    await page.uncheck("#box")  # type: ignore[attr-defined]
    await page.select_option("#author", "Cleo Marsh")  # type: ignore[attr-defined]
    await page.press("#name", "Enter")  # type: ignore[attr-defined]
    await page.focus("#name")  # type: ignore[attr-defined]
    await page.query_selector("#name")  # type: ignore[attr-defined]
    await page.query_selector_all("#name")  # type: ignore[attr-defined]
    await page.eval_on_selector("#name", "el => el.id")  # type: ignore[attr-defined]
    await page.wait_for_selector("#name")  # type: ignore[attr-defined]
    await page.drag_and_drop("#a", "#b")  # type: ignore[attr-defined]
    await page.wait_for_navigation()  # type: ignore[attr-defined]
    page.set_default_timeout(1000)  # type: ignore[attr-defined]
    await page.bring_to_front()  # type: ignore[attr-defined]
    await locator.type("hello")  # type: ignore[attr-defined]
    locator.page()  # type: ignore[attr-defined]
    await locator.highlight()  # type: ignore[attr-defined]
    locator.describe("my button")  # type: ignore[attr-defined]

    sync_page.click("#submit")  # type: ignore[attr-defined]
    sync_page.fill("#name", "Goodfetch")  # type: ignore[attr-defined]
    sync_locator.type("hello")  # type: ignore[attr-defined]


async def queries_take_no_timeout(locator: AsyncLocator, sync_locator: Locator) -> None:
    """Non-waiting queries take no timeout (ADR 0085)."""
    await locator.is_visible(timeout=timedelta(seconds=1))  # type: ignore[call-arg]
    await locator.is_hidden(timeout=timedelta(seconds=1))  # type: ignore[call-arg]
    await locator.count(timeout=timedelta(seconds=1))  # type: ignore[call-arg]
    await locator.all(timeout=timedelta(seconds=1))  # type: ignore[call-arg]
    sync_locator.count(timeout=timedelta(seconds=1))  # type: ignore[call-arg]
    sync_locator.all(timeout=timedelta(seconds=1))  # type: ignore[call-arg]


async def closed_lists_and_secret_placement(page: AsyncPage) -> None:
    """Closed value lists reject unknown names; keyboard.type rejects secret()."""
    page.get_by_role("not-a-role")  # type: ignore[arg-type]
    bad_permission: Permission = "not-a-permission"  # type: ignore[assignment]
    del bad_permission
    await page.keyboard.type(secret("account_pw"))  # type: ignore[arg-type]

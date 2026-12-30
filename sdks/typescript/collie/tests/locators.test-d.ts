// Locator type-level guarantees (ADR 0085): excluded Playwright shortcuts,
// instant queries taking no `timeout`, closed ARIA roles from the catalog, and
// `SecretPlaceholder` allowed on `fill`/`pressSequentially` but refused by raw
// keyboard input. `tsc` checks this file; Python's `locator_types.py` and
// Rust's `tests/ui/locators/` are its twins.
// Covers: story:11-78, story:11-79, story:11-80
import { type AriaRole, type Locator, type Page, type TextMatch, secret } from "@goodfetch/collie";

export async function validLocatorApi(page: Page): Promise<void> {
  const role: AriaRole = "button";
  const match: TextMatch = /save/i;
  const button: Locator = page
    .getByRole(role, { name: match, exact: false, pressed: true })
    .or(page.getByText("Save", { exact: true }))
    .and(page.getByTestId("save-btn"))
    .filter({ hasText: /save/i, visible: true })
    .first()
    .last()
    .nth(0);
  const byLabel = page.getByLabel("Email");
  const byPlaceholder = page.getByPlaceholder(/email/i);
  const byAlt = page.getByAltText("Logo");
  const byTitle = page.getByTitle("Tooltip");
  const scoped = page.locator("form").getByRole("textbox");

  await button.click();
  await byLabel.fill("plain");
  await byLabel.fill(secret("account_email"));
  await byPlaceholder.pressSequentially("plain");
  await byPlaceholder.pressSequentially(secret("account_password"));
  await byAlt.isVisible();
  await byTitle.isHidden();
  const n: number = await scoped.count();
  const items: Locator[] = await scoped.all();
  await page.keyboard.type("plain");
  void n;
  void items;
}

export async function excludedPlaywrightCallsFailTypecheck(
  page: Page,
  locator: Locator,
): Promise<void> {
  // @ts-expect-error no `page.click(selector)` shortcut (ADR 0085, S2)
  await page.click("#go");
  // @ts-expect-error no `page.fill(selector, value)` shortcut (ADR 0085, S2)
  await page.fill("#email", "a@example.com");
  // @ts-expect-error `page.waitForTimeout` is a `never` tombstone (ADR 0080)
  // oxlint-disable-next-line no-restricted-properties, typescript/no-deprecated -- compile-fail proof that `page.waitForTimeout(ms)` fails typecheck (ADRs 0080 and 0085).
  await page.waitForTimeout(100);
  // @ts-expect-error ARIA roles come from the catalog's closed value list
  page.getByRole("not-a-role");

  // @ts-expect-error `isVisible()` answers at once and takes no `timeout`
  await locator.isVisible({ timeout: 1_000 });
  // @ts-expect-error `isHidden()` answers at once and takes no `timeout`
  await locator.isHidden({ timeout: 1_000 });
  // @ts-expect-error `count()` answers at once and takes no `timeout`
  await locator.count({ timeout: 1_000 });
  // @ts-expect-error `all()` answers at once and takes no `timeout`
  await locator.all({ timeout: 1_000 });

  // @ts-expect-error raw `keyboard.type` refuses `SecretPlaceholder`
  await page.keyboard.type(secret("password"));
  // @ts-expect-error raw `keyboard.insertText` refuses `SecretPlaceholder`
  await page.keyboard.insertText(secret("password"));
}

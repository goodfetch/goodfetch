// Locators, non-waiting queries, SecretPlaceholder, closed value lists, and
// excluded Playwright calls (ADR 0085, ADR 0092, issue #1237): `tsc` fails on
// any wrong call or unused `@ts-expect-error`, as the package's typecheck runs
// it.
import {
  SecretPlaceholder,
  secret,
  type AriaRole,
  type Locator,
  type Page,
  type Permission,
} from "@goodfetch/collie";

// Positive checks: semantic constructors, composition, actions, closed lists,
// and SecretPlaceholder in Secret-taking positions.
export async function validLocatorCalls(page: Page): Promise<void> {
  const role: AriaRole = "button";
  const permission: Permission = "geolocation";
  void permission;

  const base = page.locator("article", { hasText: /quote/i });
  const btn = page
    .getByRole(role, { name: "Search", exact: true, disabled: false })
    .and(page.getByText("Search", { exact: false }))
    .or(page.getByLabel("Author"))
    .filter({ has: page.locator("span"), hasNotText: "skip", visible: true });

  const narrowed: Locator = base
    .locator(".row")
    .getByPlaceholder("Confirm")
    .getByAltText("Logo")
    .getByTitle("Details")
    .getByTestId("quote-card")
    .first()
    .last()
    .nth(0);

  const visible: boolean = await narrowed.isVisible();
  const hidden: boolean = await narrowed.isHidden();
  const total: number = await narrowed.count();
  const items: Locator[] = await narrowed.all();
  void [visible, hidden, total, items];

  await btn.click({ force: true });
  await btn.fill("hello");
  await btn.fill(secret("account_pw"));
  await btn.pressSequentially("typed");
  await btn.pressSequentially(secret("account_otp"));
  await btn.selectOption("inspirational");
  await btn.selectOption({ label: "Cleo Marsh" });
  await btn.selectOption([{ index: 0 }, "inspirational"]);
  await btn.dragTo(narrowed, { force: true });
  await btn.setChecked(true);
  await btn.setChecked(false, { force: true });
}

// Negative checks: excluded Playwright methods fail the type checker (one
// obvious way per task; ADR 0085).
export async function excludedPlaywrightCallsFailTypecheck(
  page: Page,
  locator: Locator,
): Promise<void> {
  // @ts-expect-error `page.click(selector)` is excluded; use `page.locator(selector).click()`
  await page.click("#submit");
  // @ts-expect-error `page.fill(selector, value)` is excluded; use `page.locator(selector).fill(value)`
  await page.fill("#name", "Goodfetch");
  // @ts-expect-error `page.dblclick(selector)` is excluded
  await page.dblclick("#item");
  // @ts-expect-error `page.hover(selector)` is excluded
  await page.hover("#item");
  // @ts-expect-error `page.check(selector)` is excluded
  await page.check("#box");
  // @ts-expect-error `page.uncheck(selector)` is excluded
  await page.uncheck("#box");
  // @ts-expect-error `page.selectOption(selector, ...)` is excluded
  await page.selectOption("#author", "Cleo Marsh");
  // @ts-expect-error `page.press(selector, key)` is excluded
  await page.press("#name", "Enter");
  // @ts-expect-error `page.focus(selector)` is excluded
  await page.focus("#name");
  // @ts-expect-error `page.$(selector)` ElementHandle API is excluded
  await page.$("#name");
  // @ts-expect-error `page.$$(selector)` ElementHandle API is excluded
  await page.$$("#name");
  // @ts-expect-error `page.$eval` is excluded
  await page.$eval("#name", () => 1);
  // @ts-expect-error `page.$$eval` is excluded
  await page.$$eval("#name", () => 1);
  // @ts-expect-error `page.waitForSelector` is excluded
  await page.waitForSelector("#name");
  // @ts-expect-error `page.dragAndDrop` is excluded; use `locator.dragTo(target)`
  await page.dragAndDrop("#a", "#b");
  // @ts-expect-error `page.waitForNavigation` is excluded
  await page.waitForNavigation();
  // @ts-expect-error `page.setDefaultTimeout` is excluded; use settings or per-call timeout
  page.setDefaultTimeout(1_000);
  // @ts-expect-error `page.bringToFront` is excluded
  await page.bringToFront();
  // @ts-expect-error `locator.type` is excluded; use `locator.pressSequentially`
  await locator.type("hello");
  // @ts-expect-error `locator.page` is excluded
  locator.page();
  // @ts-expect-error `locator.highlight` is excluded
  await locator.highlight();
  // @ts-expect-error `locator.describe` is excluded
  locator.describe("my button");
}

// Negative checks: non-waiting queries take no timeout (ADR 0085).
export async function queriesTakeNoTimeout(locator: Locator): Promise<void> {
  // @ts-expect-error `isVisible` answers immediately and takes no timeout
  await locator.isVisible({ timeout: 1_000 });
  // @ts-expect-error `isHidden` answers immediately and takes no timeout
  await locator.isHidden({ timeout: 1_000 });
  // @ts-expect-error `count` answers immediately and takes no timeout
  await locator.count({ timeout: 1_000 });
  // @ts-expect-error `all` answers immediately and takes no timeout
  await locator.all({ timeout: 1_000 });
}

// Negative checks: closed value lists and SecretPlaceholder placement.
export async function closedListsAndSecretPlacement(page: Page): Promise<void> {
  // @ts-expect-error not a WAI-ARIA role in the catalog's closed value list
  page.getByRole("not-a-role");
  // @ts-expect-error not a browser permission in the catalog's closed value list
  const badPermission: Permission = "not-a-permission";
  void badPermission;
  // @ts-expect-error `page.keyboard.type` has no element target and rejects SecretPlaceholder (ADR 0092)
  await page.keyboard.type(secret("account_pw"));
  // @ts-expect-error `SecretPlaceholder` is constructed only via `secret()`, never directly
  const direct = new SecretPlaceholder("account_pw");
  void direct;
  // @ts-expect-error `setChecked` takes a positional boolean, not an options bag
  await page.locator("#box").setChecked({ checked: true });
}

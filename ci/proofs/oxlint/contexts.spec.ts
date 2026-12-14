// Uses each property oxlint must refuse in a test file (ADR 0068): every
// browser and context comes from @goodfetch/test-support/playwright, no test
// sleeps, none redefines a property, and none writes a cookie or storage
// state its page did not set. ci/proofs/run.sh expects one
// `eslint(no-restricted-properties)` error per refused use, and none for
// `context.newPage()`, `Collie.connect()`, `Foxhound.connect()`, or
// `session.addCookies()`, which stay allowed.
import { chromium, expect, firefox, request, test, webkit } from "@playwright/test";

const Collie = { connect: async (): Promise<void> => {} };
const Foxhound = { connect: async (): Promise<void> => {} };
const session = { addCookies: async (): Promise<void> => {} };

test("uses every refused property", async ({ browser, context, page }) => {
  await browser.newContext({ bypassCSP: true });
  await request.newContext();
  await browser.newPage();
  await chromium.launchPersistentContext("", {});
  await chromium.launch();
  await chromium.connect("ws://127.0.0.1:1");
  await chromium.connectOverCDP("http://127.0.0.1:1");
  await firefox.launch();
  await webkit.connect("ws://127.0.0.1:1");
  await page.waitForTimeout(1_000);
  Object.defineProperty(navigator, "onLine", { value: false });
  Object.defineProperties(navigator, { onLine: { value: false } });
  Reflect.defineProperty(document, "hidden", { value: true });
  await context.addCookies([{ name: "session", value: "forged", url: "http://127.0.0.1" }]);
  await context.setStorageState({ cookies: [], origins: [] });
  await page.evaluate(() => {
    document.cookie = "session=forged";
  });
  await context.newPage();
  await Collie.connect();
  await Foxhound.connect();
  await session.addCookies();
  expect(page).toBeDefined();
});

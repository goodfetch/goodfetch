// Verifies that running axe accessibility audits with `trace: "off"`
// (Spec #4301 / #4310) still reports complete violation diagnostics: page URL,
// rule ID, impact, help URL, and target selectors.
import { expect, test as base } from "@playwright/test";
import { expectAccessible } from "@goodfetch/test-support/playwright";
import { cspPagesFixture, type CspPages } from "./csp-pages.ts";

const test = base.extend<object, { cspPages: CspPages }>({ cspPages: cspPagesFixture });

test.use({ trace: "off" });

test("expectAccessible reports full violation diagnostics with trace off", async ({
  page,
  cspPages,
}) => {
  const url = cspPages.url("inaccessible");
  await page.goto(url);

  let caught: unknown;
  try {
    await expectAccessible(page);
  } catch (error) {
    caught = error;
  }

  expect(caught).toMatchObject({ code: "axe_violations" });
  const message = caught instanceof Error ? caught.message : String(caught);
  expect(message).toContain(url);
  expect(message).toMatch(/- [a-z0-9-]+ \((?:minor|moderate|serious|critical)\): /);
  expect(message).toContain("https://dequeuniversity.com/");
  expect(message).toMatch(/^\s+\[".+"\]$/m);
});

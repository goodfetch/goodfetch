// Type-level check proving real Playwright `Page` and `Browser` types are
// accepted directly by `run.borrow()` without `@goodfetch/collie` depending on
// Playwright (G7; ADRs 0056, 0078, 0089, 0114).
import type { Page, Run, Session } from "@goodfetch/collie";
import type { Browser as PlaywrightBrowser, Page as PlaywrightPage } from "playwright";
import { expectTypeOf } from "vitest";

export function verifyRealPlaywrightTypes(
  run: Run,
  pwPage: PlaywrightPage,
  pwBrowser: PlaywrightBrowser,
): void {
  expectTypeOf(run.borrow(pwPage)).toEqualTypeOf<Promise<Page>>();
  expectTypeOf(run.borrow(pwBrowser)).toEqualTypeOf<Promise<Session>>();
}

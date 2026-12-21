// Shared single-pass docs-site sitemap traversal helpers (Spec #4301 / #4310).
// Visits each sitemap page once, verifying HTTP 200, React hydration, and the
// footer accessibility-statement link while the served `failOnErrors` fixture
// fails on any console, page, CSP, or request error.
import { expect } from "@goodfetch/test-support/playwright";
import { resolveDocsPageConcurrency } from "@goodfetch/test-support/runner-grants";
import type { BrowserContext, Page } from "@playwright/test";

export const PAGE_CONCURRENCY: number = resolveDocsPageConcurrency(process.env);

/** Minimal URL resolver for a served docs site or fixture site. */
export interface SiteUrls {
  at(path: string): string;
}

/** Visits every path in `paths` across a bounded pool of pages in `context`. */
export async function visitAll(
  context: BrowserContext,
  paths: readonly string[],
  check: (page: Page, path: string) => Promise<void>,
  concurrency: number = PAGE_CONCURRENCY,
): Promise<void> {
  let cursor = 0;
  const worker = async (): Promise<void> => {
    const tab = await context.newPage();
    try {
      while (cursor < paths.length) {
        const path = paths[cursor++];
        if (path !== undefined) {
          await check(tab, path);
        }
      }
    } finally {
      await tab.close();
    }
  };
  await Promise.all(
    Array.from({ length: Math.min(concurrency, Math.max(1, paths.length)) }, () => worker()),
  );
}

const HYDRATION_TIMEOUT_MS = 30_000;

/** Opens `path` under `site`, and waits until React has hydrated it. */
export async function openHydratedPage(page: Page, site: SiteUrls, path: string): Promise<void> {
  const response = await page.goto(site.at(path));
  expect(response?.status(), `${path} answers`).toBe(200);
  await expect(page.locator("html")).toHaveAttribute("data-has-hydrated", "true", {
    timeout: HYDRATION_TIMEOUT_MS,
  });
}

/** Asserts that `page`'s footer links to the accessibility statement. */
export async function assertAccessibilityFooterLink(page: Page): Promise<void> {
  await expect(
    page.getByRole("contentinfo").getByRole("link", { name: "Accessibility statement" }),
  ).toHaveAttribute("href", "/docs/accessibility", { timeout: HYDRATION_TIMEOUT_MS });
}

/**
 * Deterministically partitions `paths` into `shardCount` disjoint shards and
 * returns shard `shardIndex` (`0 <= shardIndex < shardCount`).
 */
export function shardSitemapPages(
  paths: readonly string[],
  shardIndex: number,
  shardCount: number,
): string[] {
  if (!Number.isInteger(shardCount) || shardCount < 1) {
    throw new RangeError(`shardCount must be a positive integer, got ${shardCount}`);
  }
  if (!Number.isInteger(shardIndex) || shardIndex < 0 || shardIndex >= shardCount) {
    throw new RangeError(`shardIndex must be in 0..${shardCount - 1}, got ${shardIndex}`);
  }
  return paths.filter((_, index) => index % shardCount === shardIndex);
}

/**
 * Traverses every sitemap path in a single pass, verifying HTTP 200, React
 * hydration, and the footer accessibility-statement link on the same loaded
 * page.
 */
export async function sweepSitemapPages(
  context: BrowserContext,
  site: SiteUrls,
  paths: readonly string[],
  concurrency: number = PAGE_CONCURRENCY,
): Promise<void> {
  await visitAll(
    context,
    paths,
    async (tab, path) => {
      await openHydratedPage(tab, site, path);
      await assertAccessibilityFooterLink(tab);
    },
    concurrency,
  );
}

// The built docs site's 32 accessibility shards (16 shards × 2 themes;
// ADR 0073, TESTING.md Docs site, Spec #4301 / #4310).
// Kept in a dedicated spec file so top-level `test.use({ trace: "off" })`
// disables Playwright trace recording specifically for the 32 axe shards
// (saving ~94 s and ~2.9 GiB RAM on 12 cores) while every other Playwright
// spec retains `trace: "retain-on-failure"`. Axe violations already report
// full URL, rule ID, impact, help URL, and target selectors.
import { readFileSync } from "node:fs";
import { expect, expectAccessible, test } from "@goodfetch/test-support/playwright";
import { resolveDocsAxeConcurrency } from "@goodfetch/test-support/runner-grants";
import { nextPages, serveSite, sitemapPages, type Site } from "./site.ts";
import { openHydratedPage, visitAll } from "./sitemap-sweep.ts";

test.use({ trace: "off" });

// Local/T2/T3 incremental docs-axe gates (`xtask/src/gate/docs_axe.rs`) expect
// 16 shards (`shard k/16`). Release suite runs uncached across Chromium,
// Firefox, and WebKit including 4-vCPU ARM64 runners, where 32 shards keeps
// every shard within the 5-minute per-test budget.
const AXE_SHARDS = process.env["GOODFETCH_TEST_SUITE"] === "release" ? 32 : 16;
const AXE_PAGE_CONCURRENCY = resolveDocsAxeConcurrency(process.env);
const AXE_PASS_MARKER = "goodfetch-docs-axe-pass";
const THEME_TIMEOUT_MS = 30_000;

/**
 * Returns the incremental target page list from `GOODFETCH_DOCS_AXE_PAGES_FILE`
 * (`N4`, #4341), or `null` when a full uncached sweep over every `next` page
 * is required (local runs, `GOODFETCH_GATE_FULL=1`, `T3`, or Release suite).
 */
function resolveAxeTargetPages(): readonly string[] | null {
  if (
    process.env["GOODFETCH_TEST_SUITE"] === "release" ||
    process.env["GOODFETCH_GATE_FULL"] === "1" ||
    Boolean(process.env["GOODFETCH_T3_MODE"])
  ) {
    return null;
  }
  const pagesFile = process.env["GOODFETCH_DOCS_AXE_PAGES_FILE"];
  if (!pagesFile) {
    return null;
  }
  const parsed: unknown = JSON.parse(readFileSync(pagesFile, "utf8"));
  if (!Array.isArray(parsed) || !parsed.every((item): item is string => typeof item === "string")) {
    throw new Error(`${pagesFile} must be a JSON array of sitemap page path strings`);
  }
  return parsed;
}

function canonicalPageId(path: string): string {
  return `/${path.replace(/^\/+/, "")}`;
}

const incrementalAxePages = resolveAxeTargetPages();
const activeAxeShards =
  incrementalAxePages === null ? AXE_SHARDS : Math.min(AXE_SHARDS, incrementalAxePages.length);

let site: Site;

test.beforeAll(async () => {
  site = await serveSite();
});

test.afterAll(async () => {
  await site.close();
});

for (const colorScheme of ["light", "dark"] as const) {
  test.describe(`in the ${colorScheme} theme`, () => {
    test.use({ colorScheme });

    for (let shard = 0; shard < activeAxeShards; shard++) {
      test(
        `every page of next passes axe (shard ${shard + 1}/${AXE_SHARDS})`,
        { annotation: { type: "covers", description: "story:1-116" } },
        async ({ context }) => {
          const allNext = nextPages(sitemapPages());
          let pages: readonly string[];
          if (incrementalAxePages === null) {
            pages = allNext.filter((_, index) => index % AXE_SHARDS === shard);
          } else {
            const knownNext = new Set(allNext);
            pages = incrementalAxePages.filter((_, index) => index % activeAxeShards === shard);
            for (const path of pages) {
              expect(knownNext.has(path), `${path} exists in built next sitemap`).toBe(true);
            }
          }
          await visitAll(
            context,
            pages,
            async (tab, path) => {
              await openHydratedPage(tab, site, path);
              await expect(tab.locator("html")).toHaveAttribute("data-theme", colorScheme, {
                timeout: THEME_TIMEOUT_MS,
              });
              await expectAccessible(tab);
              process.stdout.write(
                `${AXE_PASS_MARKER}\t${colorScheme}\t${canonicalPageId(path)}\n`,
              );
            },
            AXE_PAGE_CONCURRENCY,
          );
        },
      );
    }
  });
}

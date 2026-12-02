// The built docs site's 32 accessibility shards (16 shards × 2 themes;
// ADR 0073, TESTING.md Docs site, Spec #4301 / #4310).
// Kept in a dedicated spec file so top-level `test.use({ trace: "off" })`
// disables Playwright trace recording specifically for the 32 axe shards
// (saving ~94 s and ~2.9 GiB RAM on 12 cores) while every other Playwright
// spec retains `trace: "retain-on-failure"`. Axe violations already report
// full URL, rule ID, impact, help URL, and target selectors.
import { expect, expectAccessible, test } from "@goodfetch/test-support/playwright";
import { resolveDocsAxeConcurrency } from "@goodfetch/test-support/runner-grants";
import { nextPages, serveSite, sitemapPages, type Site } from "./site.ts";
import { openHydratedPage, visitAll } from "./sitemap-sweep.ts";

test.use({ trace: "off" });

const AXE_SHARDS = 16;
const AXE_PAGE_CONCURRENCY = resolveDocsAxeConcurrency(process.env);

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

    for (let shard = 0; shard < AXE_SHARDS; shard++) {
      test(
        `every page of next passes axe (shard ${shard + 1}/${AXE_SHARDS})`,
        { annotation: { type: "covers", description: "story:1-116" } },
        async ({ context }) => {
          const pages = nextPages(sitemapPages()).filter(
            (_, index) => index % AXE_SHARDS === shard,
          );
          await visitAll(
            context,
            pages,
            async (tab, path) => {
              await openHydratedPage(tab, site, path);
              await expect(tab.locator("html")).toHaveAttribute("data-theme", colorScheme);
              await expectAccessible(tab);
            },
            AXE_PAGE_CONCURRENCY,
          );
        },
      );
    }
  });
}

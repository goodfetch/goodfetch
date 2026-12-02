// The built docs site in a browser (ADRs 0068, 0073 and 0097; TESTING.md,
// Docs site): every page of every kept version loads, `next`'s pages pass
// axe in both themes, every footer links the accessibility statement, and
// the header's switcher, the version switcher, the copy buttons and the
// section-scoped search work.
import { readFileSync } from "node:fs";
import { expect, expectAccessible, test } from "@goodfetch/test-support/playwright";
import type { BrowserContext, Locator, Page } from "@playwright/test";
import { keptVersions, nextPages, serveSite, sitemapPages, type Site } from "./site.ts";

const PAGE_CONCURRENCY = 4;
const AXE_SHARDS = 16;
const AXE_PAGE_CONCURRENCY = 2;
const AXE_PASS_MARKER = "goodfetch-docs-axe-pass";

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

/** Visits every path in `paths` across a bounded pool of pages in `context`. */
async function visitAll(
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

let site: Site;

test.beforeAll(async () => {
  site = await serveSite();
});

test.afterAll(async () => {
  await site.close();
});

/** Opens `path` under the base URL, and waits until React has hydrated it. */
async function open(page: Page, path: string): Promise<void> {
  const response = await page.goto(site.at(path));
  expect(response?.status(), `${path} answers`).toBe(200);
  await expect(page.locator("html")).toHaveAttribute("data-has-hydrated", "true");
}

test(
  "every page of every kept version loads with no console, hydration or request error",
  { annotation: { type: "covers", description: "story:1-48" } },
  async ({ context }) => {
    const pages = sitemapPages();
    expect(pages).toContain("collie/install");
    await visitAll(context, pages, (tab, path) => open(tab, path));
  },
);

const activeAxeShards =
  incrementalAxePages === null ? AXE_SHARDS : Math.min(AXE_SHARDS, incrementalAxePages.length);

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
              await open(tab, path);
              await expect(tab.locator("html")).toHaveAttribute("data-theme", colorScheme);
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

test(
  "the accessibility statement is served and every page's footer links it",
  { annotation: { type: "covers", description: "story:1-116" } },
  async ({ context, page }) => {
    await open(page, "accessibility");
    await expect(page.getByRole("heading", { level: 1 })).toHaveText("Accessibility statement");
    await visitAll(context, sitemapPages(), async (tab, path) => {
      await open(tab, path);
      await expect(
        tab.getByRole("contentinfo").getByRole("link", { name: "Accessibility statement" }),
      ).toHaveAttribute("href", "/docs/accessibility");
    });
  },
);

test.describe(
  "the header's switcher between the Products",
  { annotation: { type: "covers", description: "story:1-119" } },
  () => {
    test("keeps the page when the other section has it", async ({ page }) => {
      await open(page, "collie/runs");

      await page
        .getByRole("navigation", { name: "Product" })
        .getByRole("link", { name: "Foxhound" })
        .click();

      await expect(page).toHaveURL(site.at("foxhound/runs"));
      await expect(page.getByRole("heading", { level: 1 })).toHaveText("Runs");
    });

    test("leads to the other section's home when it lacks the page", async ({ page }) => {
      await open(page, "collie/install");

      await page
        .getByRole("navigation", { name: "Product" })
        .getByRole("link", { name: "Foxhound" })
        .click();

      await expect(page).toHaveURL(site.at("foxhound"));
    });
  },
);

test(
  "the version switcher offers every kept version at the page being read",
  { annotation: { type: "covers", description: "story:1-39" } },
  async ({ page }) => {
    await open(page, "collie/install");

    const navigation = page.getByRole("navigation", { name: "Main" });
    for (const label of keptVersions()) {
      await expect(
        navigation.getByRole("link", { name: label, exact: true, includeHidden: true }).last(),
      ).toHaveAttribute("href", /\/collie\/install$/);
    }
  },
);

test.describe("a code block's copy button", () => {
  // Chromium asks the page for the clipboard permission, which Firefox and
  // WebKit grant a click without being asked.
  test.use({
    permissions: async ({ browserName }, use) => {
      await use(browserName === "chromium" ? ["clipboard-read", "clipboard-write"] : []);
    },
  });

  test("copies its code", async ({ page }) => {
    await open(page, "collie/install");

    await page.getByRole("button", { name: "Copy code to clipboard" }).first().click();

    await expect(page.getByRole("button", { name: "Copied" })).toBeVisible();
  });
});

test(
  "language tabs on generated reference pages switch surfaces",
  { annotation: { type: "covers", description: "story:1-42" } },
  async ({ page }) => {
    await open(page, "collie/reference/operations/run-start");

    const tablist = page.getByRole("tablist").first();
    await expect(tablist.getByRole("tab", { name: "TypeScript" })).toHaveAttribute(
      "aria-selected",
      "true",
    );
    await expect(page.getByRole("tabpanel")).toContainText("Promise<");

    await tablist.getByRole("tab", { name: "Python" }).click();
    await expect(tablist.getByRole("tab", { name: "Python" })).toHaveAttribute(
      "aria-selected",
      "true",
    );
    await expect(page.getByRole("tabpanel")).toContainText("async def ");

    await tablist.getByRole("tab", { name: "Rust" }).click();
    await expect(tablist.getByRole("tab", { name: "Rust" })).toHaveAttribute(
      "aria-selected",
      "true",
    );
    await expect(page.getByRole("tabpanel")).toContainText("pub fn ");

    await tablist.getByRole("tab", { name: "CLI" }).click();
    await expect(tablist.getByRole("tab", { name: "CLI" })).toHaveAttribute(
      "aria-selected",
      "true",
    );
    await expect(page.getByRole("tabpanel")).toContainText("goodfetch-collie run start");

    await tablist.getByRole("tab", { name: "MCP" }).click();
    await expect(tablist.getByRole("tab", { name: "MCP" })).toHaveAttribute(
      "aria-selected",
      "true",
    );
    await expect(page.getByRole("tabpanel")).toContainText("tool: run_start");
  },
);

test(
  "generated reference pages show Added in and Deprecated in badges",
  { annotation: { type: "covers", description: "story:1-41" } },
  async ({ page }) => {
    await open(page, "collie/reference/operations/sample-echo");

    await expect(page.locator("article")).toContainText("Added in:");
    await expect(page.locator("article")).toContainText("Deprecated in 0.1");
  },
);

/** Opens `path` and types `query` in the header's search box. */
async function search(page: Page, path: string, query: string): Promise<Locator> {
  await open(page, path);
  const box = page.getByRole("navigation", { name: "Main" }).getByLabel("Search", { exact: true });
  await box.click();
  await box.pressSequentially(query);
  return box;
}

test.describe("search", { annotation: { type: "covers", description: "story:1-119" } }, () => {
  test("from a section finds its pages, not the other section's", async ({ page }) => {
    // Both sections mention "Checkpoint": starting from `collie/install`,
    // pressing Enter must navigate away from `collie/install` to another Collie page.
    const box = await search(page, "collie/install", "Checkpoint");
    await expect(page.getByRole("option").first()).toBeVisible();
    await expect(page.getByRole("link", { name: /^See all results within/ })).toHaveAttribute(
      "href",
      /[?&]ctx=collie(&|$)/,
    );

    await box.press("Enter");

    await expect(page).not.toHaveURL(/\/docs\/collie\/install(\?|#|$)/);
    await expect(page).toHaveURL(/\/docs\/collie\//);
  });

  test("from a section also finds the root pages", async ({ page }) => {
    const box = await search(page, "collie/install", "Choose a Product");
    await expect(page.getByRole("option").first()).toBeVisible();

    await box.press("Enter");

    await expect(page).toHaveURL(/\/docs\/(\?|#|$)/);
  });

  test("from the root finds no section's page", async ({ page }) => {
    await search(page, "", "Checkpoint");

    await expect(page.getByRole("option")).toHaveText(["No results"]);
  });
});

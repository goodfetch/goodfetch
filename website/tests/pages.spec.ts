// The built docs site in a browser (ADRs 0068, 0073 and 0097; TESTING.md,
// Docs site): every page of every kept version loads and links the
// accessibility statement in its footer, and the header's switcher, the
// version switcher, the copy buttons and the section-scoped search work.
// Accessibility (axe) shards live in `pages-axe.spec.ts`.
import { expect, expectAccessible, test } from "@goodfetch/test-support/playwright";
import type { Locator, Page } from "@playwright/test";
import { keptVersions, serveSite, sitemapPages, type Site } from "./site.ts";
import { openHydratedPage, shardSitemapPages, sweepSitemapPages } from "./sitemap-sweep.ts";

const PAGE_SHARDS = 8;

let site: Site;

test.beforeAll(async () => {
  site = await serveSite();
});

test.afterAll(async () => {
  await site.close();
});

/** Opens `path` under the base URL, and waits until React has hydrated it. */
async function open(page: Page, path: string): Promise<void> {
  await openHydratedPage(page, site, path);
}

for (let shard = 0; shard < PAGE_SHARDS; shard++) {
  test(
    `every page of every kept version loads cleanly and links the accessibility statement (shard ${shard + 1}/${PAGE_SHARDS})`,
    {
      annotation: [
        { type: "covers", description: "story:1-48" },
        { type: "covers", description: "story:1-116" },
      ],
    },
    async ({ context, page }) => {
      if (shard === 0) {
        await open(page, "accessibility");
        await expect(page.getByRole("heading", { level: 1 })).toHaveText("Accessibility statement");
      }
      const pages = sitemapPages();
      expect(pages).toContain("collie/install");
      await sweepSitemapPages(context, site, shardSitemapPages(pages, shard, PAGE_SHARDS));
    },
  );
}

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
      const previousHeading = (await page.getByRole("heading", { level: 1 }).textContent()) ?? "";
      expect(previousHeading).not.toBe("");

      await page
        .getByRole("navigation", { name: "Product" })
        .getByRole("link", { name: "Foxhound" })
        .click();

      await expect(page).toHaveURL(site.at("foxhound"));
      await expect(page.getByRole("heading", { level: 1 })).not.toHaveText(previousHeading);
    });
  },
);

test(
  "the route-transition progress bar has no invalid ARIA role and passes axe while mounted",
  { annotation: { type: "covers", description: "story:1-116" } },
  async ({ page }) => {
    await open(page, "collie/install");
    const previousHeading = (await page.getByRole("heading", { level: 1 }).textContent()) ?? "";
    expect(previousHeading).not.toBe("");

    const chunks = Promise.withResolvers<void>();
    await page.route("**/assets/js/*.js", async (route) => {
      await chunks.promise;
      await route.continue();
    });

    try {
      await page
        .getByRole("navigation", { name: "Product" })
        .getByRole("link", { name: "Foxhound" })
        .click();

      const bar = page.locator("#nprogress .bar");
      await expect(bar).toBeVisible();
      await expect(bar).not.toHaveAttribute("role");
      await expect(bar).toHaveAttribute("aria-hidden", "true");
      await expect(page.locator("#nprogress .spinner")).toHaveCount(0);
      await expectAccessible(page);
    } finally {
      chunks.resolve();
      await page.unrouteAll({ behavior: "wait" });
    }

    await expect(page).toHaveURL(site.at("foxhound"));
    await expect(page.getByRole("heading", { level: 1 })).not.toHaveText(previousHeading);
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
    const previousHeading = (await page.getByRole("heading", { level: 1 }).textContent()) ?? "";
    expect(previousHeading).not.toBe("");
    await expect(page.getByRole("option").first()).toBeVisible();
    await expect(page.getByRole("link", { name: /^See all results within/ })).toHaveAttribute(
      "href",
      /[?&]ctx=collie(&|$)/,
    );

    await box.press("Enter");

    await expect(page).not.toHaveURL(/\/docs\/collie\/install(\?|#|$)/);
    await expect(page).toHaveURL(/\/docs\/collie\//);
    await expect(page.getByRole("heading", { level: 1 })).not.toHaveText(previousHeading);
  });

  test("from a section also finds the root pages", async ({ page }) => {
    const box = await search(page, "collie/install", "Choose a Product");
    const previousHeading = (await page.getByRole("heading", { level: 1 }).textContent()) ?? "";
    expect(previousHeading).not.toBe("");
    await expect(page.getByRole("option").first()).toBeVisible();

    await box.press("Enter");

    await expect(page).toHaveURL(/\/docs\/(\?|#|$)/);
    await expect(page.getByRole("heading", { level: 1 })).not.toHaveText(previousHeading);
  });

  test("from the root finds no section's page", async ({ page }) => {
    await search(page, "", "Checkpoint");

    await expect(page.getByRole("option")).toHaveText(["No results"]);
  });
});

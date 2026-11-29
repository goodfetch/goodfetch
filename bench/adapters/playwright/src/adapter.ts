// Playwright competitor adapter (spec #152, #182).
// Launches headless Chromium via the workspace catalog Playwright (1.64.1)
// against the Proving ground loopback with `--host-resolver-rules`.
import { chromium, type Browser } from "playwright";
import {
  serveCompetitorAdapter,
  type AdapterRunResult,
  type AdapterTask,
  type PreparedContext,
} from "../../../src/adapter-runtime.ts";
import { provingGroundHostResolverArg } from "../../../src/browser-launch.ts";

let browser: Browser | undefined;

async function ensureBrowser(ctx: PreparedContext): Promise<Browser> {
  if (browser !== undefined) {
    return browser;
  }
  browser = await chromium.launch({
    headless: true,
    args: [
      "--no-sandbox",
      "--use-mock-keychain",
      "--password-store=basic",
      "--no-first-run",
      provingGroundHostResolverArg(ctx.provingGroundAddress),
    ],
  });
  return browser;
}

async function crawlPortal(activeBrowser: Browser, startUrl: string): Promise<readonly unknown[]> {
  const context = await activeBrowser.newContext();
  const page = await context.newPage();
  const all: unknown[] = [];
  const seen = new Set<string>();
  try {
    let current: string | null = startUrl;
    while (current !== null && !seen.has(current)) {
      seen.add(current);
      await page.goto(current, { waitUntil: "domcontentloaded" });
      await page.waitForSelector("article[data-id]", { timeout: 10_000 });
      const loadMore = page.locator("button.more");
      if ((await loadMore.count()) > 0) {
        for (let step = 0; step < 20; step += 1) {
          if (await loadMore.isHidden()) {
            break;
          }
          const beforeCount = await page.locator("article[data-id]").count();
          await loadMore.click();
          await page.waitForFunction(
            `document.querySelectorAll("article[data-id]").length > ${beforeCount} || Boolean(document.querySelector("button.more")?.hidden)`,
            undefined,
            { timeout: 10_000 },
          );
        }
      }
      const items = await page.evaluate(
        `Array.from(document.querySelectorAll("article[data-id]"), (el) => ({
          id: el.getAttribute("data-id") ?? "",
          price: el.getAttribute("data-price") ?? "",
        }))`,
      );
      if (Array.isArray(items)) {
        all.push(...items);
      }
      const nextHref = await page.evaluate(
        `(() => { const link = document.querySelector("a.next, a[rel=next]"); return link ? link.href : null; })()`,
      );
      current = typeof nextHref === "string" ? nextHref : null;
    }
    return all;
  } finally {
    await context.close();
  }
}

async function submitCatalogOrder(activeBrowser: Browser, startUrl: string): Promise<readonly []> {
  const context = await activeBrowser.newContext();
  const page = await context.newPage();
  try {
    await page.goto(startUrl, { waitUntil: "domcontentloaded" });
    await Promise.all([
      page.waitForURL("**/orders", { waitUntil: "domcontentloaded" }),
      page.locator('button[type="submit"]').click(),
    ]);
    const heading = await page.locator("h1").textContent();
    if (heading?.trim() !== "Order placed") {
      throw new Error(`unexpected order confirmation heading: ${String(heading)}`);
    }
    return [];
  } finally {
    await context.close();
  }
}

async function extractPage(activeBrowser: Browser, startUrl: string): Promise<readonly unknown[]> {
  const context = await activeBrowser.newContext();
  const page = await context.newPage();
  try {
    await page.goto(startUrl, { waitUntil: "domcontentloaded" });
    const extracted = await page.evaluate(
      `(() => {
        const rows = document.querySelectorAll("tr.product");
        if (rows.length > 0) {
          return Array.from(rows, (row) => {
            const priceText = row.querySelector("td.price")?.textContent ?? "";
            const match = /([0-9]+\\.[0-9]{2})/.exec(priceText);
            return {
              id: row.getAttribute("data-id") ?? "",
              name: row.querySelector("td.name")?.textContent?.trim() ?? "",
              price: match?.[1] ?? "",
            };
          });
        }
        const article = document.querySelector("article.product");
        return [
          {
            id: article?.getAttribute("data-id") ?? "",
            name: document.querySelector("h1.name")?.textContent?.trim() ?? "",
            price: document.querySelector("span.price")?.getAttribute("data-price") ?? "",
          },
        ];
      })()`,
    );
    return Array.isArray(extracted) ? extracted : [];
  } finally {
    await context.close();
  }
}

async function runTask(task: AdapterTask, ctx: PreparedContext): Promise<AdapterRunResult> {
  const activeBrowser = await ensureBrowser(ctx);
  if (task.kind === "crawl" && task.id.startsWith("portal/")) {
    return { status: "success", records: await crawlPortal(activeBrowser, task.start_url) };
  }
  if (task.kind === "submit" && task.id.startsWith("catalog/")) {
    return { status: "success", records: await submitCatalogOrder(activeBrowser, task.start_url) };
  }
  if (
    task.kind === "extract" &&
    (task.id.startsWith("catalog/") || task.id.startsWith("extraction/"))
  ) {
    return { status: "success", records: await extractPage(activeBrowser, task.start_url) };
  }
  return {
    status: "unsupported",
    reason: `playwright does not handle task ${task.id} (${task.kind})`,
  };
}

serveCompetitorAdapter({
  capabilities: ["crawl", "submit", "extract"],
  maxConcurrency: 4,
  async prepare(ctx) {
    await ensureBrowser(ctx);
  },
  run: runTask,
  async close() {
    if (browser !== undefined) {
      await browser.close();
      browser = undefined;
    }
  },
});

// Stagehand v4 competitor adapter (spec #152, #182).
// Wraps xtask/compare-collie-arms's pinned @browserbasehq/stagehand@4.4.0
// connected over CDP to headless Chromium. Fails explicitly when the pinned
// package is absent (no HTTP fallback).
import { existsSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import {
  serveCompetitorAdapter,
  type AdapterRunResult,
  type AdapterTask,
  type PreparedContext,
} from "../../../src/adapter-runtime.ts";
import { launchCdpBrowser, type CdpBrowser } from "../../../src/browser-launch.ts";

interface StagehandPage {
  goto(url: string): Promise<unknown>;
  locator(selector: string): { click(options?: { readonly timeout?: number }): Promise<void> };
  evaluate(expression: string): Promise<unknown>;
  close(): Promise<void>;
}

interface StagehandBrowser {
  readonly context: { newPage(): Promise<StagehandPage> };
  disconnect(): Promise<void>;
}

interface StagehandModule {
  readonly localBrowser: {
    connect(options: { readonly cdpUrl: string }): Promise<StagehandBrowser>;
  };
  readonly Stagehand: {
    create(options: {
      readonly browser: StagehandBrowser;
      readonly logging?: { readonly level: string };
    }): Promise<unknown>;
  };
}

const here = dirname(fileURLToPath(import.meta.url));
const repoRoot = resolve(here, "../../../..");
const defaultStagehandEntry = resolve(
  repoRoot,
  "xtask/compare-collie-arms/node_modules/@browserbasehq/stagehand/dist/index.mjs",
);

function isStagehandModule(value: unknown): value is StagehandModule {
  return (
    typeof value === "object" &&
    value !== null &&
    "localBrowser" in value &&
    typeof value.localBrowser === "object" &&
    value.localBrowser !== null &&
    "Stagehand" in value &&
    typeof value.Stagehand === "function"
  );
}

async function loadStagehand(): Promise<StagehandModule> {
  const override = process.env["GOODFETCH_BENCH_STAGEHAND_MODULE"];
  const entry = override !== undefined && override.length > 0 ? override : defaultStagehandEntry;
  if (!existsSync(entry)) {
    throw new Error(
      `Stagehand module not found at ${entry}; run 'pnpm install --dir xtask/compare-collie-arms --frozen-lockfile'`,
    );
  }
  const mod: unknown = await import(pathToFileURL(entry).href);
  if (!isStagehandModule(mod)) {
    throw new Error(`invalid Stagehand module exports at ${entry}`);
  }
  return mod;
}

let cdpBrowser: CdpBrowser | undefined;
let stagehandBrowser: StagehandBrowser | undefined;

async function waitForEval(
  page: StagehandPage,
  expression: string,
  timeoutMs: number,
): Promise<unknown> {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    const result = await page.evaluate(expression);
    if (result !== null && result !== undefined && result !== false) {
      return result;
    }
    await new Promise((done) => setTimeout(done, 40));
  }
  throw new Error(`Stagehand timed out waiting for page condition after ${timeoutMs}ms`);
}

async function crawlPortal(
  activeBrowser: StagehandBrowser,
  startUrl: string,
): Promise<readonly unknown[]> {
  const page = await activeBrowser.context.newPage();
  const all: unknown[] = [];
  const seen = new Set<string>();
  try {
    let current: string | null = startUrl;
    while (current !== null && !seen.has(current)) {
      seen.add(current);
      await page.goto(current);
      await waitForEval(page, `document.querySelectorAll("article[data-id]").length > 0`, 10_000);
      for (let step = 0; step < 20; step += 1) {
        const hasVisibleMore = await page.evaluate(
          `(() => { const b = document.querySelector("button.more"); return Boolean(b && !b.hidden); })()`,
        );
        if (hasVisibleMore !== true) {
          break;
        }
        const beforeCount = Number(
          await page.evaluate(`document.querySelectorAll("article[data-id]").length`),
        );
        await page.locator("button.more").click({ timeout: 10_000 });
        await waitForEval(
          page,
          `document.querySelectorAll("article[data-id]").length > ${beforeCount} || Boolean(document.querySelector("button.more")?.hidden)`,
          10_000,
        );
      }
      const batch = await page.evaluate(
        `(() => {
          const els = document.querySelectorAll("article[data-id]");
          const next = document.querySelector("a.next, a[rel=next]");
          return {
            items: Array.from(els, (el) => ({
              id: el.getAttribute("data-id") ?? "",
              price: el.getAttribute("data-price") ?? "",
            })),
            next: next ? next.href : null,
          };
        })()`,
      );
      if (
        typeof batch !== "object" ||
        batch === null ||
        !("items" in batch) ||
        !Array.isArray(batch.items)
      ) {
        throw new Error("Stagehand portal evaluate returned unexpected payload");
      }
      all.push(...batch.items);
      current = "next" in batch && typeof batch.next === "string" ? batch.next : null;
    }
    return all;
  } finally {
    await page.close();
  }
}

async function submitCatalogOrder(
  activeBrowser: StagehandBrowser,
  startUrl: string,
): Promise<readonly []> {
  const page = await activeBrowser.context.newPage();
  try {
    await page.goto(startUrl);
    await page.locator('button[type="submit"]').click({ timeout: 10_000 });
    await waitForEval(
      page,
      `document.querySelector("h1")?.textContent?.trim() === "Order placed"`,
      10_000,
    );
    return [];
  } finally {
    await page.close();
  }
}

async function extractCatalogProduct(
  activeBrowser: StagehandBrowser,
  startUrl: string,
): Promise<readonly unknown[]> {
  const page = await activeBrowser.context.newPage();
  try {
    await page.goto(startUrl);
    const record = await page.evaluate(`(() => {
      const article = document.querySelector("article.product");
      return {
        id: article?.getAttribute("data-id") ?? "",
        name: document.querySelector("h1.name")?.textContent?.trim() ?? "",
        price: document.querySelector("span.price")?.getAttribute("data-price") ?? "",
      };
    })()`);
    return [record];
  } finally {
    await page.close();
  }
}

async function runTask(task: AdapterTask, _ctx: PreparedContext): Promise<AdapterRunResult> {
  if (stagehandBrowser === undefined) {
    throw new Error("stagehand not prepared");
  }
  if (task.kind === "crawl" && task.id.startsWith("portal/")) {
    return { status: "success", records: await crawlPortal(stagehandBrowser, task.start_url) };
  }
  if (task.kind === "submit" && task.id.startsWith("catalog/")) {
    return {
      status: "success",
      records: await submitCatalogOrder(stagehandBrowser, task.start_url),
    };
  }
  if (task.kind === "extract" && task.id.startsWith("catalog/")) {
    return {
      status: "success",
      records: await extractCatalogProduct(stagehandBrowser, task.start_url),
    };
  }
  return {
    status: "unsupported",
    reason: `stagehand does not handle task ${task.id} (${task.kind})`,
  };
}

serveCompetitorAdapter({
  capabilities: ["crawl", "submit", "extract"],
  maxConcurrency: 1,
  async prepare(ctx) {
    const mod = await loadStagehand();
    cdpBrowser = await launchCdpBrowser(ctx.provingGroundAddress, [
      "--enable-unsafe-extension-debugging",
      "--remote-allow-origins=*",
    ]);
    stagehandBrowser = await mod.localBrowser.connect({ cdpUrl: cdpBrowser.wsUrl });
    await mod.Stagehand.create({ browser: stagehandBrowser, logging: { level: "error" } });
  },
  run: runTask,
  async close() {
    if (stagehandBrowser !== undefined) {
      await stagehandBrowser.disconnect().catch(() => undefined);
      stagehandBrowser = undefined;
    }
    if (cdpBrowser !== undefined) {
      await cdpBrowser.close().catch(() => undefined);
      cdpBrowser = undefined;
    }
  },
});

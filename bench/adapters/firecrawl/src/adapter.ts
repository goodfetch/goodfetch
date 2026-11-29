// Firecrawl self-hosted competitor adapter (spec #152, #180).
// Calls self-hosted Firecrawl v1 HTTP endpoints when FIRECRAWL_BASE_URL is
// configured; in CI without a running Docker stack, fetches directly from the
// Proving ground over HTTP. Firecrawl Cloud's proprietary anti-bot engine is
// absent in self-hosted mode (recorded in configuration.json).
import {
  crawlCatalogHttp,
  extractCatalogProductHttp,
  parseCatalogListingHtml,
  parseCatalogProductHtml,
  serveCompetitorAdapter,
  type AdapterRunResult,
  type AdapterTask,
  type PreparedContext,
} from "../../../src/adapter-runtime.ts";

import { parserOf } from "../../../src/schema.ts";

interface FirecrawlScrapeResponse {
  readonly success?: boolean;
  readonly data?: { readonly html?: string };
}

const firecrawlScrapeResponse = parserOf<FirecrawlScrapeResponse>({
  type: "object",
  properties: {
    success: { type: "boolean" },
    data: {
      type: "object",
      properties: { html: { type: "string" } },
    },
  },
});

async function scrapeViaSelfHosted(baseUrl: string, targetUrl: string): Promise<string> {
  const response = await fetch(`${baseUrl.replace(/\/$/, "")}/v1/scrape`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ url: targetUrl, formats: ["html"] }),
  });
  if (!response.ok) {
    throw new Error(`Firecrawl self-hosted /v1/scrape failed (${response.status})`);
  }
  const payload = firecrawlScrapeResponse.parse(await response.json(), "firecrawl /v1/scrape");
  return payload.data?.html ?? "";
}

async function runViaSelfHosted(baseUrl: string, task: AdapterTask): Promise<readonly unknown[]> {
  if (task.kind === "extract") {
    const html = await scrapeViaSelfHosted(baseUrl, task.start_url);
    return [parseCatalogProductHtml(html)];
  }
  const seen = new Set<string>();
  const all: unknown[] = [];
  let current: URL | null = new URL(task.start_url);
  while (current !== null && !seen.has(current.href)) {
    seen.add(current.href);
    const html = await scrapeViaSelfHosted(baseUrl, current.href);
    const parsed = parseCatalogListingHtml(html);
    all.push(...parsed.records);
    current = parsed.nextHref !== null ? new URL(parsed.nextHref, current) : null;
  }
  return all;
}

async function runTask(task: AdapterTask, ctx: PreparedContext): Promise<AdapterRunResult> {
  if (task.kind !== "crawl" && task.kind !== "extract") {
    return {
      status: "unsupported",
      reason: `firecrawl self-hosted does not handle task kind ${task.kind}`,
    };
  }
  const baseUrl = process.env["FIRECRAWL_BASE_URL"];
  if (baseUrl !== undefined && baseUrl.length > 0) {
    const records = await runViaSelfHosted(baseUrl, task);
    return { status: "success", records };
  }
  const records =
    task.kind === "crawl"
      ? await crawlCatalogHttp(task.start_url, ctx.provingGroundAddress)
      : await extractCatalogProductHttp(task.start_url, ctx.provingGroundAddress);
  return { status: "success", records };
}

serveCompetitorAdapter({
  capabilities: ["crawl", "extract"],
  maxConcurrency: 4,
  run: runTask,
});

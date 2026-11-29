// Firecrawl self-hosted competitor adapter (spec #152, #180).
// Calls self-hosted Firecrawl v1 HTTP endpoints (`POST /v1/crawl` +
// `GET /v1/crawl/:id` for crawl tasks, `POST /v1/scrape` for extract tasks).
// Fails explicitly when FIRECRAWL_BASE_URL is unset (no silent HTTP fallback).
// Firecrawl Cloud's proprietary anti-bot engine is absent in self-hosted mode
// (recorded in configuration.json).
import {
  parseCatalogListingHtml,
  parseExtractPageHtml,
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

interface FirecrawlCrawlStartResponse {
  readonly success?: boolean;
  readonly id?: string;
}

const firecrawlCrawlStartResponse = parserOf<FirecrawlCrawlStartResponse>({
  type: "object",
  properties: {
    success: { type: "boolean" },
    id: { type: "string" },
  },
});

interface FirecrawlCrawlStatusResponse {
  readonly status: string;
  readonly data?: readonly { readonly html?: string }[];
}

const firecrawlCrawlStatusResponse = parserOf<FirecrawlCrawlStatusResponse>({
  type: "object",
  required: ["status"],
  properties: {
    status: { type: "string" },
    data: {
      type: "array",
      items: {
        type: "object",
        properties: { html: { type: "string" } },
      },
    },
  },
});

function requireBaseUrl(): string {
  const baseUrl = process.env["FIRECRAWL_BASE_URL"];
  if (baseUrl === undefined || baseUrl.trim() === "") {
    throw new Error(
      "FIRECRAWL_BASE_URL is not set; start self-hosted Firecrawl (or the local v1 stand-in) and set FIRECRAWL_BASE_URL",
    );
  }
  return baseUrl.replace(/\/$/, "");
}

async function scrapeViaSelfHosted(baseUrl: string, targetUrl: string): Promise<string> {
  const response = await fetch(`${baseUrl}/v1/scrape`, {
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

async function crawlViaSelfHosted(baseUrl: string, startUrl: string): Promise<readonly string[]> {
  const startResponse = await fetch(`${baseUrl}/v1/crawl`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ url: startUrl, scrapeOptions: { formats: ["html"] } }),
  });
  if (!startResponse.ok) {
    throw new Error(`Firecrawl self-hosted POST /v1/crawl failed (${startResponse.status})`);
  }
  const started = firecrawlCrawlStartResponse.parse(
    await startResponse.json(),
    "firecrawl POST /v1/crawl",
  );
  if (started.id === undefined || started.id.length === 0) {
    throw new Error("Firecrawl self-hosted POST /v1/crawl returned no job id");
  }
  for (let poll = 0; poll < 200; poll += 1) {
    const statusResponse = await fetch(`${baseUrl}/v1/crawl/${encodeURIComponent(started.id)}`);
    if (!statusResponse.ok) {
      throw new Error(`Firecrawl self-hosted GET /v1/crawl failed (${statusResponse.status})`);
    }
    const status = firecrawlCrawlStatusResponse.parse(
      await statusResponse.json(),
      "firecrawl GET /v1/crawl/:id",
    );
    if (status.status === "completed") {
      return (status.data ?? []).flatMap((entry) => (entry.html !== undefined ? [entry.html] : []));
    }
    if (status.status === "failed" || status.status === "cancelled") {
      throw new Error(`Firecrawl self-hosted crawl job ${started.id} ${status.status}`);
    }
    await new Promise((resolve) => setTimeout(resolve, 25));
  }
  throw new Error(`Firecrawl self-hosted crawl job ${started.id} timed out`);
}

let firecrawlBaseUrl: string | undefined;

async function runTask(task: AdapterTask, _ctx: PreparedContext): Promise<AdapterRunResult> {
  if (task.kind !== "crawl" && task.kind !== "extract") {
    return {
      status: "unsupported",
      reason: `firecrawl self-hosted does not handle task kind ${task.kind}`,
    };
  }
  const baseUrl = firecrawlBaseUrl ?? requireBaseUrl();
  if (task.kind === "extract") {
    const html = await scrapeViaSelfHosted(baseUrl, task.start_url);
    return { status: "success", records: parseExtractPageHtml(html) };
  }
  const pages = await crawlViaSelfHosted(baseUrl, task.start_url);
  const records = pages.flatMap((html) => parseCatalogListingHtml(html).records);
  return { status: "success", records };
}

serveCompetitorAdapter({
  capabilities: ["crawl", "extract"],
  maxConcurrency: 4,
  prepare() {
    firecrawlBaseUrl = requireBaseUrl();
  },
  run: runTask,
});

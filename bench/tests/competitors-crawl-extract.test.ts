// Integration test (spec #152, issue 180): runs the Crawl & Extraction
// competitor adapters (Crawlee JS wrapping xtask/compare-crawlee, Crawlee
// Python, Scrapy wrapping xtask/compare-scrapy, Scrapling, Firecrawl
// self-hosted) against a seeded Proving ground and verifies their published
// configurations, oracle-judged attempts, and explicit refusals when missing.
import { readFile } from "node:fs/promises";
import { createServer, type IncomingMessage, type ServerResponse } from "node:http";
import { fileURLToPath } from "node:url";
import { test } from "@goodfetch/test-support";
import { describe, expect } from "vitest";
import { AdapterClient } from "../src/adapter.ts";
import { fetchProvingGroundPage, parseCatalogListingHtml } from "../src/adapter-runtime.ts";
import { loadCampaign } from "../src/campaign.ts";
import { parserOf } from "../src/schema.ts";
import { bench, written } from "./bench.ts";

interface PublishedConfig {
  readonly tool: string;
  readonly version: string;
  readonly compare_side?: string;
  readonly cloud_only_anti_bot_engine?: string;
  readonly defaults: {
    readonly filter_list_blocking: boolean;
    readonly consent_prompt_handling: boolean;
  };
}

const publishedConfig = parserOf<PublishedConfig>({
  type: "object",
  required: ["tool", "version", "defaults"],
  properties: {
    tool: { type: "string" },
    version: { type: "string" },
    compare_side: { type: "string" },
    cloud_only_anti_bot_engine: { type: "string" },
    defaults: {
      type: "object",
      required: ["filter_list_blocking", "consent_prompt_handling"],
      properties: {
        filter_list_blocking: { type: "boolean" },
        consent_prompt_handling: { type: "boolean" },
      },
    },
  },
});

const urlPayload = parserOf<{ readonly url: string }>({
  type: "object",
  required: ["url"],
  properties: { url: { type: "string" } },
});

async function readConfig(name: string): Promise<PublishedConfig> {
  const path = fileURLToPath(new URL(`../adapters/${name}/configuration.json`, import.meta.url));
  return publishedConfig.parse(JSON.parse(await readFile(path, "utf8")), path);
}

async function readBody(req: IncomingMessage): Promise<string> {
  let raw = "";
  req.setEncoding("utf8");
  for await (const chunk of req) {
    raw += String(chunk);
  }
  return raw;
}

function sendJson(res: ServerResponse, status: number, payload: unknown): void {
  res.writeHead(status, { "content-type": "application/json" });
  res.end(JSON.stringify(payload));
}

/** Local HTTP stand-in implementing self-hosted Firecrawl v1 `/v1/crawl` and `/v1/scrape`. */
async function startFirecrawlStandIn(provingGroundAddress: string): Promise<{
  readonly baseUrl: string;
  readonly counts: { scrape: number; crawl: number };
  close(): Promise<void>;
}> {
  const jobs = new Map<string, readonly { readonly html: string }[]>();
  const counts = { scrape: 0, crawl: 0 };
  let nextId = 1;

  const server = createServer((req, res) => {
    void (async () => {
      const path = req.url ?? "/";
      if (req.method === "POST" && path === "/v1/scrape") {
        counts.scrape += 1;
        const { url } = urlPayload.parse(JSON.parse(await readBody(req)), "/v1/scrape");
        const { body } = await fetchProvingGroundPage(new URL(url), provingGroundAddress);
        sendJson(res, 200, { success: true, data: { html: body } });
        return;
      }
      if (req.method === "POST" && path === "/v1/crawl") {
        counts.crawl += 1;
        const { url } = urlPayload.parse(JSON.parse(await readBody(req)), "/v1/crawl");
        const pages: { readonly html: string }[] = [];
        const seen = new Set<string>();
        let current: URL | null = new URL(url);
        while (current !== null && !seen.has(current.href)) {
          seen.add(current.href);
          const { body } = await fetchProvingGroundPage(current, provingGroundAddress);
          pages.push({ html: body });
          const { nextHref } = parseCatalogListingHtml(body);
          current = nextHref !== null ? new URL(nextHref, current) : null;
        }
        const id = `job-${nextId}`;
        nextId += 1;
        jobs.set(id, pages);
        sendJson(res, 200, { success: true, id });
        return;
      }
      if (req.method === "GET" && path.startsWith("/v1/crawl/")) {
        const id = decodeURIComponent(path.slice("/v1/crawl/".length));
        const data = jobs.get(id);
        if (data === undefined) {
          sendJson(res, 404, { error: "unknown job" });
          return;
        }
        sendJson(res, 200, { status: "completed", data });
        return;
      }
      sendJson(res, 404, { error: `unknown route ${req.method} ${path}` });
    })().catch((error: unknown) => {
      sendJson(res, 500, { error: error instanceof Error ? error.message : String(error) });
    });
  });

  await new Promise<void>((resolve) => {
    server.listen(0, "127.0.0.1", resolve);
  });
  const addr = server.address();
  if (addr === null || typeof addr === "string") {
    throw new Error("firecrawl stand-in server did not bind a TCP port");
  }
  return {
    baseUrl: `http://127.0.0.1:${addr.port}`,
    counts,
    close: () =>
      new Promise<void>((resolve, reject) => {
        server.close((err) => (err ? reject(err) : resolve()));
      }),
  };
}

describe(
  "Crawl and Extraction competitor adapters",
  { tags: ["story:2-23", "story:2-27", "story:2-76"] },
  () => {
    test.override("provingGroundSeed", 152);

    test("publishes pinned configurations with ad/tracker and consent defaults and runs all 5 adapters verified by the oracle", async ({
      provingGround,
    }) => {
      const crawleeJs = await readConfig("crawlee-js");
      const crawleePy = await readConfig("crawlee-py");
      const scrapy = await readConfig("scrapy");
      const scrapling = await readConfig("scrapling");
      const firecrawl = await readConfig("firecrawl");

      for (const config of [crawleeJs, crawleePy, scrapy, scrapling, firecrawl]) {
        expect(config.version.length).toBeGreaterThan(0);
        expect(config.defaults).toEqual({
          filter_list_blocking: false,
          consent_prompt_handling: false,
        });
      }
      expect(crawleeJs.compare_side).toBe("xtask/compare-crawlee");
      expect(scrapy.compare_side).toBe("xtask/compare-scrapy");
      expect(firecrawl.cloud_only_anti_bot_engine).toBe("absent");

      const loaded = await loadCampaign(
        fileURLToPath(new URL("campaigns/competitors-crawl-extract.json", import.meta.url)),
      );
      expect(loaded.campaign.adapters.map((a) => a.id)).toEqual([
        "crawlee-js",
        "crawlee-py",
        "scrapy",
        "scrapling",
        "firecrawl",
      ]);

      const standIn = await startFirecrawlStandIn(provingGround.address);
      try {
        const ran = await bench("competitors-crawl-extract.json", provingGround.address, {
          FIRECRAWL_BASE_URL: standIn.baseUrl,
        });
        expect(ran.stderr).toBe("");
        expect(ran.code).toBe(0);

        const { record, attempts } = await written(ran.out);
        expect(record.status).toBe("complete");

        for (const adapterId of ["crawlee-js", "crawlee-py", "scrapy", "scrapling", "firecrawl"]) {
          for (const taskId of ["catalog/1", "catalog/2"]) {
            const cellId = `${adapterId}:${taskId}:b0`;
            const statuses = attempts
              .filter((attempt) => attempt.cell_id === cellId)
              .map((attempt) => attempt.status);
            expect(statuses, `cell ${cellId} statuses`).toEqual(["verified", "verified"]);
          }
        }
        expect(standIn.counts.crawl).toBeGreaterThanOrEqual(2);
        expect(standIn.counts.scrape).toBeGreaterThanOrEqual(2);
      } finally {
        await standIn.close();
      }
    });

    test("refuses explicitly when any competitor runtime or Firecrawl URL is missing (no silent fallback)", async ({
      provingGround,
    }) => {
      const missing = "/nonexistent/goodfetch-bench-missing";
      const cases = [
        {
          command: [
            process.execPath,
            fileURLToPath(new URL("../adapters/crawlee-js/src/adapter.ts", import.meta.url)),
          ] as const,
          envVar: "GOODFETCH_BENCH_CRAWLEE_JS_SCRIPT",
          value: missing,
          pattern: /not found/,
        },
        {
          command: [
            "uv",
            "run",
            "--no-sync",
            "python",
            "-B",
            "-m",
            "goodfetch_bench_crawlee_py.adapter",
          ] as const,
          envVar: "GOODFETCH_BENCH_CRAWLEE_PY_PYTHON",
          value: missing,
          pattern: /not found/,
        },
        {
          command: [
            "uv",
            "run",
            "--no-sync",
            "python",
            "-B",
            "-m",
            "goodfetch_bench_scrapy.adapter",
          ] as const,
          envVar: "GOODFETCH_BENCH_SCRAPY_PYTHON",
          value: missing,
          pattern: /not found/,
        },
        {
          command: [
            "uv",
            "run",
            "--no-sync",
            "python",
            "-B",
            "-m",
            "goodfetch_bench_scrapling.adapter",
          ] as const,
          envVar: "GOODFETCH_BENCH_SCRAPLING_PYTHON",
          value: missing,
          pattern: /not found/,
        },
        {
          command: [
            process.execPath,
            fileURLToPath(new URL("../adapters/firecrawl/src/adapter.ts", import.meta.url)),
          ] as const,
          envVar: "FIRECRAWL_BASE_URL",
          value: "",
          pattern: /FIRECRAWL_BASE_URL is not set/,
        },
      ] as const;

      for (const item of cases) {
        const previous = process.env[item.envVar];
        process.env[item.envVar] = item.value;
        const client = new AdapterClient({
          command: item.command,
          cwd: process.cwd(),
          timeoutMs: 10_000,
        });
        try {
          await client.call("hello", {});
          await expect(
            client.call("prepare", {
              proving_ground: { address: provingGround.address },
              concurrency: 1,
            }),
          ).rejects.toThrow(item.pattern);
        } finally {
          await client.close();
          if (previous === undefined) {
            delete process.env[item.envVar];
          } else {
            process.env[item.envVar] = previous;
          }
        }
      }
    });
  },
);

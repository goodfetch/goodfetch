// Crawlee JavaScript competitor adapter (spec #152, #180).
// Wraps xtask/compare-crawlee's pinned @crawlee/cheerio installation so
// Crawlee JS is pinned and measured from one place (#2252 Q1).
import { existsSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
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

interface CrawleeRequest {
  readonly url: string;
  readonly headers?: Readonly<Record<string, string>>;
}

interface CrawleeHandlerContext {
  readonly body: string | Buffer;
  addRequests(requests: readonly CrawleeRequest[]): Promise<unknown>;
}

interface CheerioCrawlerInstance {
  run(requests: readonly CrawleeRequest[]): Promise<unknown>;
}

interface CrawleeCheerioModule {
  readonly CheerioCrawler: new (
    options: {
      readonly maxConcurrency: number;
      readonly maxRequestRetries: number;
      readonly requestHandler: (ctx: CrawleeHandlerContext) => Promise<void>;
    },
    config: unknown,
  ) => CheerioCrawlerInstance;
  readonly Configuration: new (options: {
    readonly persistStorage: boolean;
    readonly logLevel?: number;
  }) => unknown;
  readonly log?: { setLevel(level: number): void };
}

const here = dirname(fileURLToPath(import.meta.url));
const repoRoot = resolve(here, "../../../..");
const compareCrawleeEntry = resolve(
  repoRoot,
  "xtask/compare-crawlee/node_modules/@crawlee/cheerio/index.mjs",
);

function isCrawleeCheerioModule(value: unknown): value is CrawleeCheerioModule {
  return (
    typeof value === "object" &&
    value !== null &&
    "CheerioCrawler" in value &&
    typeof value.CheerioCrawler === "function" &&
    "Configuration" in value &&
    typeof value.Configuration === "function"
  );
}

let crawleePromise: Promise<CrawleeCheerioModule | null> | undefined;

function loadCompareCrawlee(): Promise<CrawleeCheerioModule | null> {
  if (crawleePromise === undefined) {
    crawleePromise = existsSync(compareCrawleeEntry)
      ? import(pathToFileURL(compareCrawleeEntry).href).then((mod: unknown) => {
          if (!isCrawleeCheerioModule(mod)) {
            return null;
          }
          mod.log?.setLevel(0);
          return mod;
        })
      : Promise.resolve(null);
  }
  return crawleePromise;
}

async function runWithCheerioCrawler(
  crawlee: CrawleeCheerioModule,
  task: AdapterTask,
  ctx: PreparedContext,
): Promise<readonly unknown[]> {
  const target = new URL(task.start_url);
  const startLoopback = `http://${ctx.provingGroundAddress}${target.pathname}${target.search}`;
  const records: unknown[] = [];
  const config = new crawlee.Configuration({ persistStorage: false, logLevel: 0 });
  const crawler = new crawlee.CheerioCrawler(
    {
      maxConcurrency: ctx.concurrency,
      maxRequestRetries: 0,
      async requestHandler(handlerCtx) {
        const html =
          typeof handlerCtx.body === "string" ? handlerCtx.body : handlerCtx.body.toString("utf8");
        if (task.kind === "crawl") {
          const parsed = parseCatalogListingHtml(html);
          records.push(...parsed.records);
          if (parsed.nextHref !== null) {
            const nextUrl = new URL(parsed.nextHref, target);
            await handlerCtx.addRequests([
              {
                url: `http://${ctx.provingGroundAddress}${nextUrl.pathname}${nextUrl.search}`,
                headers: { host: target.host },
              },
            ]);
          }
        } else {
          records.push(parseCatalogProductHtml(html));
        }
      },
    },
    config,
  );
  await crawler.run([{ url: startLoopback, headers: { host: target.host } }]);
  return records;
}

async function runTask(task: AdapterTask, ctx: PreparedContext): Promise<AdapterRunResult> {
  if (task.kind !== "crawl" && task.kind !== "extract") {
    return {
      status: "unsupported",
      reason: `crawlee-js does not handle task kind ${task.kind}`,
    };
  }
  const crawlee = await loadCompareCrawlee();
  if (crawlee !== null) {
    const records = await runWithCheerioCrawler(crawlee, task, ctx);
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
  maxConcurrency: 8,
  run: runTask,
});

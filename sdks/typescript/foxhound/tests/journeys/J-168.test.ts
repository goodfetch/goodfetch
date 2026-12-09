// J-168, "Run a crawl inside a web service" (golden scenario 12), on the
// `sdk-typescript` surface (ADRs 0063, 0078, 0079, 0081, 0093, 0103 and 0112;
// spec #610, ticket #1507).
//
// Covers: story:11-1119, story:11-1123
import { execFileSync } from "node:child_process";
import { readFile } from "node:fs/promises";
import { createServer, request as httpRequest, type Server } from "node:http";
import { dirname, join } from "node:path";
import {
  Crawl,
  Foxhound,
  seed,
  type CrawlRun,
  type CrawlSettings,
  type JSONValue,
  type StartCrawlOptions,
} from "@goodfetch/foxhound";
import {
  capturingLogger,
  journey,
  provingGroundUrl,
  taskStartUrl,
  test,
  type ProvingGroundDescription,
} from "@goodfetch/test-support";
import { expect } from "vitest";
import { z } from "zod";
import { crawlListing, type Product } from "../programs/catalog.ts";

async function withTimeout<T>(promise: Promise<T>, ms: number, label: string): Promise<T> {
  let timer: ReturnType<typeof setTimeout> | undefined;
  try {
    return await Promise.race([
      promise,
      new Promise<never>((_, reject) => {
        timer = setTimeout(
          () => reject(new Error(`timed out after ${String(ms)}ms: ${label}`)),
          ms,
        );
      }),
    ]);
  } finally {
    if (timer !== undefined) clearTimeout(timer);
  }
}

const homePayloadSchema = z.object({
  category: z.enum(["listing", "featured", "slow", "missing", "upstream-error", "bad-schema"]),
});

interface HttpResponse {
  readonly status: number;
  readonly body: Readonly<Record<string, unknown>>;
}

const bookSchema = z.object({
  id: z.string(),
  name: z.string(),
  price: z.string().regex(/^[0-9]+\.[0-9]{2}$/),
});

type Book = z.infer<typeof bookSchema>;

const SLOW_RUN_ID = "ts-j168-slow-disconnect";

const cookieTextByRun = new Map<string, string[]>();
const cookieHooksByUrl = new Map<string, (text: string) => void>();
const listingHooksByUrl = new Map<string, () => Promise<void>>();
let onSlowPageTwoEntered: (() => void) | undefined;

/** Declared once at module load and shared across concurrent service calls (ADR 0093). */
const booksCrawl = new Crawl();
const homeLabel = booksCrawl.label("home", { payload: homePayloadSchema });
const listingLabel = booksCrawl.label("listing");
const cookieLabel = booksCrawl.label("cookie");
const booksDataset = booksCrawl.dataset("books", { key: ["id"], schema: bookSchema });

booksCrawl.handle(listingLabel, async (context) => {
  const hook = listingHooksByUrl.get(context.request.url);
  if (hook !== undefined) {
    await hook();
  }
  await crawlListing(context, listingLabel, booksDataset);
});

booksCrawl.handle(cookieLabel, async (context) => {
  const { values } = await context.page.read({
    text: { locator: { kind: "css", selector: "main" } },
  });
  const text = typeof values["text"] === "string" ? values["text"] : "";
  const seen = cookieTextByRun.get(context.run.id()) ?? [];
  seen.push(text);
  cookieTextByRun.set(context.run.id(), seen);
  const hook = cookieHooksByUrl.get(context.request.url);
  if (hook !== undefined) {
    hook(text);
  }
});

booksCrawl.handle(homeLabel, async (context) => {
  const category = context.request.payload.category;
  if (category === "missing") {
    context.skip("unknown category");
  }
  if (category === "bad-schema") {
    // Intentionally push a Record failing the Dataset schema without catching
    // so `record_invalid` escapes and fails the request without retry.
    const broken: Book = { id: "B-bad", name: "Broken Book", price: "not-a-price" };
    await context.push(booksDataset, broken);
    return;
  }
  if (category === "featured") {
    const { values } = await context.page.read({
      id: { locator: { kind: "css", selector: "article.product" }, attribute: "data-id" },
      name: { locator: { kind: "css", selector: "article.product h1.name" } },
      price: {
        locator: { kind: "css", selector: "article.product span.price" },
        attribute: "data-price",
      },
    });
    const id = typeof values["id"] === "string" ? values["id"] : "";
    const name = typeof values["name"] === "string" ? values["name"] : "";
    const price = typeof values["price"] === "string" ? values["price"] : "";
    await context.push(booksDataset, { id, name, price });
    return;
  }
  if (category === "slow") {
    if (context.request.url.endsWith("/catalog/2")) {
      onSlowPageTwoEntered?.();
      await context.page.waitForFunction("() => false");
      return;
    }
    const { values } = await context.page.read({
      next: { locator: { kind: "css", selector: "a[rel=next]" }, attribute: "href" },
    });
    const next = values["next"];
    if (typeof next === "string") {
      await context.enqueue(next, homeLabel, { category: "slow" });
    }
    return;
  }
  // `listing` category: follow paginated listing pages.
  const hook = listingHooksByUrl.get(context.request.url);
  if (hook !== undefined) {
    await hook();
  }
  await crawlListing(context, listingLabel, booksDataset);
});

function siteSettings(
  provingGround: ProvingGroundDescription,
  tier: "http" | "browser",
): CrawlSettings {
  const resolve: Record<string, readonly string[]> = {};
  for (const [host, address] of Object.entries(provingGround.resolve)) {
    resolve[host] = [address];
  }
  return {
    fetch: { tier },
    consent: { handling: "off" },
    politeness: {
      domain: { delay: 0, concurrency: tier === "http" ? 2 : 1 },
      backoff: { enabled: false },
    },
    crawl: {
      handler: { concurrency: tier === "http" ? 2 : 1 },
      retry: { max: 0 },
    },
    network: { resolve },
    egress: { privateRanges: Object.keys(resolve) },
  };
}

function browserProcesses(home: string): string[] {
  if (process.platform === "win32") return [];
  const listed = execFileSync("ps", ["-axww", "-o", "pid=,args="], {
    encoding: "utf8",
    maxBuffer: 16 * 1024 * 1024,
  });
  return listed
    .split("\n")
    .filter((line) => line.includes(home) && line.includes("--user-data-dir="));
}

function isJsonObject(value: JSONValue): value is Readonly<Record<string, JSONValue>> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function isRecord(value: unknown): value is Readonly<Record<string, unknown>> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function asObject(value: unknown): Readonly<Record<string, unknown>> {
  if (!isRecord(value)) {
    throw new Error(`expected JSON object, got ${JSON.stringify(value)}`);
  }
  return value;
}

async function liveRunCount(foxhound: Foxhound): Promise<number> {
  const listed = await foxhound.call("run.list", {});
  if (!isJsonObject(listed)) throw new Error("expected object from run.list");
  const runs = listed["runs"];
  if (!Array.isArray(runs)) throw new Error("expected runs array in run.list");
  return runs.filter((row) => isJsonObject(row) && row["lifecycle"] === "running").length;
}

async function collectBooks(crawlRun: CrawlRun): Promise<Product[]> {
  const out: Product[] = [];
  for await (const record of crawlRun.records(booksDataset)) {
    out.push(record.value);
  }
  return out;
}

async function httpGetJson(port: number, path: string): Promise<HttpResponse> {
  return await new Promise<HttpResponse>((resolve, reject) => {
    const req = httpRequest({ hostname: "127.0.0.1", port, path, method: "GET" }, (res) => {
      const chunks: Buffer[] = [];
      res.on("data", (chunk: Buffer) => chunks.push(chunk));
      res.on("end", () => {
        const raw = Buffer.concat(chunks).toString("utf8");
        resolve({
          status: res.statusCode ?? 0,
          body: asObject(JSON.parse(raw)),
        });
      });
    });
    req.on("error", reject);
    req.end();
  });
}

function parseBooks(value: unknown): Product[] {
  if (!Array.isArray(value)) throw new Error("expected books array");
  return value.map((item) => {
    const obj = asObject(item);
    return {
      id: typeof obj["id"] === "string" ? obj["id"] : "",
      name: typeof obj["name"] === "string" ? obj["name"] : "",
      price: typeof obj["price"] === "string" ? obj["price"] : "",
    };
  });
}

function parseStringField(obj: Readonly<Record<string, unknown>>, key: string): string {
  const value = obj[key];
  if (typeof value !== "string") {
    throw new Error(`expected string field ${key}, got ${JSON.stringify(value)}`);
  }
  return value;
}

test(
  "J-168@sdk-typescript",
  {
    tags: ["browser", "J-168", "sdk-typescript", "story:11-1119", "story:11-1123"],
  },
  journey(
    async (run) => {
      const provingGround = run.provingGround;
      if (provingGround === undefined) {
        throw new Error("J-168 requires a Proving ground");
      }
      const home = run.env.GOODFETCH_HOME;
      if (home === undefined) {
        throw new Error("GOODFETCH_HOME must be set");
      }

      const listingUrl = await taskStartUrl(provingGround, "catalog/1");
      const featuredUrl = await taskStartUrl(provingGround, "catalog/2");
      const errorUrl = provingGroundUrl(provingGround, "sitemap-seed.test", "/sitemaps/error.xml");
      const setCookieUrl = provingGroundUrl(provingGround, "cache.test", "/cookie/j168-call-one");
      const checkCookieTwo = provingGroundUrl(provingGround, "cache.test", "/vary/j168-call-two");
      const checkCookieThree = provingGroundUrl(
        provingGround,
        "cache.test",
        "/vary/j168-call-three",
      );

      const serviceLogger = capturingLogger("info");
      // oxlint-disable-next-line no-restricted-properties -- `Foxhound.connect` is the SDK entry point (ADR 0078).
      const foxhound = await Foxhound.connect({ env: run.env, logger: serviceLogger.logger });

      let slowHandlerSettledResolve!: () => void;
      const slowHandlerSettled = new Promise<void>((resolve) => {
        slowHandlerSettledResolve = resolve;
      });

      const server: Server = createServer((req, res) => {
        void (async () => {
          const parsed = new URL(req.url ?? "/", "http://127.0.0.1");
          if (parsed.pathname !== "/books") {
            res.writeHead(404, { "content-type": "application/json" });
            res.end(JSON.stringify({ error: "not_found" }));
            return;
          }
          const category = parsed.searchParams.get("category") ?? "";
          const cookieTag = parsed.searchParams.get("cookie");
          const controller = new AbortController();
          const onClose = (): void => {
            if (!res.writableEnded) {
              controller.abort(new Error("caller disconnected"));
            }
          };
          res.on("close", onClose);

          try {
            const tier: "http" | "browser" = category === "slow" ? "browser" : "http";
            let seeds: StartCrawlOptions["seeds"];
            let runId: string | undefined;
            if (category === "listing") {
              const cookieUrl =
                cookieTag === "set"
                  ? setCookieUrl
                  : cookieTag === "three"
                    ? checkCookieThree
                    : undefined;
              seeds =
                cookieUrl !== undefined
                  ? [
                      seed(listingUrl, homeLabel, { category: "listing" }),
                      seed(cookieUrl, cookieLabel),
                    ]
                  : [seed(listingUrl, homeLabel, { category: "listing" })];
            } else if (category === "featured") {
              seeds =
                cookieTag === "two"
                  ? [
                      seed(featuredUrl, homeLabel, { category: "featured" }),
                      seed(checkCookieTwo, cookieLabel),
                    ]
                  : [seed(featuredUrl, homeLabel, { category: "featured" })];
            } else if (category === "slow") {
              runId = SLOW_RUN_ID;
              seeds = [seed(listingUrl, homeLabel, { category: "slow" })];
            } else if (category === "missing") {
              seeds = [seed(featuredUrl, homeLabel, { category: "missing" })];
            } else if (category === "upstream-error") {
              seeds = [seed(errorUrl, homeLabel, { category: "upstream-error" })];
            } else if (category === "bad-schema") {
              seeds = [seed(featuredUrl, homeLabel, { category: "bad-schema" })];
            } else {
              res.writeHead(400, { "content-type": "application/json" });
              res.end(JSON.stringify({ error: "invalid_category" }));
              return;
            }

            await using crawlRun = await foxhound.startCrawl(booksCrawl, {
              seeds,
              ...(runId !== undefined ? { runId } : {}),
              settings: siteSettings(provingGround, tier),
            });
            const report = await crawlRun.finish({ signal: controller.signal });

            const handlerSkipped =
              report.requests?.bySkipReason?.some(
                (entry) => entry.name === "handler" && entry.count > 0,
              ) ?? false;
            if (handlerSkipped) {
              res.writeHead(404, { "content-type": "application/json" });
              res.end(
                JSON.stringify({
                  error: "category_not_found",
                  skipReason: "handler",
                  runId: crawlRun.id(),
                }),
              );
              return;
            }

            if ((report.requests?.failed ?? 0) > 0) {
              const failed = await crawlRun.failedRequests();
              const failedCodes = failed.flatMap((item) =>
                item.kind === "failed" ? [item.error.code] : [],
              );
              const isRecordInvalid =
                failedCodes.includes("record_invalid") ||
                (report.requests?.byErrorCode?.some(
                  (entry) => entry.name === "record_invalid" && entry.count > 0,
                ) ??
                  false);
              if (isRecordInvalid) {
                res.writeHead(422, { "content-type": "application/json" });
                res.end(
                  JSON.stringify({
                    error: "record_invalid",
                    code: "record_invalid",
                    runId: crawlRun.id(),
                  }),
                );
                return;
              }
              const firstCode = failedCodes[0] ?? report.requests?.byErrorCode?.[0]?.name;
              if (firstCode === undefined) {
                throw new Error("failed request carried no typed error code");
              }
              res.writeHead(502, { "content-type": "application/json" });
              res.end(
                JSON.stringify({
                  error: "upstream_failed",
                  code: firstCode,
                  runId: crawlRun.id(),
                }),
              );
              return;
            }

            const books = await collectBooks(crawlRun);
            res.writeHead(200, { "content-type": "application/json" });
            res.end(JSON.stringify({ category, runId: crawlRun.id(), books }));
          } catch (error) {
            if (!res.writableEnded && !res.destroyed) {
              res.writeHead(500, { "content-type": "application/json" });
              res.end(JSON.stringify({ error: String(error) }));
            }
          } finally {
            if (category === "slow") {
              slowHandlerSettledResolve();
            }
          }
        })();
      });

      await new Promise<void>((resolve) => {
        server.listen(0, "127.0.0.1", resolve);
      });
      const address = server.address();
      if (address === null || typeof address === "string") {
        throw new Error("expected TCP server address");
      }
      const port = address.port;

      let firstResp: HttpResponse | undefined;
      let secondResp: HttpResponse | undefined;
      let thirdResp: HttpResponse | undefined;
      let firstBooks: Product[] = [];
      let secondBooks: Product[] = [];
      let thirdBooks: Product[] = [];

      let sawBrowserDuringSlow = false;
      let stoppedLifecycle = "";
      let stoppedCompleteness = "";
      let stoppedHasCheckpoint = false;
      let stoppedReasonKind = "";
      let liveRunsAfterDisconnect = -1;
      let browsersAfterDisconnect: string[] = [];

      let missingResp: HttpResponse | undefined;
      let upstreamResp: HttpResponse | undefined;
      let badSchemaResp: HttpResponse | undefined;

      let scriptExitCode: number | null = null;
      let scriptStdout = "";
      let scriptStderr = "";
      let scriptLifecycle = "";
      let scriptBooks: Product[] = [];
      let scriptLogCount = 0;

      try {
        await run.step(
          "Start a web service sharing one Foxhound connection and call `/books?category=listing` and `/books?category=featured` simultaneously, then call `/books?category=listing` again",
          async () => {
            let resolveCookieSet!: () => void;
            const cookieSet = new Promise<void>((resolve) => {
              resolveCookieSet = resolve;
            });
            let resolveSecondDone!: () => void;
            const secondDone = new Promise<void>((resolve) => {
              resolveSecondDone = resolve;
            });

            cookieHooksByUrl.set(setCookieUrl, (text) => {
              if (text.includes("Cookie: visitor=j168-call-one.")) {
                resolveCookieSet();
              }
            });
            listingHooksByUrl.set(listingUrl, async () => {
              await secondDone;
            });

            try {
              const callOne = async (): Promise<HttpResponse> => {
                try {
                  return await httpGetJson(port, "/books?category=listing&cookie=set");
                } finally {
                  resolveCookieSet();
                }
              };
              const callTwo = async (): Promise<HttpResponse> => {
                try {
                  await cookieSet;
                  return await httpGetJson(port, "/books?category=featured&cookie=two");
                } finally {
                  resolveSecondDone();
                }
              };
              [firstResp, secondResp] = await Promise.all([callOne(), callTwo()]);
              listingHooksByUrl.delete(listingUrl);
              thirdResp = await httpGetJson(port, "/books?category=listing&cookie=three");

              firstBooks = parseBooks(firstResp.body["books"]);
              secondBooks = parseBooks(secondResp.body["books"]);
              thirdBooks = parseBooks(thirdResp.body["books"]);
            } finally {
              cookieHooksByUrl.delete(setCookieUrl);
              listingHooksByUrl.delete(listingUrl);
              resolveSecondDone();
            }
          },
        );

        await run.step(
          "Call `/books?category=slow` on the browser tier, disconnect the caller mid-crawl, and inspect the stopped Run and lingering resources",
          async () => {
            let resolvePageTwo!: () => void;
            const pageTwoReady = new Promise<void>((resolve) => {
              resolvePageTwo = resolve;
            });
            onSlowPageTwoEntered = resolvePageTwo;

            const req = httpRequest({
              hostname: "127.0.0.1",
              port,
              path: "/books?category=slow",
              method: "GET",
            });
            req.on("error", () => {
              // Expected when we destroy the socket to simulate caller disconnect.
            });
            req.end();

            try {
              await withTimeout(pageTwoReady, 30_000, "slow crawl reaches /catalog/2");
              sawBrowserDuringSlow =
                process.platform === "win32" || browserProcesses(home).length > 0;
            } finally {
              onSlowPageTwoEntered = undefined;
              req.destroy();
            }

            await withTimeout(slowHandlerSettled, 30_000, "slow handler settles after disconnect");
            const view = await foxhound.openCrawlRun(SLOW_RUN_ID);
            const report = await view.report();
            await view.close();
            stoppedLifecycle = report.lifecycle;
            stoppedCompleteness = report.completeness;
            stoppedHasCheckpoint = report.checkpoint !== undefined;
            stoppedReasonKind = report.stopReason?.kind ?? "";
            liveRunsAfterDisconnect = await liveRunCount(foxhound);
            browsersAfterDisconnect = browserProcesses(home);
          },
        );

        await run.step(
          "Call `/books?category=missing`, `/books?category=upstream-error` and `/books?category=bad-schema` to map handler skip, failed request and `record_invalid` to typed HTTP responses",
          async () => {
            missingResp = await httpGetJson(port, "/books?category=missing");
            upstreamResp = await httpGetJson(port, "/books?category=upstream-error");
            badSchemaResp = await httpGetJson(port, "/books?category=bad-schema");
          },
        );

        await run.step(
          "Run the same crawl outside the web service from a plain script (and in Python also from a Jupyter notebook cell) with a custom logger attached and inspect stdout and captured logs",
          async () => {
            const packageDir = join(import.meta.dirname, "..", "..");
            const outPath = join(dirname(home), "ts-j168-plain-script.json");
            const scriptSource = `
import { writeFileSync } from "node:fs";
import { Crawl, Foxhound, seed } from "@goodfetch/foxhound";

const resolveRaw = JSON.parse(process.env.J168_RESOLVE);
const resolve = Object.fromEntries(Object.entries(resolveRaw).map(([h, a]) => [h, [a]]));
const logs = [];
const logger = {
  debug(message, fields) { logs.push({ level: "debug", message, fields }); },
  info(message, fields) { logs.push({ level: "info", message, fields }); },
  warn(message, fields) { logs.push({ level: "warn", message, fields }); },
  error(message, fields) { logs.push({ level: "error", message, fields }); },
};

const crawl = new Crawl();
const home = crawl.label("home");
const books = crawl.dataset("books", { key: ["id"] });
crawl.handle(home, async (ctx) => {
  const { values } = await ctx.page.read({
    id: { locator: { kind: "css", selector: "article.product" }, attribute: "data-id" },
    name: { locator: { kind: "css", selector: "article.product h1.name" } },
    price: { locator: { kind: "css", selector: "article.product span.price" }, attribute: "data-price" },
  });
  await ctx.push(books, {
    id: String(values.id ?? ""),
    name: String(values.name ?? ""),
    price: String(values.price ?? ""),
  });
});

const foxhound = await Foxhound.connect({ env: process.env, logger });
try {
  await using crawlRun = await foxhound.startCrawl(crawl, {
    seeds: [seed(process.env.J168_FEATURED_URL, home)],
    settings: {
      fetch: { tier: "http" },
      consent: { handling: "off" },
      politeness: { domain: { delay: 0 } },
      network: { resolve },
      egress: { privateRanges: Object.keys(resolve) },
    },
  });
  const report = await crawlRun.finish();
  const records = [];
  for await (const rec of crawlRun.records(books)) records.push(rec.value);
  writeFileSync(process.env.J168_OUT, JSON.stringify({ lifecycle: report.lifecycle, books: records, logCount: logs.length }));
} finally {
  await foxhound.close();
}
`;
            const childEnv: Record<string, string> = {
              ...run.env,
              J168_RESOLVE: JSON.stringify(provingGround.resolve),
              J168_FEATURED_URL: featuredUrl,
              J168_OUT: outPath,
            };
            const spawned = run.spawn(
              process.execPath,
              ["--no-warnings=ExperimentalWarning", "--input-type=module", "-e", scriptSource],
              { cwd: packageDir, env: childEnv },
            );
            const outChunks: Buffer[] = [];
            const errChunks: Buffer[] = [];
            spawned.child.stdout.on("data", (chunk: Buffer) => outChunks.push(chunk));
            spawned.child.stderr.on("data", (chunk: Buffer) => errChunks.push(chunk));
            spawned.child.stdin.end();
            try {
              const exit = await withTimeout(spawned.exit, 60_000, "plain script child exit");
              if (exit.error !== undefined) {
                throw exit.error;
              }
              scriptExitCode = exit.code;
            } finally {
              spawned.child.kill();
            }
            scriptStdout = Buffer.concat(outChunks).toString("utf8");
            scriptStderr = Buffer.concat(errChunks).toString("utf8");
            if (scriptExitCode === 0) {
              const parsed = asObject(JSON.parse(await readFile(outPath, "utf8")));
              scriptLifecycle = parseStringField(parsed, "lifecycle");
              scriptBooks = parseBooks(parsed["books"]);
              scriptLogCount = typeof parsed["logCount"] === "number" ? parsed["logCount"] : 0;
            }
          },
        );

        await run.check(
          "Two simultaneous calls and the later call return HTTP 200 with distinct Run IDs, isolated sessions and the right books",
          () => {
            expect(firstResp?.status).toBe(200);
            expect(secondResp?.status).toBe(200);
            expect(thirdResp?.status).toBe(200);
            const id1 = parseStringField(firstResp?.body ?? {}, "runId");
            const id2 = parseStringField(secondResp?.body ?? {}, "runId");
            const id3 = parseStringField(thirdResp?.body ?? {}, "runId");
            expect(new Set([id1, id2, id3]).size).toBe(3);
            expect(firstBooks).toHaveLength(100);
            expect(secondBooks).toHaveLength(1);
            expect(thirdBooks).toHaveLength(100);
            expect(thirdBooks).toEqual(firstBooks);
            const c1 = cookieTextByRun.get(id1) ?? [];
            const c2 = cookieTextByRun.get(id2) ?? [];
            const c3 = cookieTextByRun.get(id3) ?? [];
            expect(c1.some((text) => text.includes("Cookie: visitor=j168-call-one."))).toBe(true);
            expect(c2.some((text) => text.includes("Cookie: none."))).toBe(true);
            expect(c3.some((text) => text.includes("Cookie: none."))).toBe(true);
          },
        );

        await run.expectTask("The oracle verifies the listing category's books", {
          records: firstBooks,
        });

        await run.expectTask("The oracle verifies the featured category's books", {
          records: secondBooks,
        });

        await run.check(
          "The disconnected caller stops its crawl at a Checkpoint and leaves zero live Runs and zero browser processes",
          () => {
            expect(sawBrowserDuringSlow).toBe(true);
            expect(stoppedLifecycle).toBe("stopped");
            expect(stoppedCompleteness).toBe("incomplete");
            expect(stoppedHasCheckpoint).toBe(true);
            expect(stoppedReasonKind).toBe("abort");
            expect(liveRunsAfterDisconnect).toBe(0);
            expect(browsersAfterDisconnect).toEqual([]);
          },
        );

        await run.check(
          "A handler skip surfaces as `bySkipReason.handler` mapped to 404, a failed request surfaces as a typed error mapped to 502, and a Record failing its schema fails its request with `record_invalid` mapped to 422",
          () => {
            expect(missingResp?.status).toBe(404);
            expect(missingResp?.body["skipReason"]).toBe("handler");
            expect(upstreamResp?.status).toBe(502);
            expect(upstreamResp?.body["code"]).toBe("response_unavailable");
            expect(badSchemaResp?.status).toBe(422);
            expect(badSchemaResp?.body["code"]).toBe("record_invalid");
          },
        );

        await run.check(
          "The same crawl runs from a plain script (and a Python notebook cell) with library logs delivered to the service logger and standard output empty",
          () => {
            expect(scriptExitCode).toBe(0);
            expect(scriptStdout).toBe("");
            expect(scriptStderr).toBe("");
            expect(scriptLifecycle).toBe("finished");
            expect(scriptBooks).toEqual(secondBooks);
            expect(scriptLogCount).toBeGreaterThan(0);
            expect(serviceLogger.logged.length).toBeGreaterThan(0);
          },
        );
      } finally {
        onSlowPageTwoEntered = undefined;
        cookieTextByRun.clear();
        server.closeAllConnections();
        await new Promise<void>((resolve) => {
          server.close(() => resolve());
        });
        await foxhound.close();
      }
    },
    { browser: true },
  ),
);

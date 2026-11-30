// Child process running a Foxhound crawl with a custom logger (ADR 0078; #1505).
// Writes all logger calls to the JSON file named by `GF_TEST_1505_LOG_OUT` and
// prints nothing to stdout or stderr itself.
import { writeFile } from "node:fs/promises";
import { Crawl, Foxhound, seed, type CrawlSettings, type Logger } from "@goodfetch/foxhound";

interface Logged {
  readonly method: "debug" | "info" | "warn" | "error";
  readonly message: string;
  readonly fields: Readonly<Record<string, unknown>> | undefined;
}

function requiredEnv(name: string): string {
  const value = process.env[name];
  if (value === undefined || value === "") {
    throw new Error(`missing required environment variable ${name}`);
  }
  return value;
}

const resolveRaw: unknown = JSON.parse(requiredEnv("GF_TEST_1505_RESOLVE"));
if (typeof resolveRaw !== "object" || resolveRaw === null) {
  throw new Error("GF_TEST_1505_RESOLVE must be a JSON object");
}
const resolve: Record<string, readonly string[]> = {};
for (const [host, address] of Object.entries(resolveRaw)) {
  if (typeof address === "string") {
    resolve[host] = [address];
  }
}

const url1 = requiredEnv("GF_TEST_1505_URL_1");
const url2 = requiredEnv("GF_TEST_1505_URL_2");
const logOut = requiredEnv("GF_TEST_1505_LOG_OUT");

const env = Object.fromEntries(
  Object.entries(process.env).filter(
    (entry): entry is [string, string] =>
      entry[1] !== undefined && !entry[0].startsWith("GF_TEST_1505_"),
  ),
);

const logged: Logged[] = [];
const record =
  (method: Logged["method"]) =>
  (message: string, fields?: Readonly<Record<string, unknown>>): void => {
    logged.push({ method, message, fields });
  };
const logger: Logger = {
  level: "info",
  debug: record("debug"),
  info: record("info"),
  warn: record("warn"),
  error: record("error"),
};

const siteSettings: CrawlSettings = {
  fetch: { tier: "http" },
  network: { resolve },
  egress: { privateRanges: Object.keys(resolve) },
};
const pressedSettings: CrawlSettings = {
  ...siteSettings,
  crawl: { handler: { concurrency: 1 } },
  politeness: { domain: { concurrency: 2 } },
  sitePreferences: { respectRobotsTxt: false },
};

const runId = "ts-logs-crawl";

// oxlint-disable-next-line no-restricted-properties -- `Foxhound.connect` is the SDK's own factory (ADR 0078).
const foxhound = await Foxhound.connect({ env, logger, settings: siteSettings });
try {
  // 1. Start with pressed-harder settings and stop mid-crawl so we can resume.
  const { promise: entered, resolve: markEntered } = Promise.withResolvers<void>();
  const { promise: release, resolve: letFinish } = Promise.withResolvers<void>();

  const crawl1 = new Crawl();
  const first1 = crawl1.label("first");
  const second1 = crawl1.label("second");
  crawl1.handle(first1, async (ctx) => {
    await ctx.enqueue(url2, second1);
    markEntered();
    await release;
  });
  crawl1.handle(second1, () => undefined);

  const run1 = await foxhound.startCrawl(crawl1, {
    runId,
    seeds: [seed(url1, first1)],
    settings: pressedSettings,
  });
  await entered;
  const stopping = run1.stop();
  await run1.keyValueStore.get("__stop_barrier");
  letFinish();
  const stopped = await stopping;
  if (stopped.lifecycle !== "stopped") {
    throw new Error(`expected stopped lifecycle, got ${stopped.lifecycle}`);
  }
  await run1.close();

  // 2. Resume the stopped crawl -> logs `startedAs: "resumed"` at info.
  const crawl2 = new Crawl();
  const first2 = crawl2.label("first");
  const second2 = crawl2.label("second");
  crawl2.handle(first2, () => undefined);
  crawl2.handle(second2, () => undefined);

  const run2 = await foxhound.startCrawl(crawl2, {
    runId,
    seeds: [seed(url1, first2)],
    settings: pressedSettings,
  });
  if (run2.startedAs() !== "resumed") {
    throw new Error(`expected resumed start, got ${run2.startedAs()}`);
  }
  const finished = await run2.finish();
  if (finished.lifecycle !== "finished") {
    throw new Error(`expected finished lifecycle, got ${finished.lifecycle}`);
  }
  await run2.close();

  // 3. Start the ended crawl again -> logs `startedAs: "ended"` at warn.
  const run3 = await foxhound.startCrawl(crawl2, {
    runId,
    seeds: [seed(url1, first2)],
    settings: pressedSettings,
  });
  if (run3.startedAs() !== "ended") {
    throw new Error(`expected ended start, got ${run3.startedAs()}`);
  }
  await run3.close();
} finally {
  await foxhound.close();
}

await writeFile(logOut, JSON.stringify(logged), "utf8");

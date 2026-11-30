// Child process running a Foxhound crawl with NO logger (ADR 0078; #1505).
// Must write nothing to stdout or stderr even with pressed-harder settings and
// an ended-run restart.
import { Crawl, Foxhound, seed, type CrawlSettings } from "@goodfetch/foxhound";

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
const env = Object.fromEntries(
  Object.entries(process.env).filter(
    (entry): entry is [string, string] =>
      entry[1] !== undefined && !entry[0].startsWith("GF_TEST_1505_"),
  ),
);

const siteSettings: CrawlSettings = {
  fetch: { tier: "http" },
  network: { resolve },
  egress: { privateRanges: Object.keys(resolve) },
};
const pressedSettings: CrawlSettings = {
  ...siteSettings,
  politeness: { domain: { concurrency: 2 } },
  sitePreferences: { respectRobotsTxt: false },
};

const crawl = new Crawl();
const page = crawl.label("page");
crawl.handle(page, () => undefined);

const runId = "ts-unlogged-crawl";

// oxlint-disable-next-line no-restricted-properties -- `Foxhound.connect` is the SDK's own factory (ADR 0078).
const foxhound = await Foxhound.connect({ env, settings: siteSettings });
try {
  const run1 = await foxhound.startCrawl(crawl, {
    runId,
    seeds: [seed(url1, page)],
    settings: pressedSettings,
  });
  await run1.finish();
  await run1.close();

  const run2 = await foxhound.startCrawl(crawl, {
    runId,
    seeds: [seed(url1, page)],
    settings: pressedSettings,
  });
  await run2.close();
} finally {
  await foxhound.close();
}

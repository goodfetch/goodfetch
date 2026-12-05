// Plain standalone TypeScript script running a Foxhound crawl with no web
// framework (spec #611, issue #1506; ADRs 0078, 0081).
import { writeFile } from "node:fs/promises";
import { Crawl, Foxhound, seed, type CrawlSettings } from "@goodfetch/foxhound";
import { crawlListing, type Product } from "../programs/catalog.ts";

function requiredEnv(name: string): string {
  const value = process.env[name];
  if (value === undefined || value === "") {
    throw new Error(`missing required environment variable ${name}`);
  }
  return value;
}

const resolveRaw: unknown = JSON.parse(requiredEnv("GF_TEST_1506_RESOLVE"));
if (typeof resolveRaw !== "object" || resolveRaw === null) {
  throw new Error("GF_TEST_1506_RESOLVE must be a JSON object");
}
const resolve: Record<string, readonly string[]> = {};
for (const [host, address] of Object.entries(resolveRaw)) {
  if (typeof address === "string") {
    resolve[host] = [address];
  }
}

const startUrl = requiredEnv("GF_TEST_1506_URL");
const outputPath = requiredEnv("GF_TEST_1506_OUT");

const env = Object.fromEntries(
  Object.entries(process.env).filter(
    (entry): entry is [string, string] =>
      entry[1] !== undefined && !entry[0].startsWith("GF_TEST_1506_"),
  ),
);

const crawl = new Crawl();
const listing = crawl.label("listing");
const products = crawl.dataset<Product>("products", { key: ["id"] });

crawl.handle(listing, async (context) => {
  await crawlListing(context, listing, products);
});

const settings: CrawlSettings = {
  fetch: { tier: "http" },
  network: { resolve },
  egress: { privateRanges: Object.keys(resolve) },
  politeness: { domain: { delay: 0, concurrency: 2 } },
};

// oxlint-disable-next-line no-restricted-properties -- `Foxhound.connect` is the SDK's own factory (ADR 0078).
const foxhound = await Foxhound.connect({ env });
try {
  const run = await foxhound.startCrawl(crawl, {
    seeds: [seed(startUrl, listing)],
    settings,
  });
  try {
    const report = await run.finish();
    const records: Product[] = [];
    for await (const record of run.records(products)) {
      records.push(record.value);
    }
    await writeFile(outputPath, JSON.stringify({ lifecycle: report.lifecycle, records }), "utf8");
  } finally {
    await run.close();
  }
} finally {
  await foxhound.close();
}

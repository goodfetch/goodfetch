// J-011, "Extract fields and page metadata (JSON-LD, Open Graph) from product
// pages into Records", on the `sdk-typescript` surface (ADRs 0025, 0063, 0069,
// 0123 and 0147): drives `@goodfetch/foxhound` across all six `extraction/*`
// Proving ground tasks — schema.org JSON-LD and Open Graph metadata
// (`extraction/1`), hidden JSON API loaded by script (`extraction/2`), churning
// class names (`extraction/3`), six layout variants (`extraction/4`), a 2,000-
// product huge page (`extraction/5`), and locale-formatted regional prices
// (`extraction/6`) — and verifies every task's Records with the oracle.
//
// Covers: row:CO-14, row:CO-19, row:data-extraction-quality
import {
  Crawl,
  Foxhound,
  seed,
  type CrawlRequestOutcome,
  type CrawlSettings,
  type Dataset,
  type PageRead,
} from "@goodfetch/foxhound";
import {
  journey,
  taskStartUrl,
  test,
  type ProvingGroundDescription,
} from "@goodfetch/test-support";
import { expect } from "vitest";
import { z } from "zod";

const metadataProductSchema = z.object({
  id: z.string().min(1),
  name: z.string().min(1),
  price: z.string().min(1),
  currency: z.string().min(1),
  brand: z.string().min(1),
  gtin: z.string().min(1),
  rating: z.string().min(1),
  description: z.string().min(1),
});

type MetadataProduct = z.infer<typeof metadataProductSchema>;

const basicProductSchema = z.object({
  id: z.string().min(1),
  name: z.string().min(1),
  price: z.string().min(1),
});

type BasicProduct = z.infer<typeof basicProductSchema>;

const regionalProductSchema = z.object({
  id: z.string().min(1),
  language: z.string().min(1),
  currency: z.string().min(1),
  price: z.string().min(1),
});

type RegionalProduct = z.infer<typeof regionalProductSchema>;

const jsonLdProductSchema = z.object({
  sku: z.string().min(1),
  name: z.string().min(1),
  gtin13: z.string().min(1),
  brand: z.object({ name: z.string().min(1) }),
  aggregateRating: z.object({ ratingValue: z.string().min(1) }),
  offers: z.object({
    price: z.string().min(1),
    priceCurrency: z.string().min(1),
  }),
});

const hiddenApiPageSchema = z.object({
  products: z.array(basicProductSchema),
  next: z.string().min(1).nullable(),
});

const PUSH_CHUNK_SIZE = 500;

function resolveMap(provingGround: ProvingGroundDescription): Record<string, readonly string[]> {
  const resolve: Record<string, readonly string[]> = {};
  for (const [host, address] of Object.entries(provingGround.resolve)) {
    resolve[host] = [address];
  }
  return resolve;
}

function httpSettings(provingGround: ProvingGroundDescription): CrawlSettings {
  const resolve = resolveMap(provingGround);
  return {
    fetch: { tier: "http" },
    politeness: { domain: { delay: 0, concurrency: 4 } },
    crawl: { handler: { concurrency: 4 }, retry: { max: 0 } },
    network: { resolve },
    egress: { privateRanges: Object.keys(resolve) },
  };
}

function browserApiSettings(provingGround: ProvingGroundDescription): CrawlSettings {
  const resolve = resolveMap(provingGround);
  return {
    fetch: {
      tier: "browser",
      keptResponses: { urls: ["**/api/products/*"] },
    },
    politeness: { domain: { delay: 0, concurrency: 1 } },
    crawl: { handler: { concurrency: 1 }, retry: { max: 0 } },
    network: { resolve },
    egress: { privateRanges: Object.keys(resolve) },
  };
}

function requireStringField(values: PageRead["values"], field: string): string {
  const value = values[field];
  if (typeof value !== "string" || value.length === 0) {
    throw new Error(`expected non-empty string field ${field}, got ${JSON.stringify(value)}`);
  }
  return value;
}

function requireNumberField(values: PageRead["values"], field: string): number {
  const value = values[field];
  if (typeof value !== "number" || !Number.isFinite(value)) {
    throw new Error(`expected finite number field ${field}, got ${JSON.stringify(value)}`);
  }
  return value;
}

function stringListField(values: PageRead["values"], field: string): string[] {
  const value = values[field];
  if (!Array.isArray(value)) {
    throw new Error(`expected array field ${field}, got ${JSON.stringify(value)}`);
  }
  return value.filter((entry): entry is string => typeof entry === "string" && entry.length > 0);
}

function currencyDecimals(currency: string): number {
  return (
    new Intl.NumberFormat("en-US", {
      style: "currency",
      currency,
    }).resolvedOptions().maximumFractionDigits ?? 2
  );
}

async function runAndCollect<T extends object>(
  foxhound: Foxhound,
  crawl: Crawl,
  dataset: Dataset<T, T>,
  runId: string,
  seeds: Parameters<Foxhound["startCrawl"]>[1]["seeds"],
  settings: CrawlSettings,
): Promise<T[]> {
  const crawlRun = await foxhound.startCrawl(crawl, { runId, seeds, settings });
  try {
    const report = await crawlRun.finish();
    expect(report.lifecycle).toBe("finished");

    const outcomes: CrawlRequestOutcome[] = [];
    for await (const outcome of crawlRun.outcomes()) {
      outcomes.push(outcome);
    }
    const failed = outcomes.filter(
      (outcome) => outcome.kind !== "succeeded" || outcome.errors.length > 0,
    );
    expect(failed).toEqual([]);

    const records: T[] = [];
    for await (const record of crawlRun.records(dataset)) {
      records.push(record.value);
    }
    return records;
  } finally {
    await crawlRun.close();
  }
}

test(
  "J-011@sdk-typescript",
  {
    tags: [
      "browser",
      "J-011",
      "sdk-typescript",
      "row:CO-14",
      "row:CO-19",
      "row:data-extraction-quality",
    ],
  },
  journey(
    async (run) => {
      const provingGround = run.provingGround;
      if (provingGround === undefined) {
        throw new Error("J-011 requires a Proving ground");
      }

      let foxhound: Foxhound | undefined;
      let metadataRecords: MetadataProduct[] = [];
      let hiddenApiRecords: BasicProduct[] = [];
      let churnRecords: BasicProduct[] = [];
      let variantRecords: BasicProduct[] = [];
      let hugeRecords: BasicProduct[] = [];
      let regionalRecords: RegionalProduct[] = [];

      try {
        foxhound = await Foxhound.connect({ env: run.env });
        const client = foxhound;

        await run.step(
          "Crawl the product pages, extracting each product's fields from its text, its JSON-LD and its Open Graph metadata",
          async () => {
            const start = await taskStartUrl(provingGround, "extraction/1");
            const crawl = new Crawl();
            const indexLabel = crawl.label("index");
            const productLabel = crawl.label("product");
            const products = crawl.dataset("metadata-products", {
              schema: metadataProductSchema,
            });

            crawl.handle(indexLabel, async (ctx) => {
              await ctx.enqueueLinks(ctx.page.locator("ul.products a"), productLabel);
            });

            crawl.handle(productLabel, async (ctx) => {
              const { values } = await ctx.page.read({
                id: {
                  locator: { kind: "css", selector: "article.product" },
                  match: { pattern: "SKU:\\s*(X-\\d+)" },
                },
                name: { locator: { kind: "css", selector: "article.product h1" } },
                price: {
                  locator: { kind: "css", selector: "article.product" },
                  match: { pattern: "Price:\\s*\\$([0-9]+\\.[0-9]{2})" },
                },
              });
              const textId = requireStringField(values, "id");
              const textName = requireStringField(values, "name");
              const textPrice = requireStringField(values, "price");

              const { metadata } = await ctx.page.formats({ metadata: true });
              if (metadata === undefined) {
                throw new Error("page.formats({ metadata: true }) returned no metadata");
              }
              const ld = jsonLdProductSchema.parse(metadata.jsonLd[0]);
              const ogTitle = metadata.openGraph.find(
                (tag) => tag.property === "og:title",
              )?.content;
              const ogDescription = metadata.openGraph.find(
                (tag) => tag.property === "og:description",
              )?.content;
              if (ogDescription === undefined || ogDescription.length === 0) {
                throw new Error("missing og:description metadata");
              }
              expect(textId).toBe(ld.sku);
              expect(textName).toBe(ld.name);
              expect(textPrice).toBe(ld.offers.price);
              expect(ogTitle).toBe(textName);

              await ctx.push(products, {
                id: textId,
                name: textName,
                price: textPrice,
                currency: ld.offers.priceCurrency,
                brand: ld.brand.name,
                gtin: ld.gtin13,
                rating: ld.aggregateRating.ratingValue,
                description: ogDescription,
              });
            });

            metadataRecords = await runAndCollect(
              client,
              crawl,
              products,
              "j011-extraction-1",
              [seed(start, indexLabel)],
              httpSettings(provingGround),
            );
          },
        );

        await run.step("Extract the products the shop's script loads from its API", async () => {
          const start = await taskStartUrl(provingGround, "extraction/2");
          const crawl = new Crawl();
          const shopLabel = crawl.label("shop");
          const products = crawl.dataset("hidden-api-products", {
            schema: basicProductSchema,
          });

          crawl.handle(shopLabel, async (ctx) => {
            const collected: BasicProduct[] = [];
            let nextPath: string | null = "/api/products/1";
            while (nextPath !== null) {
              const response = await ctx.keptResponse(
                { kind: "glob", pattern: `**${nextPath}` },
                { timeout: 15_000 },
              );
              const page = hiddenApiPageSchema.parse(await response.json());
              collected.push(...page.products);
              nextPath = page.next;
            }
            await ctx.push(products, collected);
          });

          hiddenApiRecords = await runAndCollect(
            client,
            crawl,
            products,
            "j011-extraction-2",
            [seed(start, shopLabel)],
            browserApiSettings(provingGround),
          );
        });

        await run.step(
          "Crawl the product pages whose class names churn, and those whose layout changes, extracting the same fields from each",
          async () => {
            const churnStart = await taskStartUrl(provingGround, "extraction/3");
            const churnCrawl = new Crawl();
            const churnIndex = churnCrawl.label("index");
            const churnProduct = churnCrawl.label("product");
            const churnDataset = churnCrawl.dataset("churn-products", {
              schema: basicProductSchema,
            });

            churnCrawl.handle(churnIndex, async (ctx) => {
              await ctx.enqueueLinks(ctx.page.locator("main a[href^='/churn/']"), churnProduct);
            });

            churnCrawl.handle(churnProduct, async (ctx) => {
              const { values } = await ctx.page.read({
                name: { locator: { kind: "css", selector: "main h2" } },
                id: {
                  locator: {
                    kind: "xpath",
                    selector: "//div[span[1][normalize-space()='SKU']]/span[2]",
                  },
                },
                price: {
                  locator: {
                    kind: "xpath",
                    selector: "//div[span[1][normalize-space()='Price']]/span[2]",
                  },
                  match: { pattern: "\\$([0-9]+\\.[0-9]{2})" },
                },
              });
              await ctx.push(churnDataset, {
                id: requireStringField(values, "id"),
                name: requireStringField(values, "name"),
                price: requireStringField(values, "price"),
              });
            });

            churnRecords = await runAndCollect(
              client,
              churnCrawl,
              churnDataset,
              "j011-extraction-3",
              [seed(churnStart, churnIndex)],
              httpSettings(provingGround),
            );

            const variantsStart = await taskStartUrl(provingGround, "extraction/4");
            const variantsCrawl = new Crawl();
            const variantsIndex = variantsCrawl.label("index");
            const variantsProduct = variantsCrawl.label("product");
            const variantsDataset = variantsCrawl.dataset("variant-products", {
              schema: basicProductSchema,
            });

            variantsCrawl.handle(variantsIndex, async (ctx) => {
              await ctx.enqueueLinks(ctx.page.locator("ul.products a"), variantsProduct);
            });

            variantsCrawl.handle(variantsProduct, async (ctx) => {
              const { values } = await ctx.page.read({
                name: {
                  locator: { kind: "css", selector: "main h1" },
                  fallbacks: [
                    { kind: "css", selector: "main h2" },
                    { kind: "xpath", selector: "//tr[th[normalize-space()='Name']]/td" },
                    {
                      kind: "xpath",
                      selector: "//dt[normalize-space()='Name']/following-sibling::dd[1]",
                    },
                  ],
                },
                id: {
                  locator: { kind: "xpath", selector: "//tr[th[normalize-space()='SKU']]/td" },
                  fallbacks: [
                    {
                      kind: "xpath",
                      selector: "//dt[normalize-space()='SKU']/following-sibling::dd[1]",
                    },
                    { kind: "xpath", selector: "//p[starts-with(normalize-space(), 'SKU:')]" },
                  ],
                  match: { pattern: "(X-\\d+)" },
                },
                price: {
                  locator: { kind: "xpath", selector: "//tr[th[normalize-space()='Price']]/td" },
                  fallbacks: [
                    {
                      kind: "xpath",
                      selector: "//dt[normalize-space()='Price']/following-sibling::dd[1]",
                    },
                    { kind: "xpath", selector: "//p[starts-with(normalize-space(), 'Price:')]" },
                  ],
                  match: { pattern: "\\$([0-9]+\\.[0-9]{2})" },
                },
              });
              await ctx.push(variantsDataset, {
                id: requireStringField(values, "id"),
                name: requireStringField(values, "name"),
                price: requireStringField(values, "price"),
              });
            });

            variantRecords = await runAndCollect(
              client,
              variantsCrawl,
              variantsDataset,
              "j011-extraction-4",
              [seed(variantsStart, variantsIndex)],
              httpSettings(provingGround),
            );
          },
        );

        await run.step("Extract every product of the huge page", async () => {
          const start = await taskStartUrl(provingGround, "extraction/5");
          const crawl = new Crawl();
          const hugeLabel = crawl.label("huge");
          const products = crawl.dataset("huge-products", {
            schema: basicProductSchema,
          });

          crawl.handle(hugeLabel, async (ctx) => {
            const { values } = await ctx.page.read({
              products: {
                rows: { kind: "css", selector: "table.products tr.product" },
                fields: {
                  id: { locator: { kind: "xpath", selector: "." }, attribute: "data-id" },
                  name: { locator: { kind: "css", selector: "td.name" } },
                  price: {
                    locator: { kind: "css", selector: "td.price" },
                    match: { pattern: "\\$([0-9]+\\.[0-9]{2})" },
                  },
                },
              },
            });
            const rows = z.array(basicProductSchema).parse(values.products);
            for (let i = 0; i < rows.length; i += PUSH_CHUNK_SIZE) {
              await ctx.push(products, rows.slice(i, i + PUSH_CHUNK_SIZE));
            }
          });

          hugeRecords = await runAndCollect(
            client,
            crawl,
            products,
            "j011-extraction-5",
            [seed(start, hugeLabel)],
            httpSettings(provingGround),
          );
        });

        await run.step(
          "Crawl the product's regional pages, extracting each region's price as a plain decimal",
          async () => {
            const start = await taskStartUrl(provingGround, "extraction/6");
            const crawl = new Crawl();
            const regionalLabel = crawl.label("regional");
            const products = crawl.dataset("regional-products", {
              schema: regionalProductSchema,
            });

            crawl.handle(regionalLabel, async (ctx) => {
              const { metadata } = await ctx.page.formats({ metadata: true });
              const language = metadata?.lang;
              if (language === undefined || language === null || language.length === 0) {
                throw new Error(`missing html lang attribute on ${ctx.request.url}`);
              }

              const { values } = await ctx.page.read({
                alternates: {
                  list: {
                    locator: { kind: "css", selector: "link[rel='alternate'][href]" },
                    attribute: "href",
                  },
                },
                currency: {
                  locator: { kind: "css", selector: "meta[itemprop='priceCurrency']" },
                  attribute: "content",
                },
                price: {
                  locator: { kind: "css", selector: "span.price" },
                  transform: { kind: "number", locale: language },
                },
              });

              for (const alternateUrl of stringListField(values, "alternates")) {
                await ctx.enqueue(alternateUrl, regionalLabel);
              }

              const regionId = new URL(ctx.request.url).pathname
                .split("/")
                .find((segment) => segment.length > 0);
              if (regionId === undefined) {
                throw new Error(`regional URL had no region segment: ${ctx.request.url}`);
              }
              const currency = requireStringField(values, "currency");
              const amount = requireNumberField(values, "price");
              const price = amount.toFixed(currencyDecimals(currency));

              await ctx.push(products, {
                id: regionId,
                language,
                currency,
                price,
              });
            });

            regionalRecords = await runAndCollect(
              client,
              crawl,
              products,
              "j011-extraction-6",
              [seed(start, regionalLabel)],
              httpSettings(provingGround),
            );
          },
        );
      } finally {
        await foxhound?.close();
      }

      await run.expectTask("The oracle verifies the Records of the pages with metadata", {
        records: metadataRecords,
      });

      await run.expectTask(
        "The oracle verifies the Records of the products the hidden API serves",
        {
          records: hiddenApiRecords,
        },
      );

      await run.expectTask("The oracle verifies the Records of the pages whose class names churn", {
        records: churnRecords,
      });

      await run.expectTask("The oracle verifies the Records of the pages whose layout changes", {
        records: variantRecords,
      });

      await run.expectTask("The oracle verifies the Records of the huge page", {
        records: hugeRecords,
      });

      await run.expectTask("The oracle verifies the Records of the regional pages", {
        records: regionalRecords,
      });
    },
    { browser: true },
  ),
);

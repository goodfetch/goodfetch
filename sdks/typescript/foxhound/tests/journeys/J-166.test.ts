// J-166, "Crawl two kinds of page into a typed, keyed Dataset and read why each
// failed or was skipped", on the `sdk-typescript` surface (golden scenario 05;
// ADRs 0063, 0075, 0082, 0093, 0102, 0103, 0116, 0117, 0120; spec #582, ticket #1041).
import { mkdir, mkdtemp, readdir, readFile, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";

import {
  Crawl,
  Foxhound,
  PathNotWritableError,
  PayloadInvalidError,
  seed,
  type CrawlRequestOutcome,
  type CrawlRun,
  type CrawlSettings,
  type DatasetRecord,
} from "@goodfetch/foxhound";
import {
  journey,
  provingGroundUrl,
  test,
  type ProvingGroundDescription,
} from "@goodfetch/test-support";
import { expect } from "vitest";
import { z } from "zod";

const CATALOG_HOST = "catalog.test";
const STATUSES_HOST = "statuses.test";
const EDGE_HOST = "fetch-edge.test";
const RUN_ID = "catalog-dataset-scenario-05";
const NOTHING_RUN_ID = "catalog-dataset-scenario-05-nothing";

const ListingPayloadSchema = z.object({
  category: z.string().min(1),
  page: z.number().int().min(1),
});

const ProductPayloadSchema = z.object({
  category: z.string().min(1),
  page: z.number().int().min(1),
});

const ProductRecordSchema = z.object({
  id: z.string().min(1),
  name: z.string().min(1),
  price: z.string().min(1),
  category: z.string().min(1),
});

type ProductRecord = z.infer<typeof ProductRecordSchema>;

function settingsFor(provingGround: ProvingGroundDescription): CrawlSettings {
  const resolve: Record<string, readonly string[]> = {};
  for (const [host, address] of Object.entries(provingGround.resolve)) {
    resolve[host] = [address];
  }
  return {
    fetch: { tier: "http" },
    politeness: {
      domain: { concurrency: 1, delay: 0 },
      backoff: { enabled: true },
    },
    crawl: {
      handler: { concurrency: 2 },
      retry: { max: 1 },
    },
    network: { resolve },
    egress: { privateRanges: Object.keys(resolve) },
  };
}

function nonEmptyString(value: unknown): string | undefined {
  if (typeof value !== "string") return undefined;
  const trimmed = value.trim();
  return trimmed.length > 0 ? trimmed : undefined;
}

test(
  "J-166@sdk-typescript",
  {
    tags: ["hermetic", "J-166", "sdk-typescript"],
  },
  journey(async (run) => {
    const provingGround = run.provingGround;
    if (provingGround === undefined) {
      throw new Error("J-166 requires a Proving ground");
    }

    const crawl = new Crawl();
    const listingLabel = crawl.label("listing", { payload: ListingPayloadSchema });
    const productLabel = crawl.label("product", { payload: ProductPayloadSchema });
    const backoffLabel = crawl.label("backoff");
    const products = crawl.dataset("products", {
      schema: ProductRecordSchema,
      key: ["id"],
    });

    let addedLinks = 0;
    let duplicateReason: string | undefined;
    let offsiteReason: string | undefined;
    let badPayloadRefused = false;

    crawl.handle(listingLabel, async (context) => {
      const payload = context.request.payload;
      const enqueued = await context.enqueueLinks(
        context.page.locator("li.product a"),
        productLabel,
        () => ({ category: payload.category, page: payload.page }),
      );
      addedLinks = enqueued.links.filter((entry) => entry.kind === "added").length;

      const validPayload = { category: payload.category, page: payload.page };
      const duplicate = await context.enqueue("/products/P-0001", productLabel, validPayload);
      if (duplicate.kind === "not_added") {
        duplicateReason = duplicate.reason;
      }

      const offsite = await context.enqueue(
        "http://elsewhere.test/products/P-0001",
        productLabel,
        validPayload,
      );
      if (offsite.kind === "not_added") {
        offsiteReason = offsite.reason;
      }

      const badPayloadError: unknown = await context
        .enqueue("/products/P-0002", productLabel, { category: "", page: 0 })
        .catch((error: unknown) => error);
      badPayloadRefused = badPayloadError instanceof PayloadInvalidError;

      // Enqueue a 404 product page and a listing page under `product`
      // so the product handler skips it for missing fields.
      await context.enqueue("/products/P-9999", productLabel, validPayload);
      await context.enqueue("/catalog/2", productLabel, validPayload);
    });

    crawl.handle(productLabel, async (context) => {
      const { values } = await context.page.read({
        id: { locator: { kind: "css", selector: "span.id" } },
        name: { locator: { kind: "css", selector: "h1.name" } },
        price: {
          locator: { kind: "css", selector: "span.price" },
          attribute: "data-price",
        },
      });
      const id = nonEmptyString(values.id);
      const name = nonEmptyString(values.name);
      const price = nonEmptyString(values.price);
      if (id === undefined || name === undefined || price === undefined) {
        context.skip("missing required product field");
      }
      await context.push(products, {
        id,
        name,
        price,
        category: context.request.payload.category,
      });
    });

    crawl.handle(backoffLabel, () => {});

    const listingUrl = provingGroundUrl(provingGround, CATALOG_HOST, "/catalog/1");
    const url404 = provingGroundUrl(provingGround, CATALOG_HOST, "/products/P-9999");
    const url500 = provingGroundUrl(provingGround, STATUSES_HOST, "/errors/500");
    const urlMissingField = provingGroundUrl(provingGround, CATALOG_HOST, "/catalog/2");
    const url429 = provingGroundUrl(provingGround, EDGE_HOST, "/retry-after/429/seconds");
    const urlAfter429 = provingGroundUrl(provingGround, EDGE_HOST, "/after-429");

    let foxhound: Foxhound | undefined;
    let crawlRun: CrawlRun | undefined;
    let records: DatasetRecord<ProductRecord>[] = [];
    let outcomes: CrawlRequestOutcome[] = [];
    let sawBackoff = false;
    let exportedRecords: ProductRecord[] = [];
    let unwritableError: unknown;
    let partialFiles: string[] = [];
    let nothingDone: Awaited<ReturnType<CrawlRun["finish"]>>["nothingDone"];
    let outDir: string | undefined;

    try {
      await run.step(
        "Crawl Proving ground catalog listing and product pages into a typed, keyed Dataset while exercising 404, 500, 429 backoff, missing-field skip, invalid Payload, off-site link and duplicate checks",
        async () => {
          // oxlint-disable-next-line no-restricted-properties -- Foxhound.connect is the SDK entry point.
          foxhound = await Foxhound.connect({ env: run.env });
          crawlRun = await foxhound.startCrawl(crawl, {
            runId: RUN_ID,
            seeds: [
              seed(listingUrl, listingLabel, { category: "catalog", page: 1 }),
              seed(url500, productLabel, { category: "catalog", page: 1 }),
              seed(url429, backoffLabel),
              seed(urlAfter429, backoffLabel),
            ],
            settings: settingsFor(provingGround),
          });
          for await (const step of crawlRun.progress()) {
            const group = step.waiting?.find((g) => g.reason === "backoff");
            if (
              group !== undefined &&
              group.domains.some((d) => d.domain === EDGE_HOST && d.nextAdmittedAt instanceof Date)
            ) {
              sawBackoff = true;
            }
          }
          const report = await crawlRun.finish();
          expect(report.lifecycle).toBe("finished");

          const committed: DatasetRecord<ProductRecord>[] = [];
          for await (const record of crawlRun.records(products)) {
            committed.push(record);
          }
          records = committed;

          const ended: CrawlRequestOutcome[] = [];
          for await (const outcome of crawlRun.outcomes()) {
            ended.push(outcome);
          }
          outcomes = ended;
        },
      );

      await run.step(
        "Export the Dataset to a valid file and attempt to save it to an unwritable path",
        async () => {
          if (crawlRun === undefined) throw new Error("crawl not started");
          outDir = await mkdtemp(join(tmpdir(), "goodfetch-j166-"));
          const jsonPath = join(outDir, "products.json");
          const dirTarget = join(outDir, "unwritable-dir");
          await mkdir(dirTarget, { recursive: true });

          const exported = await crawlRun.export(products, { format: "json" });
          const saved = await exported.saveAs(jsonPath);
          expect(saved.sha256).toBe(exported.sha256);
          expect(saved.size).toBe(exported.size);

          const rawText = await readFile(jsonPath, "utf8");
          exportedRecords = ProductRecordSchema.array().parse(JSON.parse(rawText));

          unwritableError = await exported.saveAs(dirTarget).catch((error: unknown) => error);
          const entries = await readdir(outDir);
          partialFiles = entries.filter((name) => name.includes(".partial"));
        },
      );

      await run.step("Run a crawl whose seed cannot be handled and read its report", async () => {
        if (foxhound === undefined) throw new Error("foxhound not connected");
        const emptyCrawl = new Crawl();
        const page = emptyCrawl.label("page");
        emptyCrawl.handle(page, () => {});
        const emptyRun = await foxhound.startCrawl(emptyCrawl, {
          runId: NOTHING_RUN_ID,
          seeds: [seed("ftp://catalog.test/catalog/1", page)],
          settings: settingsFor(provingGround),
        });
        const report = await emptyRun.finish();
        nothingDone = report.nothingDone;
      });

      await run.check(
        "All catalog listing products commit once into the typed, keyed Dataset with the duplicate link answered `duplicate` and producing a single Record",
        () => {
          expect(addedLinks).toBe(10);
          expect(duplicateReason).toBe("duplicate");
          expect(records).toHaveLength(10);
          const ids = records.map((record) => record.value.id);
          expect(ids.filter((id) => id === "P-0001")).toHaveLength(1);
          for (let i = 1; i <= 10; i += 1) {
            expect(ids).toContain(`P-${String(i).padStart(4, "0")}`);
          }
          expect(records.every((record) => record.value.category === "catalog")).toBe(true);
        },
      );

      await run.check(
        "The 404 page fails at once with `response_not_ok`, and the 500 page fails after its retries with `response_unavailable`",
        () => {
          const outcome404 = outcomes.find((o) => o.request.url === url404);
          const err404 = outcome404?.kind === "failed" ? outcome404.error : undefined;
          expect([outcome404?.attempts, err404?.code, err404?.details.status]).toEqual([
            1,
            "response_not_ok",
            404,
          ]);

          const outcome500 = outcomes.find((o) => o.request.url === url500);
          const err500 = outcome500?.kind === "failed" ? outcome500.error : undefined;
          expect([outcome500?.attempts, err500?.code, err500?.details.status]).toEqual([
            2,
            "response_unavailable",
            500,
          ]);
        },
      );

      await run.check(
        "The 429 page backs off its domain with `progress().waiting` naming `backoff`",
        () => {
          expect(sawBackoff).toBe(true);
        },
      );

      await run.check(
        "The missing-field page ends `skipped` with reason `handler`, the bad Payload is refused with `payload_invalid` at enqueue, and the off-site link is answered `out_of_scope`",
        () => {
          const outcomeMissing = outcomes.find((o) => o.request.url === urlMissingField);
          const skipReason = outcomeMissing?.kind === "skipped" ? outcomeMissing.reason : undefined;
          expect([skipReason, badPayloadRefused, offsiteReason]).toEqual([
            "handler",
            true,
            "out_of_scope",
          ]);
        },
      );

      await run.check(
        "Export writes the Dataset whole to a valid path, and an unwritable Export path raises `path_not_writable` leaving no partial file",
        () => {
          expect(exportedRecords).toEqual(records.map((record) => record.value));
          const retryable =
            unwritableError instanceof PathNotWritableError ? unwritableError.retryable : undefined;
          expect([unwritableError instanceof PathNotWritableError, retryable]).toEqual([
            true,
            false,
          ]);
          expect(partialFiles).toEqual([]);
        },
      );

      await run.check("The crawl of nothing reports `nothingDone`", () => {
        expect(nothingDone).toEqual({
          reason: "no_seed_handled",
          seeds: [{ reason: "unsupported_scheme", count: 1 }],
        });
      });
    } finally {
      if (outDir !== undefined) {
        await rm(outDir, { recursive: true, force: true });
      }
      if (foxhound !== undefined) {
        await foxhound.close();
      }
    }
  }),
);

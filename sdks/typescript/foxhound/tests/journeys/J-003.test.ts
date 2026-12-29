// J-003, "Crawl a JavaScript-rendered site with browser rendering, with
// screenshots and a PDF of each page", on the `sdk-typescript` surface
// (ADRs 0063, 0069 and 0085): crawls the Proving ground's `rendered/1`
// infinite feed with browser rendering, scrolls the feed to its end so all
// 24 AJAX items load, reads each item's `name` from its open shadow root, its
// `price` loaded by AJAX, and its `description` from its same-origin iframe,
// keeps a PNG screenshot and a PDF of every rendered page, exports the Dataset
// as JSON through `@goodfetch/foxhound`, and verifies the Records with the
// oracle.
//
// Covers: row:SA-05, row:CO-15, row:CO-20, row:CO-21, row:SA-09
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import {
  Crawl,
  Foxhound,
  seed,
  type CrawlRequestOutcome,
  type CrawlRun,
  type CrawlSettings,
  type Page,
} from "@goodfetch/foxhound";
import {
  journey,
  provingGroundObservations,
  taskStartUrl,
  test,
  type ProvingGroundDescription,
} from "@goodfetch/test-support";
import { expect } from "vitest";
import { z } from "zod";

const RUN_ID = "rendered-feed-ts";
const TASK = "rendered/1";
/** 1 feed page + 24 item pages. */
const EXPECTED_PAGES = 25;

const PNG_MAGIC = Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);
const PDF_MAGIC = Buffer.from("%PDF-", "ascii");

const itemRecordSchema = z.object({
  id: z.string().min(1),
  name: z.string().min(1),
  price: z.string().min(1),
  description: z.string().min(1),
});

type ItemRecord = z.infer<typeof itemRecordSchema>;

interface CapturedArtifacts {
  readonly png: Buffer;
  readonly pdf: Buffer;
}

interface ArtifactFiles {
  readonly pngPath: string;
  readonly pdfPath: string;
}

function settingsFor(provingGround: ProvingGroundDescription): CrawlSettings {
  const resolve: Record<string, readonly string[]> = {};
  for (const [host, address] of Object.entries(provingGround.resolve)) {
    resolve[host] = [address];
  }
  return {
    fetch: { tier: "browser" },
    browser: { viewport: { width: 1280, height: 800 } },
    politeness: { domain: { delay: 0, concurrency: 2 } },
    crawl: { handler: { concurrency: 2 }, retry: { max: 0 } },
    network: { resolve },
    egress: { privateRanges: Object.keys(resolve) },
  };
}

function isReadonlyArray(value: unknown): value is readonly unknown[] {
  return Array.isArray(value);
}

function stringField(value: unknown, key: string): string | undefined {
  if (typeof value !== "object" || value === null || isReadonlyArray(value)) {
    return undefined;
  }
  const field = Reflect.get(value, key);
  return typeof field === "string" ? field : undefined;
}

async function captureArtifacts(page: Page): Promise<CapturedArtifacts> {
  const cdp = await page.newCDPSession();
  try {
    const pngResult = await cdp.send("Page.captureScreenshot", { format: "png" });
    const pdfResult = await cdp.send("Page.printToPDF", {});
    const pngData = stringField(pngResult, "data");
    const pdfData = stringField(pdfResult, "data");
    if (pngData === undefined || pngData.length === 0) {
      throw new Error("Page.captureScreenshot returned no base64 data");
    }
    if (pdfData === undefined || pdfData.length === 0) {
      throw new Error("Page.printToPDF returned no base64 data");
    }
    return {
      png: Buffer.from(pngData, "base64"),
      pdf: Buffer.from(pdfData, "base64"),
    };
  } finally {
    await cdp.close();
  }
}

function requireNonEmptyString(value: unknown, label: string): string {
  if (typeof value !== "string" || value.length === 0) {
    throw new Error(`${label} was empty or not a string: ${JSON.stringify(value)}`);
  }
  return value;
}

test(
  "J-003@sdk-typescript",
  {
    tags: [
      "browser",
      "J-003",
      "sdk-typescript",
      "row:SA-05",
      "row:CO-15",
      "row:CO-20",
      "row:CO-21",
      "row:SA-09",
    ],
  },
  journey(
    async (run) => {
      const provingGround = run.provingGround;
      if (provingGround === undefined) {
        throw new Error("J-003 requires a Proving ground");
      }

      const artifactsDir = join(run.testEnv.folder, "artifacts");
      mkdirSync(artifactsDir, { recursive: true });
      const artifactFiles = new Map<string, ArtifactFiles>();

      const crawl = new Crawl();
      const feedLabel = crawl.label("feed");
      const itemLabel = crawl.label("item");
      const itemsDataset = crawl.dataset("items", { schema: itemRecordSchema });

      const savePageArtifacts = (name: string, captured: CapturedArtifacts): void => {
        const pngPath = join(artifactsDir, `${name}.png`);
        const pdfPath = join(artifactsDir, `${name}.pdf`);
        writeFileSync(pngPath, captured.png);
        writeFileSync(pdfPath, captured.pdf);
        artifactFiles.set(name, { pngPath, pdfPath });
      };

      crawl.handle(feedLabel, async (ctx) => {
        await ctx.page.locator("li.item").waitForCount({ min: 1 });
        const collected = await ctx.page.locator("li.item").scrollCollect(
          `(el) => {
            const id = el.dataset.id;
            const link = el.querySelector('a');
            if (!id || !link) return null;
            return { key: id, value: link.href };
          }`,
        );
        if (collected.ended !== "end_of_list") {
          throw new Error(`expected scrollCollect to reach end_of_list, got ${collected.ended}`);
        }
        for (const row of collected.rows) {
          const itemUrl = requireNonEmptyString(row, "scrollCollect row URL");
          await ctx.enqueue(itemUrl, itemLabel);
        }
        savePageArtifacts("feed", await captureArtifacts(ctx.page));
      });

      crawl.handle(itemLabel, async (ctx) => {
        const segments = new URL(ctx.request.url).pathname
          .split("/")
          .filter((part) => part.length > 0);
        const id = segments.at(-1);
        if (id === undefined) {
          throw new Error(`item URL had no ID segment: ${ctx.request.url}`);
        }

        // Wait for `<item-card>` open shadow root `h1.name`, AJAX `.price[data-price]`,
        // and same-origin iframe `.description` to finish rendering.
        await ctx.page.locator("h1.name").waitFor();
        await ctx.page.locator(".price[data-price]").waitFor();
        await ctx.page.waitForFunction(
          `() => {
            const desc = document.querySelector('iframe.details')?.contentDocument?.querySelector('.description')?.textContent;
            return Boolean(desc && desc.length > 0);
          }`,
        );

        const name = requireNonEmptyString(
          await ctx.page.locator("h1.name").evaluateAll("(els) => els[0]?.textContent ?? ''"),
          "shadow root h1.name",
        );
        const price = requireNonEmptyString(
          await ctx.page.locator(".price").evaluateAll("(els) => els[0]?.dataset.price ?? ''"),
          ".price[data-price]",
        );
        const description = requireNonEmptyString(
          await ctx.page.evaluate(
            "() => document.querySelector('iframe.details')?.contentDocument?.querySelector('.description')?.textContent ?? ''",
          ),
          "iframe .description",
        );

        await ctx.push(itemsDataset, { id, name, price, description });
        savePageArtifacts(id, await captureArtifacts(ctx.page));
      });

      let foxhound: Foxhound | undefined;
      let crawlRun: CrawlRun | undefined;
      let exportedRecords: ItemRecord[] = [];

      try {
        await run.step(
          "Crawl the feed with browser rendering, scrolling each page to its end, keeping a screenshot and a PDF of each page",
          async () => {
            const start = await taskStartUrl(provingGround, TASK);
            foxhound = await Foxhound.connect({ env: run.env });
            crawlRun = await foxhound.startCrawl(crawl, {
              runId: RUN_ID,
              seeds: [seed(start, feedLabel)],
              settings: settingsFor(provingGround),
            });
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

            // Headless non-stealth pool pages stay visible while suppressing
            // Chromium's implicit `/favicon.ico` probes in interception (#2100).
            const observed = (await provingGroundObservations(provingGround)).requests;
            expect(observed.length).toBeGreaterThan(0);
            const faviconHits = observed
              .filter((req) => req.target === "/favicon.ico")
              .map((req) => `${req.host}${req.target}`);
            expect(faviconHits).toEqual([]);
          },
        );

        await run.step("Export the crawl's Dataset", async () => {
          if (crawlRun === undefined) {
            throw new Error("crawl not started");
          }
          const exported = await crawlRun.export(itemsDataset, { format: "json" });
          const outPath = join(run.testEnv.folder, "items.json");
          await exported.saveAs(outPath);
          const raw: unknown = JSON.parse(readFileSync(outPath, "utf8"));
          exportedRecords = z.array(itemRecordSchema).parse(raw);
          expect(exportedRecords).toHaveLength(exported.records);
        });
      } finally {
        await crawlRun?.close();
        await foxhound?.close();
      }

      await run.expectTask("The oracle verifies the crawl's Records", {
        records: exportedRecords,
      });

      await run.check("Each page the crawl rendered has its screenshot and its PDF", () => {
        expect(artifactFiles.size).toBe(EXPECTED_PAGES);
        for (const [name, files] of artifactFiles) {
          const png = readFileSync(files.pngPath);
          const pdf = readFileSync(files.pdfPath);
          expect(png.subarray(0, PNG_MAGIC.length).equals(PNG_MAGIC), `${name}.png PNG magic`).toBe(
            true,
          );
          expect(pdf.subarray(0, PDF_MAGIC.length).equals(PDF_MAGIC), `${name}.pdf PDF magic`).toBe(
            true,
          );
        }
      });
    },
    { browser: true },
  ),
);

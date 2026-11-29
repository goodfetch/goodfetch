// J-012, "Move a Checkpoint to another Goodfetch home and finish the run
// there", on the `sdk-typescript` surface (ADRs 0003, 0063, 0066 and 0094;
// spec #610, ticket #1511): starts a code-free crawl through `@goodfetch/foxhound`
// whose program declares the catalog/3 order as an Effect, migrates the crawl
// partway to a Checkpoint, copies the Checkpoint to a second Goodfetch home,
// resumes from that Checkpoint on a second engine in the second home, confirms
// the Effect journal answers the order without placing it again, and verifies
// every Record of catalog/1 once.
//
// Covers: story:3-34, row:RT-10, operation:run.migrate, operation:run.resume, operation:effect.open
import { copyFileSync, mkdirSync, rmSync } from "node:fs";
import { request as httpRequest } from "node:http";
import { join } from "node:path";
import {
  Crawl,
  Foxhound,
  type CrawlExtraction,
  type CrawlRun,
  type CrawlSettings,
} from "@goodfetch/foxhound";
import {
  journey,
  taskStartUrl,
  test,
  type ProvingGroundDescription,
} from "@goodfetch/test-support";
import { expect } from "vitest";

const RUN_ID = "moved";
const ORDER_KEY = "order";
const CATALOG_TASK = "catalog/1";
const ORDER_TASK = "catalog/3";

interface CommittedRecord {
  readonly number: number;
  readonly url: string;
  readonly value: Readonly<Record<string, unknown>>;
}

function crawlSettings(provingGround: ProvingGroundDescription): CrawlSettings {
  const resolve: Record<string, readonly string[]> = {};
  for (const [host, address] of Object.entries(provingGround.resolve)) {
    resolve[host] = [address];
  }
  return {
    fetch: { tier: "http" },
    politeness: { domain: { delay: 50 } },
    network: { resolve },
    egress: { privateRanges: Object.keys(resolve) },
  };
}

function catalogExtraction(): CrawlExtraction {
  return {
    formats: {},
    follow: "scope",
    fields: {
      id: { locator: { kind: "css", selector: "article.product .id" } },
      name: { locator: { kind: "css", selector: "article.product .name" } },
      price: {
        locator: { kind: "css", selector: "article.product .price" },
        attribute: "data-price",
      },
    },
  };
}

function placeOrder(address: string, orderFormUrl: string): Promise<number> {
  const parsed = new URL(orderFormUrl);
  const product = parsed.pathname.split("/").find((segment) => segment.startsWith("P-"));
  if (product === undefined) {
    throw new Error(`order form URL ${orderFormUrl} does not name a product`);
  }
  const body = `product=${product}`;
  const [host, portText] = address.split(":");
  const port = Number(portText);
  return new Promise((resolve, reject) => {
    const req = httpRequest(
      {
        hostname: host,
        port,
        path: "/orders",
        method: "POST",
        headers: {
          Host: parsed.host,
          "Content-Type": "application/x-www-form-urlencoded",
          "Content-Length": Buffer.byteLength(body),
          Connection: "close",
        },
      },
      (res) => {
        res.resume();
        res.on("end", () => {
          resolve(res.statusCode ?? 0);
        });
      },
    );
    req.on("error", reject);
    req.end(body);
  });
}

function countOrders(address: string): Promise<number> {
  const [host, portText] = address.split(":");
  const port = Number(portText);
  return new Promise((resolve, reject) => {
    const req = httpRequest(
      {
        hostname: host,
        port,
        path: "/observations",
        method: "GET",
      },
      (res) => {
        let body = "";
        res.setEncoding("utf8");
        res.on("data", (chunk: string) => {
          body += chunk;
        });
        res.on("end", () => {
          const parsed: unknown = JSON.parse(body);
          if (typeof parsed !== "object" || parsed === null) {
            resolve(0);
            return;
          }
          const effects = Reflect.get(parsed, "effects");
          if (!Array.isArray(effects)) {
            resolve(0);
            return;
          }
          const matched = effects.filter(
            (effect: unknown) =>
              typeof effect === "object" &&
              effect !== null &&
              Reflect.get(effect, "task") === ORDER_TASK,
          );
          resolve(matched.length);
        });
      },
    );
    req.on("error", reject);
    req.end();
  });
}

function asRecord(value: unknown, label: string): Readonly<Record<string, unknown>> {
  if (typeof value !== "object" || value === null) {
    throw new TypeError(`expected object from ${label}`);
  }
  const out: Record<string, unknown> = {};
  for (const [key, entry] of Object.entries(value)) {
    out[key] = entry;
  }
  return out;
}

async function orderOnce(
  foxhound: Foxhound,
  provingGround: ProvingGroundDescription,
): Promise<Readonly<Record<string, unknown>>> {
  const opened = asRecord(
    await foxhound.call("effect.open", {
      run_id: RUN_ID,
      key: ORDER_KEY,
    }),
    "effect.open",
  );
  if (opened["answer"] === "perform") {
    const entry = opened["entry"];
    if (typeof entry !== "number" && typeof entry !== "string") {
      throw new TypeError("expected effect entry id from effect.open");
    }
    const orderForm = await taskStartUrl(provingGround, ORDER_TASK);
    const status = await placeOrder(provingGround.address, orderForm);
    await foxhound.call("effect.close", {
      run_id: RUN_ID,
      entry,
      outcome: { ended: "returned", output: { status } },
    });
  }
  return opened;
}

function extractProducts(records: readonly CommittedRecord[]): ReadonlyArray<{
  readonly id: string;
  readonly name: string;
  readonly price: string;
}> {
  const out: Array<{ readonly id: string; readonly name: string; readonly price: string }> = [];
  for (const record of records) {
    const id = record.value["id"];
    const name = record.value["name"];
    const price = record.value["price"];
    if (typeof id === "string" && typeof name === "string" && typeof price === "string") {
      out.push({ id, name, price });
    }
  }
  return out;
}

test(
  "J-012@sdk-typescript",
  {
    tags: [
      "J-012",
      "sdk-typescript",
      "story:3-34",
      "row:RT-10",
      "operation:run.migrate",
      "operation:run.resume",
      "operation:effect.open",
    ],
  },
  journey(async (run) => {
    const provingGround = run.provingGround;
    if (provingGround === undefined) {
      throw new Error("J-012 requires a Proving ground");
    }
    const home = run.env.GOODFETCH_HOME;
    if (home === undefined) {
      throw new Error("GOODFETCH_HOME must be set");
    }

    const schemaCrawl = new Crawl();
    const pages = schemaCrawl.dataset<Record<string, unknown>>("pages");

    const checkpointPath = join(run.testEnv.folder, "moved.sqlite");
    const secondHome = join(run.testEnv.folder, "second-home");
    const carriedPath = join(secondHome, "moved.sqlite");

    let firstClient: Foxhound | undefined;
    let firstRun: CrawlRun | undefined;
    let secondClient: Foxhound | undefined;
    let secondRun: CrawlRun | undefined;
    let placed: Readonly<Record<string, unknown>> = {};
    let migrated: Readonly<Record<string, unknown>> = {};
    let atMigration: CommittedRecord[] = [];
    let startedAs = "";
    let declaredAgain: Readonly<Record<string, unknown>> = {};
    let finishedLifecycle = "";
    let committed: CommittedRecord[] = [];

    try {
      await run.step(
        "Start a run that orders the product of the catalog's order page once, then crawls the catalog",
        async () => {
          const start = await taskStartUrl(provingGround, CATALOG_TASK);
          // oxlint-disable-next-line no-restricted-properties -- Foxhound.connect is the SDK entry point.
          firstClient = await Foxhound.connect({ env: run.env });
          firstRun = await firstClient.startCrawl(
            { extraction: catalogExtraction() },
            {
              runId: RUN_ID,
              seeds: [{ url: start, label: "page" }],
              settings: crawlSettings(provingGround),
            },
          );
          placed = await orderOnce(firstClient, provingGround);
        },
      );

      await run.step(
        "Stop the run once the order is placed and part of the catalog is crawled",
        async () => {
          if (firstClient === undefined || firstRun === undefined) {
            throw new Error("first run not started");
          }
          for await (const first of firstRun.records(pages)) {
            void first;
            break;
          }
          migrated = asRecord(
            await firstClient.call("run.migrate", {
              run_id: RUN_ID,
              location: checkpointPath,
            }),
            "run.migrate",
          );
          const partial: CommittedRecord[] = [];
          for await (const rec of firstRun.records(pages)) {
            partial.push({ number: rec.number, url: rec.url, value: rec.value });
          }
          atMigration = partial;
          await firstRun.close();
          firstRun = undefined;
          await firstClient.close();
          firstClient = undefined;
        },
      );

      await run.step("Take the run's Checkpoint to a second Goodfetch home", () => {
        mkdirSync(secondHome, { recursive: true });
        copyFileSync(checkpointPath, carriedPath);
      });

      await run.step(
        "Resume the run from its Checkpoint in the second home and let it finish",
        async () => {
          const start = await taskStartUrl(provingGround, CATALOG_TASK);
          const secondEnv: Record<string, string> = {
            ...run.env,
            GOODFETCH_HOME: secondHome,
          };
          // oxlint-disable-next-line no-restricted-properties -- Foxhound.connect is the SDK entry point.
          secondClient = await Foxhound.connect({ env: secondEnv });
          secondRun = await secondClient.startCrawl(
            { extraction: catalogExtraction() },
            {
              runId: RUN_ID,
              seeds: [{ url: start, label: "page" }],
              checkpoint: carriedPath,
              settings: crawlSettings(provingGround),
            },
          );
          startedAs = secondRun.startedAs();
          declaredAgain = await orderOnce(secondClient, provingGround);
          const report = await secondRun.finish();
          finishedLifecycle = report.lifecycle;
          const all: CommittedRecord[] = [];
          for await (const rec of secondRun.records(pages)) {
            all.push({ number: rec.number, url: rec.url, value: rec.value });
          }
          committed = all;
          await secondRun.close();
          secondRun = undefined;
          await secondClient.close();
          secondClient = undefined;
        },
      );

      await run.check(
        "The resumed run checked the order its Effect journal holds instead of placing it again",
        async () => {
          const orderCount = await countOrders(provingGround.address);
          const stopReason = migrated["stop_reason"];
          const stopKind =
            typeof stopReason === "object" && stopReason !== null
              ? Reflect.get(stopReason, "kind")
              : undefined;
          expect(orderCount).toBe(1);
          expect(placed["answer"]).toBe("perform");
          expect(stopKind).toBe("migrate");
          expect(startedAs).toBe("resumed");
          expect(declaredAgain["answer"]).toBe("journal");
          expect(declaredAgain["output"]).toEqual({ status: 200 });
          expect(finishedLifecycle).toBe("finished");
        },
      );

      await run.expectTask("The oracle verifies the order was placed once", { records: [] });

      await run.check("No Record is in the run's Dataset twice", () => {
        const urls = new Set(committed.map((r) => r.url));
        const numbers = committed.map((r) => r.number);
        const expectedNumbers = Array.from({ length: committed.length }, (_, i) => i + 1);
        expect(atMigration.length).toBeGreaterThan(0);
        expect(atMigration.length).toBeLessThan(committed.length);
        expect(committed.slice(0, atMigration.length)).toEqual(atMigration);
        expect(urls.size).toBe(committed.length);
        expect(numbers).toEqual(expectedNumbers);
      });

      await run.expectTask("The oracle verifies the run's Records", {
        records: extractProducts(committed),
      });
    } finally {
      await secondRun?.close();
      await secondClient?.close();
      await firstRun?.close();
      await firstClient?.close();
      rmSync(secondHome, { recursive: true, force: true });
    }
  }),
);

// `ctx.run` on an Attached engine of Foxhound's executable of the same
// commit (ADR 0069), crawling the Proving ground's `catalog` family: it
// reaches the crawl's Key-value store bound to the attempt, so a write
// through it commits with the attempt's Records and enqueues or is
// discarded with them, while a write through the program's own Run value,
// captured by the handler, commits at once, on every attempt that runs it
// (ADRs 0093 and 0103). Its reads of Records and rejections end at what
// had committed.
import { readdir } from "node:fs/promises";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import {
  Crawl,
  DatasetGapError,
  Foxhound,
  ProgramError,
  RecordInvalidError,
  seed,
  type CrawlRun,
  type DatasetRecord,
} from "@goodfetch/foxhound";
import { judgeTask, taskStartUrl, test } from "@goodfetch/test-support";
import { describe, expect } from "vitest";
import { crawlListing, type Product } from "./programs/catalog.ts";

/** The settings every crawl here runs with: its pages over `http`, one handler call at a time, a failed handler retried. */
const settings = {
  fetch: { tier: "http" },
  crawl: { handler: { concurrency: 1 }, retry: { handlerFailed: true } },
} as const;

/** What the `number`th attempt sees of its own writes and of its captured Run's, having first found `found`. */
function sees(number: number, found: unknown[]): unknown {
  return {
    found,
    throughAttempt: [number, { content: new Uint8Array([number]), contentType: "image/png" }],
    throughProgram: [null, null, number],
    deleted: [true, null],
  };
}

async function findRunSqlite(home: string, runId: string): Promise<string> {
  const entries = await readdir(home);
  for (const entry of entries) {
    const runs = await readdir(join(home, entry, "runs")).catch(() => [] as string[]);
    if (runs.includes(runId)) return join(home, entry, "runs", runId, "run.sqlite");
  }
  const directRuns = await readdir(join(home, "runs")).catch(() => [] as string[]);
  if (directRuns.includes(runId)) return join(home, "runs", runId, "run.sqlite");
  throw new Error(`run.sqlite for ${runId} not found under ${home}`);
}

function eraseCommittedRecord(runSqlite: string, dataset: string, number: number): void {
  const db = new DatabaseSync(runSqlite);
  try {
    db.exec("PRAGMA busy_timeout = 5000");
    db.prepare("DELETE FROM records WHERE dataset = ? AND number = ?").run(dataset, number);
  } finally {
    db.close();
  }
}

describe("a handler's `ctx.run` on an Attached engine", { tags: ["browser"] }, () => {
  test.override("product", "foxhound");
  test.override("provingGroundSeed", 1486);
  test.override("withBrowser", true);

  test(
    "commits each retried handler's outputs once and discards its failed attempt's Records, enqueue and Key-value write",
    { tags: ["attached", "story:11-1058", "story:11-1064"] },
    async ({ env, provingGround }) => {
      const start = await taskStartUrl(provingGround, "catalog/1");
      const shop = new Crawl();
      const listing = shop.label("listing");
      const decoy = shop.label("decoy");
      const products = shop.dataset<Product>("products", { key: ["id"] });
      const tries = new Map<string, number>();
      shop.handle(listing, async (context) => {
        // The page is named by the first product it lists.
        const { values } = await context.page.read({
          first: { locator: { kind: "css", selector: "li.product" }, attribute: "data-id" },
        });
        const name = String(values["first"]);
        const attempt = (tries.get(name) ?? 0) + 1;
        tries.set(name, attempt);
        await crawlListing(context, listing, products);
        if (attempt === 1) {
          await context.enqueue(start, decoy, { key: `decoy of ${name}` });
          await context.run.keyValueStore.set(`failed:${name}`, attempt);
          throw new Error("the first attempt fails after its outputs");
        }
        await context.run.keyValueStore.set(`done:${name}`, attempt);
      });
      let decoys = 0;
      shop.handle(decoy, () => {
        decoys += 1;
      });
      const foxhound = await Foxhound.connect({ env });

      const run = await foxhound.startCrawl(shop, { seeds: [seed(start, listing)], settings });
      await run.finish();
      const records: DatasetRecord<object>[] = [];
      for await (const record of run.records(products)) records.push(record);
      const names = [...tries.keys()];
      const stored = await Promise.all(
        names.map(async (name) => [
          await run.keyValueStore.get(`failed:${name}`),
          await run.keyValueStore.get(`done:${name}`),
        ]),
      );
      await foxhound.close();
      const answer = await judgeTask(provingGround, {
        task: "catalog/1",
        records: records.map((record) => record.value),
      });

      expect(answer.outcome).toBe("verified");
      expect(names.length).toBeGreaterThan(1);
      expect([...tries.values()]).toEqual(names.map(() => 2));
      expect(decoys).toBe(0);
      expect(stored).toEqual(names.map(() => [null, 2]));
    },
  );

  test(
    "stages a Key-value write through `ctx.run` with its attempt, where a captured program Run's write commits at once on every attempt",
    {
      tags: [
        "attached",
        "story:11-1064",
        "operation:key_value_store.get",
        "operation:key_value_store.set",
        "operation:key_value_store.get_bytes",
        "operation:key_value_store.set_bytes",
        "operation:key_value_store.delete",
      ],
    },
    async ({ env, provingGround }) => {
      const start = await taskStartUrl(provingGround, "catalog/1");
      const crawl = new Crawl();
      const page = crawl.label("page");
      const { promise: started, resolve: opened } = Promise.withResolvers<CrawlRun>();
      const seen: unknown[] = [];
      const ids: string[] = [];
      let attempt = 0;
      crawl.handle(page, async (context) => {
        attempt += 1;
        const staged = context.run.keyValueStore;
        // The trap: the program's own Run value, captured by its handler.
        const captured = (await started).keyValueStore;
        ids.push(context.run.id());
        const found = [await staged.get("staged"), await staged.get("captured")];
        await staged.set("staged", attempt);
        await staged.setBytes("bytes", new Uint8Array([attempt]), "image/png");
        await captured.set("captured", attempt);
        seen.push({
          found,
          throughAttempt: [await staged.get("staged"), await staged.getBytes("bytes")],
          throughProgram: [
            await captured.get("staged"),
            await captured.getBytes("bytes"),
            await captured.get("captured"),
          ],
          deleted: [await staged.delete("bytes"), await staged.getBytes("bytes")],
        });
        if (attempt === 1) throw new Error("the first attempt fails after its writes");
      });
      const foxhound = await Foxhound.connect({ env });

      const run = await foxhound.startCrawl(crawl, { seeds: [seed(start, page)], settings });
      opened(run);
      await run.finish();
      const committed = [
        await run.keyValueStore.get("staged"),
        await run.keyValueStore.getBytes("bytes"),
        await run.keyValueStore.get("captured"),
      ];
      await foxhound.close();

      // The failed attempt's staged write is gone, and its captured one stays.
      expect(seen).toEqual([sees(1, [null, null]), sees(2, [null, 1])]);
      expect(ids).toEqual([run.id(), run.id()]);
      expect(committed).toEqual([2, null, 2]);
    },
  );

  test(
    "reads through `ctx.run` the Records and rejections its Run had committed, not its own attempt's, and each read ends while the Run is live",
    { tags: ["attached", "story:11-1060", "story:11-1061"] },
    async ({ env, provingGround }) => {
      const start = await taskStartUrl(provingGround, "catalog/1");
      const crawl = new Crawl();
      const page = crawl.label("page");
      const notes = crawl.dataset<{ readonly id?: string; readonly name?: string }>("notes", {
        key: ["id"],
      });
      const read: unknown[] = [];
      crawl.handle(page, async (context) => {
        const first = read.length === 0;
        // The first request pushes a Record the Run commits and one the
        // engine rejects for its missing key; the second one more Record.
        const pushed = first ? [{ id: "kept" }, { name: "keyless" }] : [{ id: "own" }];
        for (const record of pushed) {
          await context.push(notes, record).catch((error: unknown) => {
            if (!(error instanceof RecordInvalidError)) throw error;
          });
        }
        const values: unknown[] = [];
        for await (const record of context.run.records(notes)) values.push(record.value);
        const rejections: unknown[] = [];
        for await (const entry of context.run.rejectedRecords(notes)) {
          rejections.push([entry.number, entry.data]);
        }
        read.push([values, rejections]);
        if (first) await context.enqueue(start, page, { key: "second" });
      });
      const foxhound = await Foxhound.connect({ env });

      const run = await foxhound.startCrawl(crawl, {
        seeds: [seed(start, page)],
        // At `full` each attempt's outcome is committed as it ends: at
        // `batch` a reader sees it only once its batch is written (ADR 0142).
        settings: {
          fetch: { tier: "http" },
          crawl: { handler: { concurrency: 1 } },
          runState: { durability: "full" },
        },
      });
      const report = await run.finish();
      await foxhound.close();

      expect(report.lifecycle).toBe("finished");
      expect(read).toEqual([
        [[], []],
        [[{ id: "kept" }], [[1, { name: "keyless" }]]],
      ]);
    },
  );

  test(
    "clamps future through on ctx.run.records, raises dataset_gap on erased intermediate and tail Records, and recovers with fresh",
    {
      tags: ["attached", "story:11-1060", "operation:run.records", "error:dataset_gap"],
    },
    async ({ env, provingGround }) => {
      const start = await taskStartUrl(provingGround, "catalog/1");
      const crawl = new Crawl();
      const page = crawl.label("page");
      const notes = crawl.dataset<{ readonly id: string }>("notes", { key: ["id"] });
      let calls = 0;
      const observed: {
        futureThrough?: number[];
        narrowThrough?: number[];
        intermediateLeading?: number[];
        intermediateGapCode?: string;
        afterIntermediateGapCode?: string;
        freshAfterIntermediate?: number[];
        freshWithAfterCode?: string;
        tailGapCode?: string;
        freshAfterTail?: number[];
      } = {};
      crawl.handle(page, async (context) => {
        calls += 1;
        if (calls === 1) {
          await context.push(notes, [{ id: "r1" }, { id: "r2" }, { id: "r3" }]);
          await context.enqueue(start, page, { key: "second" });
          return;
        }
        // Future `through` clamps to committed 3 without self-deadlocking.
        const futureNumbers: number[] = [];
        for await (const record of context.run.records(notes, { through: 99 })) {
          futureNumbers.push(record.number);
        }
        observed.futureThrough = futureNumbers;

        // Narrower `through` stops at that narrower bound.
        const narrowNumbers: number[] = [];
        for await (const record of context.run.records(notes, { through: 2 })) {
          narrowNumbers.push(record.number);
        }
        observed.narrowThrough = narrowNumbers;

        // Simulate expiry of intermediate committed Record 2.
        const runSqlite = await findRunSqlite(env["GOODFETCH_HOME"] ?? "", context.run.id());
        eraseCommittedRecord(runSqlite, "notes", 2);

        const leading: number[] = [];
        try {
          for await (const record of context.run.records(notes)) {
            leading.push(record.number);
          }
        } catch (error: unknown) {
          if (!(error instanceof DatasetGapError)) throw error;
          observed.intermediateGapCode = error.code;
        }
        observed.intermediateLeading = leading;

        try {
          await context.run.records(notes, { after: 1 }).next();
        } catch (error: unknown) {
          if (!(error instanceof DatasetGapError)) throw error;
          observed.afterIntermediateGapCode = error.code;
        }

        const freshAfterIntermediate: number[] = [];
        for await (const record of context.run.records(notes, { fresh: true })) {
          freshAfterIntermediate.push(record.number);
        }
        observed.freshAfterIntermediate = freshAfterIntermediate;

        try {
          await context.run.records(notes, { fresh: true, after: 1 }).next();
        } catch (error: unknown) {
          if (!(error instanceof ProgramError)) throw error;
          observed.freshWithAfterCode = error.code;
        }

        // Simulate expiry of tail committed Record 3.
        eraseCommittedRecord(runSqlite, "notes", 3);

        try {
          await context.run.records(notes, { after: 1 }).next();
        } catch (error: unknown) {
          if (!(error instanceof DatasetGapError)) throw error;
          observed.tailGapCode = error.code;
        }

        const freshAfterTail: number[] = [];
        for await (const record of context.run.records(notes, { fresh: true })) {
          freshAfterTail.push(record.number);
        }
        observed.freshAfterTail = freshAfterTail;
      });

      const foxhound = await Foxhound.connect({ env });
      const run = await foxhound.startCrawl(crawl, {
        seeds: [seed(start, page)],
        settings: {
          fetch: { tier: "http" },
          crawl: { handler: { concurrency: 1 } },
          runState: { durability: "full" },
        },
      });
      const report = await run.finish();
      await foxhound.close();

      expect(report.lifecycle).toBe("finished");
      expect(calls).toBe(2);
      expect(observed).toEqual({
        futureThrough: [1, 2, 3],
        narrowThrough: [1, 2],
        intermediateLeading: [1],
        intermediateGapCode: "dataset_gap",
        afterIntermediateGapCode: "dataset_gap",
        freshAfterIntermediate: [1, 3],
        freshWithAfterCode: "invalid_params",
        tailGapCode: "dataset_gap",
        freshAfterTail: [1],
      });
    },
  );
});

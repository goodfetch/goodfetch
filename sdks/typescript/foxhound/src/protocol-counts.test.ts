// Counted protocol scenarios for the Foxhound TypeScript SDK (ADR 0071; issue 1531):
// snapshots of requests sent, answers and events received, and their UTF-8 byte
// lengths after the shared redactions (`snapshot-filters.json`) on the Scripted
// engine in the Quick suite. Declares no story of its own (ADR 0072).
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { pathToFileURL } from "node:url";
import { playScript, protocolCounts, protocolCountsWithBytes } from "@goodfetch/test-support";
import { describe, expect, test } from "vitest";
import { crawl, listing, products } from "../tests/programs/two-page-types.ts";
import { createSeedScriptedEngine } from "../tests/seed-engine.ts";
import { Crawl, seed, type DatasetRecord } from "./index.ts";
import { connectOver } from "./testing.ts";

function exportSaveAsScript(dir: string, savePath: string): URL {
  const source = new URL(
    "../../../../test-support/fixtures/engine-scripts/counted/foxhound-export-save-as.json",
    import.meta.url,
  );
  const rewritten = readFileSync(source, "utf8").replaceAll(
    JSON.stringify("/work/out/export-snapshot.jsonl"),
    JSON.stringify(savePath),
  );
  const file = join(dir, "foxhound-export-save-as.json");
  writeFileSync(file, rewritten);
  return pathToFileURL(file);
}

describe("Foxhound TypeScript SDK counted protocol scenarios", () => {
  test("connect", async () => {
    const played = playScript("connect/foxhound-accepted.json");
    const foxhound = await connectOver(played.transport);
    await foxhound.close();

    expect(played.done()).toEqual({ kind: "finished" });
    expect(protocolCountsWithBytes(played.messages)).toMatchSnapshot("connect");
  });

  test("startCrawl of golden scenario 05 and finish() with records() read", async () => {
    const played = playScript("run/foxhound-crawl-two-page-types.json");
    const foxhound = await connectOver(played.transport);
    const run = await foxhound.startCrawl(crawl, {
      seeds: [seed("https://shop.test/catalog/1", listing)],
    });
    await played.until((messages) => protocolCounts(messages).replies === 2);
    const report = await run.finish();
    const records: DatasetRecord<unknown>[] = [];
    for await (const record of run.records(products)) records.push(record);
    await foxhound.close();

    expect(report.lifecycle).toBe("finished");
    expect(records).toHaveLength(1);
    expect(played.done()).toEqual({ kind: "finished" });
    expect(protocolCountsWithBytes(played.messages)).toMatchSnapshot("start-crawl-records");
  });

  test("startCrawl of golden scenario 05 and finish() with records() and outcomes() open", async () => {
    const played = playScript("counted/foxhound-start-crawl-outcomes.json");
    const foxhound = await connectOver(played.transport);
    const run = await foxhound.startCrawl(crawl, {
      seeds: [seed("https://shop.test/catalog/1", listing)],
    });
    await played.until((messages) => protocolCounts(messages).replies === 2);
    const report = await run.finish();
    const records: DatasetRecord<unknown>[] = [];
    for await (const record of run.records(products)) records.push(record);
    const outcomes: string[] = [];
    for await (const outcome of run.outcomes()) outcomes.push(outcome.kind);
    await foxhound.close();

    expect(report.lifecycle).toBe("finished");
    expect(records).toHaveLength(1);
    expect(outcomes).toEqual(["succeeded", "succeeded"]);
    expect(played.done()).toEqual({ kind: "finished" });
    expect(protocolCountsWithBytes(played.messages)).toMatchSnapshot("start-crawl-outcomes");
  });

  test("retryFailed", async () => {
    const played = playScript("counted/foxhound-retry-failed.json");
    const foxhound = await connectOver(played.transport);
    const c = new Crawl();
    const page = c.label("page");
    c.handle(page, async () => undefined);
    const run = await foxhound.startCrawl(c, {
      seeds: [seed("https://shop.test/0", page)],
    });
    const readmitted = await run.retryFailed();
    await foxhound.close();

    expect(readmitted).toBe(1);
    expect(played.done()).toEqual({ kind: "finished" });
    expect(protocolCountsWithBytes(played.messages)).toMatchSnapshot("retry-failed");
  });

  test("request through a beforeRequest Hook", async () => {
    const played = playScript("counted/foxhound-before-request-hook.json");
    const foxhound = await connectOver(played.transport);
    const c = new Crawl();
    const page = c.label("page");
    c.beforeRequest(() => ({ headers: { "X-Hook": "1" } }), { labels: [page], name: "stamp" });
    c.handle(page, async () => undefined);
    const run = await foxhound.startCrawl(c, {
      seeds: [seed("https://shop.test/1", page)],
    });
    await played.until((messages) => protocolCounts(messages).replies === 2);
    const report = await run.finish();
    await foxhound.close();

    expect(report.lifecycle).toBe("finished");
    expect(played.done()).toEqual({ kind: "finished" });
    expect(protocolCountsWithBytes(played.messages)).toMatchSnapshot("before-request-hook");
  });

  test("addSeeds of 100 seeds", async () => {
    const engine = createSeedScriptedEngine();
    const foxhound = await connectOver(engine.transport);
    const c = new Crawl();
    const page = c.label("page");
    c.handle(page, async () => undefined);
    const run = await foxhound.startCrawl(c, {
      seeds: [seed("https://shop.test/0", page)],
    });
    async function* seeds100() {
      for (let i = 1; i <= 100; i += 1) {
        yield seed(`https://shop.test/${String(i)}`, page);
      }
    }
    const added: string[] = [];
    for await (const answer of run.addSeeds(seeds100())) {
      if (answer.kind === "added") added.push(answer.url);
    }
    await foxhound.close();

    expect(added).toHaveLength(100);
    expect(protocolCountsWithBytes(engine.messages)).toMatchSnapshot("add-seeds-100");
  });

  test("export and saveAs", async () => {
    const dir = mkdtempSync(join(tmpdir(), "goodfetch-export-counted-"));
    try {
      const savePath = resolve(join(dir, "export-snapshot.jsonl"));
      const played = playScript(exportSaveAsScript(dir, savePath));
      const foxhound = await connectOver(played.transport);
      const c = new Crawl();
      const page = c.label("page");
      const items = c.dataset("items");
      c.handle(page, async () => undefined);
      const run = await foxhound.startCrawl(c, {
        seeds: [seed("https://shop.test/0", page)],
      });
      const exported = await run.export(items, { format: "jsonl" });
      const saved = await exported.saveAs(savePath);
      await foxhound.close();

      expect(exported.id).toBe("exp-1");
      expect(saved.size).toBe(12);
      expect(played.done()).toEqual({ kind: "finished" });
      expect(protocolCountsWithBytes(played.messages, { folder: savePath })).toMatchSnapshot(
        "export-save-as",
      );
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });
});

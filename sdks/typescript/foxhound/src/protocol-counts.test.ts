// Counted protocol scenarios for the Foxhound TypeScript SDK (ADR 0071; issue 1531):
// snapshots of requests sent, answers and events received, and their UTF-8 byte
// lengths after the shared redactions (`snapshot-filters.json`) on the Scripted
// engine in the Quick suite. Declares no story of its own (ADR 0072).
import type { Transport } from "@goodfetch/collie-client/runtime";
import {
  playScript,
  protocolCounts,
  protocolCountsWithBytes,
  type PlayedMessage,
} from "@goodfetch/test-support";
import { describe, expect, test } from "vitest";
import { crawl, listing, products } from "../tests/programs/two-page-types.ts";
import { Crawl, seed, type DatasetRecord } from "./index.ts";
import { connectOver } from "./testing.ts";

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null;
}

/**
 * Minimal Scripted engine speaking `hello`, `crawl.start`, and `run.add_seeds`
 * (`$/credit` -> `$/seeds` -> `$/enqueued`) for the 100-seed counted scenario.
 */
function addSeedsScriptedEngine(): {
  readonly transport: Transport;
  readonly messages: readonly PlayedMessage[];
} {
  const encoder = new TextEncoder();
  const decoder = new TextDecoder();
  const messages: PlayedMessage[] = [];
  let totalAdded = 0;
  let buffered = "";
  let engineController: ReadableStreamDefaultController<Uint8Array> | undefined;

  const emit = (message: Record<string, unknown>): void => {
    messages.push({ from: "engine", message });
    engineController?.enqueue(encoder.encode(`${JSON.stringify(message)}\n`));
  };

  const readable = new ReadableStream<Uint8Array>({
    start(controller) {
      engineController = controller;
    },
  });

  const handleLine = (line: string): void => {
    if (line.trim() === "") return;
    const parsed: unknown = JSON.parse(line);
    if (!isRecord(parsed)) return;
    messages.push({ from: "client", message: parsed });
    const method = parsed["method"];
    const id = parsed["id"];
    if (method === "hello") {
      emit({
        jsonrpc: "2.0",
        id,
        result: {
          protocol_version: "0.1",
          product: "foxhound",
          product_version: "0.0.0",
          engine_instance: "0123456789abcdef",
        },
      });
      return;
    }
    if (method === "crawl.start") {
      emit({
        jsonrpc: "2.0",
        id,
        result: {
          run_id: "01ke6p4ym0j8x3v5wq2rtbn7hc",
          lifecycle: "running",
          started_as: "new",
          needs: "foxhound",
          seeds: [{ kind: "added", id: "r-0", url: "https://shop.test/0" }],
        },
      });
      return;
    }
    if (method === "run.add_seeds" && typeof id === "number") {
      totalAdded = 0;
      emit({
        jsonrpc: "2.0",
        method: "$/credit",
        params: { id, credits: 256 },
      });
      return;
    }
    if (method === "$/seeds") {
      const rawParams = parsed["params"];
      if (!isRecord(rawParams)) return;
      const paramId = rawParams["id"];
      const rawSeeds = rawParams["seeds"];
      if (typeof paramId !== "number" || !Array.isArray(rawSeeds)) return;
      if (rawSeeds.length > 0) {
        const answers = rawSeeds.map((entry) => {
          totalAdded += 1;
          const url = isRecord(entry) && typeof entry["url"] === "string" ? entry["url"] : "";
          return {
            kind: "added",
            id: `r-${String(totalAdded)}`,
            url,
          };
        });
        emit({
          jsonrpc: "2.0",
          method: "$/enqueued",
          params: { id: paramId, answers },
        });
        emit({
          jsonrpc: "2.0",
          method: "$/credit",
          params: { id: paramId, credits: rawSeeds.length },
        });
      }
      if (rawParams["end"] === true) {
        emit({
          jsonrpc: "2.0",
          id: paramId,
          result: { added: totalAdded, not_added: 0 },
        });
      }
      return;
    }
    if (method === "run.abort") {
      emit({
        jsonrpc: "2.0",
        id,
        result: {
          run_id: "01ke6p4ym0j8x3v5wq2rtbn7hc",
          lifecycle: "stopped",
          stop_reason: { kind: "abort", by: "client" },
          started_at: "2026-01-01T00:00:00Z",
          ended_at: "2026-01-01T00:00:00Z",
          needs: "foxhound",
          completeness: "incomplete",
        },
      });
    }
  };

  const writable = new WritableStream<Uint8Array>({
    write(chunk) {
      buffered += decoder.decode(chunk, { stream: true });
      let newline = buffered.indexOf("\n");
      while (newline !== -1) {
        const line = buffered.slice(0, newline);
        buffered = buffered.slice(newline + 1);
        handleLine(line);
        newline = buffered.indexOf("\n");
      }
    },
    close() {
      try {
        engineController?.close();
      } catch {
        // Stream already closed.
      }
    },
  });

  return { transport: { readable, writable }, messages };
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
    const engine = addSeedsScriptedEngine();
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
    const played = playScript("counted/foxhound-export-save-as.json");
    const foxhound = await connectOver(played.transport);
    const c = new Crawl();
    const page = c.label("page");
    const items = c.dataset("items");
    c.handle(page, async () => undefined);
    const run = await foxhound.startCrawl(c, {
      seeds: [seed("https://shop.test/0", page)],
    });
    const exported = await run.export(items, { format: "jsonl" });
    const saved = await exported.saveAs("/tmp/export-snapshot.jsonl");
    await foxhound.close();

    expect(exported.id).toBe("exp-1");
    expect(saved.size).toBe(12);
    expect(played.done()).toEqual({ kind: "finished" });
    expect(protocolCountsWithBytes(played.messages)).toMatchSnapshot("export-save-as");
  });
});

// Direct read (`crawl.read`, spec #4753, #4816) over an in-memory transport:
// verifies wire framing (formats, fields, settings, limits, timeout), flat
// result decoding (keeping title separate from raw Markdown bytes), client-side
// timeout/abort refusal before sending, and engine refusal error mapping.
import { SettingInvalidError, SettingNotApplicableError } from "@goodfetch/collie-client";
import type { Transport } from "@goodfetch/collie-client/runtime";
import { describe, expect, test } from "vitest";
import { connectOver } from "./testing.ts";

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null;
}

interface RecordedCall {
  readonly method: string;
  readonly params: unknown;
}

function makeReadTransport(onRead: (params: unknown) => { result: unknown } | { error: unknown }): {
  transport: Transport;
  calls: RecordedCall[];
} {
  const encoder = new TextEncoder();
  const decoder = new TextDecoder();
  const calls: RecordedCall[] = [];
  let ctrl: ReadableStreamDefaultController<Uint8Array> | undefined;
  let buffer = "";
  const send = (msg: unknown): void => {
    ctrl?.enqueue(encoder.encode(`${JSON.stringify(msg)}\n`));
  };
  const readable = new ReadableStream<Uint8Array>({
    start(controller) {
      ctrl = controller;
    },
  });
  const writable = new WritableStream<Uint8Array>({
    write(chunk) {
      buffer += decoder.decode(chunk, { stream: true });
      const lines = buffer.split("\n");
      buffer = lines.pop() ?? "";
      for (const line of lines) {
        if (line.trim() === "") continue;
        const parsed: unknown = JSON.parse(line);
        if (!isRecord(parsed)) continue;
        const method = typeof parsed["method"] === "string" ? parsed["method"] : "";
        const id = parsed["id"];
        if (method === "hello") {
          send({
            jsonrpc: "2.0",
            id,
            result: {
              protocol_version: "0.1",
              product: "foxhound",
              product_version: "0.0.0",
              engine_instance: "01J0000000000000000000000",
              resolved_settings: [],
            },
          });
        } else if (method === "crawl.read") {
          calls.push({ method, params: parsed["params"] });
          const reply = onRead(parsed["params"]);
          send({ jsonrpc: "2.0", id, ...reply });
        } else if (method === "bye") {
          send({ jsonrpc: "2.0", id, result: {} });
          ctrl?.close();
        }
      }
    },
    close() {
      ctrl?.close();
    },
    abort() {
      ctrl?.close();
    },
  });
  return { transport: { readable, writable }, calls };
}

describe("Foxhound.read", () => {
  test("frames crawl.read params on the wire and decodes CrawlReadResult", async () => {
    const fake = makeReadTransport(() => ({
      result: {
        run_id: "read-1",
        source_url: "https://news.test/start",
        final_url: "https://news.test/article",
        base_url: "https://news.test/article",
        status: 200,
        fetched_at: "2026-12-16T00:00:00Z",
        title: "Article Title",
        main_content: "found",
        markdown: "Body without injected title.\n",
        links: [{ href: "https://news.test/other", text: "Other", kind: "internal" }],
        fields: { author: "Ada" },
        seed: { kind: "added", id: "req-1", url: "https://news.test/start" },
        outcome: {
          position: 1,
          request: {
            id: "req-1",
            url: "https://news.test/start",
            label: "page",
            method: "GET",
          },
          kind: "succeeded",
          attempts: 1,
          errors: [],
          records: [{ dataset: "pages", committed: 1, dropped: 0, rejected: 0 }],
          ended_at: "2026-12-16T00:00:01Z",
        },
      },
    }));

    const foxhound = await connectOver(fake.transport);
    const result = await foxhound.read("https://news.test/start", {
      formats: { markdown: true, links: true },
      fields: {
        author: { locator: { kind: "xpath", selector: "//meta[@name='author']/@content" } },
      },
      runId: "read-1",
      tags: ["direct"],
      timeout: 5000,
      settings: { fetch: { tier: "http" } },
    });
    await foxhound.close();

    expect(fake.calls).toHaveLength(1);
    expect(fake.calls[0]).toEqual({
      method: "crawl.read",
      params: {
        url: "https://news.test/start",
        formats: { markdown: true, links: true },
        fields: {
          author: { locator: { kind: "xpath", selector: "//meta[@name='author']/@content" } },
        },
        run_id: "read-1",
        tags: ["direct"],
        timeout: 5000,
        settings: { fetch: { tier: "http" } },
      },
    });
    expect(result.runId).toBe("read-1");
    expect(result.sourceURL).toBe("https://news.test/start");
    expect(result.finalURL).toBe("https://news.test/article");
    expect(result.status).toBe(200);
    expect(result.title).toBe("Article Title");
    expect(result.markdown).toBe("Body without injected title.\n");
    expect(result.links).toHaveLength(1);
    expect(result.fields).toEqual({ author: "Ada" });
    expect(result.seed).toEqual({ kind: "added", id: "req-1", url: "https://news.test/start" });
    expect(result.outcome?.kind).toBe("succeeded");
  });

  test("refuses zero timeout or aborted signal locally without sending crawl.read", async () => {
    const fake = makeReadTransport(() => ({ result: {} }));
    const foxhound = await connectOver(fake.transport);

    await expect(foxhound.read("https://news.test/a", { timeout: 0 })).rejects.toBeInstanceOf(
      SettingInvalidError,
    );

    const controller = new AbortController();
    controller.abort(new Error("stop"));
    await expect(
      foxhound.read("https://news.test/a", { signal: controller.signal }),
    ).rejects.toThrow("stop");

    await foxhound.close();
    expect(fake.calls).toHaveLength(0);
  });

  test("maps engine setting_not_applicable refusal to SettingNotApplicableError", async () => {
    const fake = makeReadTransport(() => ({
      error: {
        code: -32004,
        message: "`crawl.read` requires `dataset.records` to be enabled",
        data: {
          code: "setting_not_applicable",
          retryable: false,
          key: "dataset.records",
          layer: "run",
          fix: "`dataset.records: true`",
        },
      },
    }));

    const foxhound = await connectOver(fake.transport);
    await expect(
      foxhound.read("https://news.test/a", { settings: { dataset: { records: false } } }),
    ).rejects.toBeInstanceOf(SettingNotApplicableError);
    await foxhound.close();
  });

  test("frames crawl.read with passages: true and numberedLinks and decodes Passages", async () => {
    const digest = "b".repeat(64);
    const extractionId = "dom_smoothie@0.18|main|retry|rules:1|clean:none";
    const fake = makeReadTransport(() => ({
      result: {
        run_id: "read-passages",
        source_url: "https://news.test/start",
        final_url: "https://news.test/article",
        base_url: "https://news.test/article",
        status: 200,
        fetched_at: "2026-12-16T00:00:00Z",
        title: "Article Title",
        main_content: "found",
        markdown: "Body [Link][1]\n\n[1]: https://news.test/other\n",
        passages: {
          source_sha256: digest,
          extraction: {
            id: extractionId,
            extractor: "dom_smoothie",
            extractor_version: "0.18",
            content: "main",
            readability: "retry",
            rules_version: "1",
            main_content_source: "extractor",
          },
          passages: [
            {
              citation: {
                source_sha256: digest,
                extraction: extractionId,
                start: 0,
                end: 10,
                unit: "utf8_bytes",
                excerpt: "Body text.",
              },
              kind: "paragraph",
              heading_path: ["Article Title"],
              excerpt: "Body text.",
            },
          ],
          unavailable_ranges: [],
          chunks: [],
        },
        seed: { kind: "added", id: "req-1", url: "https://news.test/start" },
      },
    }));

    const foxhound = await connectOver(fake.transport);
    const result = await foxhound.read("https://news.test/start", {
      formats: {
        markdown: { content: "main", numberedLinks: true },
        passages: true,
      },
    });
    await foxhound.close();

    expect(fake.calls).toHaveLength(1);
    expect(fake.calls[0]?.params).toMatchObject({
      url: "https://news.test/start",
      formats: {
        markdown: { content: "main", numbered_links: true },
        passages: true,
      },
    });
    expect(result.passages?.sourceSha256).toBe(digest);
    expect(result.passages?.passages[0]?.headingPath).toEqual(["Article Title"]);
  });

  test("frames crawl.read with tables.expandGrid and decodes TableGridOutcome", async () => {
    const fake = makeReadTransport(() => ({
      result: {
        run_id: "read-tables",
        source_url: "https://prices.test/eu",
        final_url: "https://prices.test/eu",
        base_url: "https://prices.test/eu",
        status: 200,
        fetched_at: "2026-12-16T00:00:00Z",
        title: "EU Prices",
        main_content: "found",
        tables: [
          {
            caption: "EU Prices",
            header_rows: [["Country", "Price"]],
            body_rows: [["France", "100 EUR"]],
            table_index: 0,
            grid: {
              status: "expanded",
              grid: {
                row_count: 2,
                col_count: 2,
                sections: [
                  { kind: "head", start_row: 0, row_count: 1 },
                  { kind: "body", start_row: 1, row_count: 1 },
                ],
                cells: [],
                rows: [],
              },
            },
          },
        ],
        seed: { kind: "added", id: "req-1", url: "https://prices.test/eu" },
      },
    }));

    const foxhound = await connectOver(fake.transport);
    const result = await foxhound.read("https://prices.test/eu", {
      formats: {
        tables: { expandGrid: true, maxArea: 1024, overflowPolicy: "refuse" },
      },
    });
    await foxhound.close();

    expect(fake.calls).toHaveLength(1);
    expect(fake.calls[0]?.params).toMatchObject({
      url: "https://prices.test/eu",
      formats: {
        tables: { expand_grid: true, max_area: 1024, overflow_policy: "refuse" },
      },
    });
    expect(result.tables?.[0]?.tableIndex).toBe(0);
    expect(result.tables?.[0]?.grid?.status).toBe("expanded");
  });
});

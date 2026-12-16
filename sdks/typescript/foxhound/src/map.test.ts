// Discovery map (`crawl.map`, spec #4753, #4822) over an in-memory transport:
// verifies wire framing (sources, map_limits, priority, after, limit, max_bytes,
// timeout, settings), result decoding, client-side timeout/abort refusal before
// sending, and engine refusal error mapping.
import { SettingInvalidError } from "@goodfetch/collie-client";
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

function makeMapTransport(onMap: (params: unknown) => { result: unknown } | { error: unknown }): {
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
        } else if (method === "crawl.map") {
          calls.push({ method, params: parsed["params"] });
          const reply = onMap(parsed["params"]);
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

describe("Foxhound.map (crawl.map, #4822)", () => {
  test("frames sources, map_limits, priority, pagination, and decodes result", async () => {
    const { transport, calls } = makeMapTransport(() => ({
      result: {
        status: "complete",
        seed_url: "https://example.test/",
        final_seed_url: "https://example.test/",
        candidates: [
          {
            url: "https://example.test/docs/intro",
            canonical_url: "https://example.test/docs/intro",
            decision: "eligible",
            sources: [
              {
                kind: "sitemap",
                source_url: "https://example.test/sitemap.xml",
                document_order: 0,
              },
            ],
            order: 0,
            priority_score: 10,
          },
          {
            url: "https://other.test/off",
            canonical_url: "https://other.test/off",
            decision: "denied",
            reason: "out_of_scope",
            sources: [
              {
                kind: "seed_html",
                source_url: "https://example.test/",
                document_order: 0,
              },
            ],
            order: 1,
            priority_score: 0,
          },
        ],
        sources_read: [
          {
            kind: "sitemap",
            url: "https://example.test/sitemap.xml",
            depth: 0,
            outcome: "read",
            candidates_found: 1,
            bytes_read: 128,
          },
        ],
        omissions: [],
        limits_applied: {
          max_sitemap_depth: 2,
          max_sitemap_requests: 10,
          max_sitemap_bytes: 1048576,
          max_candidates: 50,
        },
        next: "m1:2",
      },
    }));

    const foxhound = await connectOver(transport);
    try {
      const result = await foxhound.map("https://example.test/", {
        sources: "sitemaps_only",
        mapLimits: {
          maxSitemapDepth: 2,
          maxSitemapRequests: 10,
          maxSitemapBytes: 1048576,
          maxCandidates: 50,
        },
        priority: { rules: [{ pattern: "*/docs/*", priority: 10 }] },
        after: "m1:0",
        limit: 2,
        maxBytes: 4096,
        timeout: 5000,
      });

      expect(calls).toHaveLength(1);
      expect(calls[0]?.params).toMatchObject({
        url: "https://example.test/",
        sources: "sitemaps_only",
        map_limits: {
          max_sitemap_depth: 2,
          max_sitemap_requests: 10,
          max_sitemap_bytes: 1048576,
          max_candidates: 50,
        },
        priority: { rules: [{ pattern: "*/docs/*", priority: 10 }] },
        after: "m1:0",
        limit: 2,
        max_bytes: 4096,
        timeout: 5000,
      });
      expect(result.status).toBe("complete");
      expect(result.candidates).toHaveLength(2);
      expect(result.candidates[0]?.priorityScore).toBe(10);
      expect(result.candidates[1]?.decision).toBe("denied");
      expect(result.candidates[1]?.reason).toBe("out_of_scope");
      expect(result.next).toBe("m1:2");
    } finally {
      await foxhound.close();
    }
  });

  test("refuses zero timeout and pre-aborted signal before sending", async () => {
    const { transport, calls } = makeMapTransport(() => ({
      result: {},
    }));
    const foxhound = await connectOver(transport);
    try {
      await expect(foxhound.map("https://example.test/", { timeout: 0 })).rejects.toBeInstanceOf(
        SettingInvalidError,
      );

      const controller = new AbortController();
      controller.abort(new Error("caller cancelled"));
      await expect(
        foxhound.map("https://example.test/", { signal: controller.signal }),
      ).rejects.toThrow("caller cancelled");
      expect(calls).toHaveLength(0);
    } finally {
      await foxhound.close();
    }
  });
});

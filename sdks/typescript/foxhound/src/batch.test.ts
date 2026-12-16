// Indexed batch execution (`batch.start`, `batch.append`, `batch.deliver`,
// `batch.snapshot`, `batch.retry`, spec #4753, #4819, #4820) over an in-memory
// transport: verifies wire framing, response decoding, `continueFrom` snapshot
// pinning, `BatchView` read-only access, client-side validation, and
// `CursorInvalidError` mapping.
import { ClosedError, SettingInvalidError } from "@goodfetch/collie-client";
import type { Transport } from "@goodfetch/collie-client/runtime";
import { describe, expect, test } from "vitest";
import { CursorInvalidError } from "./generated/errors.ts";
import { connectOver } from "./testing.ts";

interface BatchCall {
  readonly method: string;
  readonly params: unknown;
}

type Reply = { readonly result: unknown } | { readonly error: unknown };

function createBatchTransport(handler: (method: string, params: unknown) => Reply): {
  readonly transport: Transport;
  readonly calls: BatchCall[];
} {
  const enc = new TextEncoder();
  const dec = new TextDecoder();
  const calls: BatchCall[] = [];
  let streamCtrl: ReadableStreamDefaultController<Uint8Array> | undefined;
  let pending = "";

  const pushFrame = (frame: unknown): void => {
    streamCtrl?.enqueue(enc.encode(`${JSON.stringify(frame)}\n`));
  };

  const readable = new ReadableStream<Uint8Array>({
    start(controller) {
      streamCtrl = controller;
    },
  });

  const writable = new WritableStream<Uint8Array>({
    write(chunk) {
      pending += dec.decode(chunk, { stream: true });
      const lines = pending.split("\n");
      pending = lines.pop() ?? "";
      for (const raw of lines) {
        if (raw.trim().length === 0) continue;
        const msg: unknown = JSON.parse(raw);
        if (typeof msg !== "object" || msg === null) continue;
        const id = "id" in msg ? msg.id : undefined;
        const method = "method" in msg && typeof msg.method === "string" ? msg.method : "";
        const params = "params" in msg ? msg.params : undefined;
        if (method === "hello") {
          pushFrame({
            jsonrpc: "2.0",
            id,
            result: {
              protocol_version: "0.1",
              product: "foxhound",
              product_version: "0.0.0",
              engine_instance: "01J0000000000000000000001",
              resolved_settings: [],
            },
          });
        } else if (method === "bye") {
          pushFrame({ jsonrpc: "2.0", id, result: {} });
          streamCtrl?.close();
        } else if (method === "run.abort") {
          pushFrame({
            jsonrpc: "2.0",
            id,
            result: { run_id: "batch-1", lifecycle: "stopped", verdict: "stopped" },
          });
        } else {
          calls.push({ method, params });
          pushFrame({ jsonrpc: "2.0", id, ...handler(method, params) });
        }
      }
    },
    close() {
      streamCtrl?.close();
    },
    abort() {
      streamCtrl?.close();
    },
  });

  return { transport: { readable, writable }, calls };
}

describe("Foxhound batch SDK (batch.*, #4819, #4820)", () => {
  test("startBatch, append, deliveries, pinned snapshot, and retry frame and decode cleanly", async () => {
    const { transport, calls } = createBatchTransport((method, params) => {
      if (method === "batch.start") {
        return {
          result: {
            run_id: "batch-1",
            run_epoch: 1,
            accepted_positions: 2,
            initial_upper_bound: 1,
            positions: [
              {
                position: 0,
                input_url: "https://example.test/a",
                correlation: { kind: "admitted", crawl_request_id: "req-a" },
              },
              {
                position: 1,
                input_url: "https://example.test/a",
                correlation: {
                  kind: "duplicate_of",
                  original_crawl_request_id: "req-a",
                  original_position: 0,
                  proof: { matched_identity: "GET https://example.test/a" },
                },
              },
            ],
          },
        };
      }
      if (method === "batch.append") {
        return {
          result: {
            run_id: "batch-1",
            first_position: 2,
            accepted_positions: 1,
            positions: [
              {
                position: 2,
                input_url: "not-a-url",
                correlation: { kind: "invalid_input", reason: "relative URL" },
              },
            ],
          },
        };
      }
      if (method === "batch.deliver") {
        return {
          result: {
            run_id: "batch-1",
            items: [
              {
                delivery_seq: 1,
                cursor: "cur-1",
                position: 0,
                input_url: "https://example.test/a",
                kind: "outcome",
                correlation: { kind: "admitted", crawl_request_id: "req-a" },
                attempt_superseded: false,
                record_refs: [{ dataset: "pages", sequence: 1 }],
              },
            ],
            next: "cur-1",
            ended: false,
          },
        };
      }
      if (method === "batch.snapshot") {
        const afterPos =
          typeof params === "object" && params !== null && "after_position" in params
            ? params.after_position
            : undefined;
        if (afterPos === undefined) {
          return {
            result: {
              run_id: "batch-1",
              through_delivery: 2,
              through_digest: "deadbeef",
              total_positions: 3,
              entries: [
                {
                  position: 0,
                  input_url: "https://example.test/a",
                  correlation: { kind: "admitted", crawl_request_id: "req-a" },
                  delivery_seq: 1,
                  kind: "outcome",
                  record_refs: [{ dataset: "pages", sequence: 1 }],
                },
              ],
              next_after_position: 0,
              complete: false,
            },
          };
        }
        return {
          result: {
            run_id: "batch-1",
            through_delivery: 2,
            through_digest: "deadbeef",
            total_positions: 3,
            entries: [
              {
                position: 1,
                input_url: "https://example.test/a",
                correlation: {
                  kind: "duplicate_of",
                  original_crawl_request_id: "req-a",
                  original_position: 0,
                  proof: { matched_identity: "GET https://example.test/a" },
                },
                delivery_seq: 2,
                kind: "outcome",
              },
            ],
            complete: true,
          },
        };
      }
      if (method === "batch.retry") {
        return {
          result: {
            run_id: "batch-1",
            retried_requests: 1,
            retried_positions: [0],
          },
        };
      }
      return { error: { code: -32601, message: `unexpected method ${method}` } };
    });

    const foxhound = await connectOver(transport);
    try {
      const batch = await foxhound.startBatch(
        [{ url: "https://example.test/a" }, { url: "https://example.test/a" }],
        { runId: "batch-1", timeout: 5000, detached: true },
      );
      try {
        expect(batch.id()).toBe("batch-1");
        expect(batch.runEpoch()).toBe(1);
        expect(batch.acceptedPositions()).toBe(2);
        expect(batch.initialUpperBound()).toBe(1);
        expect(batch.positions()).toHaveLength(2);
        expect(batch.positions()[1]?.correlation.kind).toBe("duplicate_of");

        const appended = await batch.append([{ url: "not-a-url" }]);
        expect(appended.firstPosition).toBe(2);
        expect(appended.acceptedPositions).toBe(1);

        const deliveries = await batch.deliveries({
          after: "cur-0",
          limit: 10,
          maxBytes: 4096,
          wait: true,
        });
        expect(deliveries.items).toHaveLength(1);
        expect(deliveries.items[0]?.recordRefs).toEqual([{ dataset: "pages", sequence: 1 }]);
        expect(deliveries.next).toBe("cur-1");

        const page1 = await batch.snapshot({ limit: 1 });
        expect(page1.throughDelivery).toBe(2);
        expect(page1.throughDigest).toBe("deadbeef");
        expect(page1.nextAfterPosition).toBe(0);

        const page2 = await batch.snapshot({ continueFrom: page1, limit: 1, maxBytes: 2048 });
        expect(page2.complete).toBe(true);
        expect(page2.entries[0]?.position).toBe(1);

        const retried = await batch.retry({ positions: [0], blocked: true });
        expect(retried.retriedRequests).toBe(1);
        expect(retried.retriedPositions).toEqual([0]);

        expect(calls.map((c) => c.method)).toEqual([
          "batch.start",
          "batch.append",
          "batch.deliver",
          "batch.snapshot",
          "batch.snapshot",
          "batch.retry",
        ]);
        expect(calls[0]?.params).toMatchObject({
          run_id: "batch-1",
          timeout: 5000,
          detached: true,
        });
        expect(calls[2]?.params).toMatchObject({
          run_id: "batch-1",
          after: "cur-0",
          limit: 10,
          max_bytes: 4096,
          wait: true,
        });
        expect(calls[4]?.params).toMatchObject({
          run_id: "batch-1",
          through_delivery: 2,
          through_digest: "deadbeef",
          through_positions: 3,
          after_position: 0,
          limit: 1,
          max_bytes: 2048,
        });
        expect(calls[5]?.params).toMatchObject({
          run_id: "batch-1",
          positions: [0],
          blocked: true,
        });
      } finally {
        await batch.close();
      }
    } finally {
      await foxhound.close();
    }
  });

  test("openBatch opens a read-only BatchView with no round trip and maps cursor_invalid", async () => {
    const { transport, calls } = createBatchTransport((method) => {
      if (method === "batch.deliver") {
        return {
          error: {
            code: -32000,
            message: "cursor digest mismatch",
            data: {
              code: "cursor_invalid",
              group: "program",
              retryable: false,
              details: { run_id: "batch-view-1", reason: "digest_mismatch" },
            },
          },
        };
      }
      return {
        result: {
          run_id: "batch-view-1",
          through_delivery: 0,
          total_positions: 0,
          entries: [],
          complete: true,
        },
      };
    });

    const foxhound = await connectOver(transport);
    try {
      const view = await foxhound.openBatch("batch-view-1");
      expect(calls).toHaveLength(0);
      expect(view.id()).toBe("batch-view-1");

      await expect(view.deliveries({ after: "stale-cursor" })).rejects.toBeInstanceOf(
        CursorInvalidError,
      );

      const snap = await view.snapshot();
      expect(snap.complete).toBe(true);

      await view.close();
      await expect(view.snapshot()).rejects.toBeInstanceOf(ClosedError);
    } finally {
      await foxhound.close();
    }
  });

  test("refuses zero timeout and pre-aborted signal before sending", async () => {
    const { transport, calls } = createBatchTransport(() => ({ result: {} }));
    const foxhound = await connectOver(transport);
    try {
      await expect(
        foxhound.startBatch([{ url: "https://example.test/" }], { timeout: 0 }),
      ).rejects.toBeInstanceOf(SettingInvalidError);

      const controller = new AbortController();
      controller.abort(new Error("caller aborted batch"));
      await expect(
        foxhound.startBatch([{ url: "https://example.test/" }], { signal: controller.signal }),
      ).rejects.toThrow("caller aborted batch");

      expect(calls).toHaveLength(0);
    } finally {
      await foxhound.close();
    }
  });
});

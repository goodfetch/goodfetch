// Cold-start Trace context loading (ADR 0132) must not delay `hello` or its
// `timeout.connect` deadline arming before the first `await` of `open()`.
import { describe, expect, test, vi } from "vitest";
import { isRecord } from "./framing.ts";
import type { Transport } from "./rpc.ts";

/** An in-memory transport whose engine side accepts writes and never answers. */
function silentTransport(): Transport {
  const readable = new ReadableStream<Uint8Array>({
    start() {
      // Intentionally unanswered so `hello` hits `timeout.connect`.
    },
  });
  const writable = new WritableStream<Uint8Array>({
    write() {
      // Drain frames without replying.
    },
  });
  return { readable, writable };
}

/** The error `promise` rejects with. */
async function failure(promise: Promise<unknown>): Promise<unknown> {
  try {
    await promise;
  } catch (error) {
    return error;
  }
  throw new Error("expected promise to reject");
}

describe("ClientConnection.open", () => {
  test("arms timeout.connect for hello before cold trace-context loading settles", async () => {
    vi.resetModules();
    const { ClientConnection } = await import("./client-connection.ts");
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "Date"] });
    try {
      const opening = failure(
        ClientConnection.open({
          transport: silentTransport(),
          needs: "collie",
          errorClasses: {},
          operationNames: {},
        }),
      );
      await vi.advanceTimersByTimeAsync(30_000);
      const error = await opening;

      expect(error).toMatchObject({
        code: "deadline_exceeded",
        group: "deadline_exceeded",
        limit: { key: "timeout.connect", value: 30_000, layer: "default" },
        details: {
          elapsed: 30_000,
          waited_for: "hello",
        },
      });
    } finally {
      vi.useRealTimers();
    }
  });

  test("resets max_calls_in_flight when a reconnect greeting omits it", async () => {
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "Date"] });
    try {
      const { ClientConnection } = await import("./client-connection.ts");
      const encoder = new TextEncoder();
      const decoder = new TextDecoder();

      const makePeer = (cap: number | undefined) => {
        const calls: { readonly id: unknown; readonly method: unknown }[] = [];
        let ctrl: ReadableStreamDefaultController<Uint8Array> | undefined;
        let closed = false;
        const close = (): void => {
          if (closed) return;
          closed = true;
          ctrl?.close();
        };
        const reply = (id: unknown, result: unknown): void =>
          ctrl?.enqueue(encoder.encode(`${JSON.stringify({ jsonrpc: "2.0", id, result })}\n`));
        const transport: Transport = {
          readable: new ReadableStream<Uint8Array>({
            start(c) {
              ctrl = c;
            },
            cancel() {
              closed = true;
            },
          }),
          writable: new WritableStream<Uint8Array>({
            write(bytes) {
              for (const line of decoder.decode(bytes).split("\n").filter(Boolean)) {
                const parsed: unknown = JSON.parse(line);
                if (!isRecord(parsed)) continue;
                const method = parsed["method"];
                const id = parsed["id"];
                if (method === "hello") {
                  reply(id, {
                    protocol_version: "0.1",
                    product: "collie",
                    product_version: "0.0.0",
                    engine_instance: "0123456789abcdef",
                    ...(cap === undefined ? {} : { max_calls_in_flight: cap }),
                  });
                } else if (id !== undefined) {
                  calls.push({ id, method });
                }
              }
            },
          }),
        };
        return { transport, calls, reply, close };
      };

      const first = makePeer(1);
      const second = makePeer(undefined);
      const connection = await ClientConnection.open({
        transport: first.transport,
        needs: "collie",
        errorClasses: {},
        operationNames: {},
        reconnect: {
          operationClasses: { "run.list": "read", "run.start": "effect" },
          reopen: () => Promise.resolve(second.transport),
        },
      });

      const read1 = connection.call("run.list", {});
      const read2 = connection.call("run.list", {});
      await Promise.resolve();
      expect(first.calls).toHaveLength(1);

      // Drop first link (cap=1); reconnect to second link (no cap announced).
      first.close();
      await vi.advanceTimersByTimeAsync(250);
      await Promise.resolve();
      await Promise.resolve();
      await Promise.resolve();

      // Both calls are sent concurrently because the new greeting announced no cap.
      expect(second.calls).toHaveLength(2);
      for (const call of second.calls) {
        second.reply(call.id, { runs: [] });
      }
      await Promise.all([read1, read2]);
      second.close();
      await connection.close().catch(() => undefined);
    } finally {
      vi.useRealTimers();
    }
  });
});

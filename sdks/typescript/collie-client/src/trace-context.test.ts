// Cold-start Trace context loading (ADR 0132) must not delay `hello` or its
// `timeout.connect` deadline arming before the first `await` of `open()`.
import { describe, expect, test, vi } from "vitest";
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

describe("ClientConnection.open() with cold traceContextHooks()", () => {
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
});

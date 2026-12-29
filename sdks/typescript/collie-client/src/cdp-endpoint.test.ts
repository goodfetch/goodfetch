// Unit tests for `CDPEndpoint` and edge-runtime `page.lend()` refusal
// (ADRs 0049, 0067, 0078, 0089; issue #1323): `url()`, defensive `headers()`,
// idempotent `close()` and `await using`, token redaction in `toString()` and
// `util.inspect()`, parent-close propagation, and `edge_handlers_unsupported`
// (`handler_kind: "lent_page"`) before sending anything on all four edge runtimes.
import { inspect } from "node:util";
import { describe, expect, test } from "vitest";
import { CDPEndpoint } from "./cdp-endpoint.ts";
import { ClientConnection } from "./client-connection.ts";
import { isRecord } from "./framing.ts";
import { EdgeHandlersUnsupportedError, collieErrorClasses } from "./generated/errors.ts";
import { collieOperationNames } from "./generated/operations.ts";
import type { EdgeRuntime } from "./generated/types.ts";
import type { Transport } from "./rpc.ts";

const CANARY_TOKEN = "lend-token-canary-7f3a1b9e2c4d";

function scriptedTransport(answers: Readonly<Record<string, unknown>>): {
  readonly transport: Transport;
  readonly methods: string[];
} {
  const methods: string[] = [];
  const encoder = new TextEncoder();
  const decoder = new TextDecoder();
  let controller: ReadableStreamDefaultController<Uint8Array> | undefined;
  let buffer = "";

  const readable = new ReadableStream<Uint8Array>({
    start(ctrl) {
      controller = ctrl;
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
        if (!isRecord(parsed) || typeof parsed["method"] !== "string") continue;
        const method = parsed["method"];
        methods.push(method);
        const id = parsed["id"];
        if (typeof id !== "number" && typeof id !== "string") continue;
        const result =
          method === "hello"
            ? {
                protocol_version: "0.1",
                product: "collie",
                product_version: "0.0.0",
                engine_instance: "lend-unit-instance",
              }
            : (answers[method] ?? {});
        controller?.enqueue(encoder.encode(`${JSON.stringify({ jsonrpc: "2.0", id, result })}\n`));
      }
    },
    close() {
      controller?.close();
    },
  });

  return { transport: { readable, writable }, methods };
}

async function failure(promise: Promise<unknown>): Promise<unknown> {
  try {
    await promise;
  } catch (error) {
    return error;
  }
  throw new Error("expected promise to reject");
}

const ALL_EDGE_RUNTIMES: readonly EdgeRuntime[] = [
  "cloudflare_workers",
  "vercel_edge",
  "vercel_functions",
  "deno_deploy",
];

describe("CDPEndpoint", () => {
  test(
    "exposes url() and defensive headers(), redacts the token from string/inspect output, and closes idempotently and via await using",
    { tags: ["story:11-141", "story:11-142", "story:11-146"] },
    async () => {
      const url = "ws://127.0.0.1:49152/devtools/browser/page-1.lend-1";
      const { transport, methods } = scriptedTransport({
        "run.start": { run_id: "run-lend-1", lifecycle: "running", started_as: "new" },
        "run.new_page": { page_id: "page-1", session_id: "session-1" },
        "page.lend": {
          cdp_endpoint_id: "page-1.lend-1",
          url,
          headers: { Authorization: `Bearer ${CANARY_TOKEN}` },
        },
        "cdp_endpoint.close": {},
        "page.close": {},
        "run.stop": { run_id: "run-lend-1", lifecycle: "stopped" },
      });

      const connection = await ClientConnection.open({
        transport,
        needs: "collie",
        errorClasses: collieErrorClasses,
        operationNames: collieOperationNames,
      });
      try {
        const run = await connection.start();
        const page = await run.newPage();

        // Explicit idempotent close()
        const endpoint = await page.lend();
        expect(endpoint).toBeInstanceOf(CDPEndpoint);
        expect(endpoint.url()).toBe(url);
        expect(endpoint.url()).not.toContain(CANARY_TOKEN);
        expect(endpoint.headers()).toEqual({ Authorization: `Bearer ${CANARY_TOKEN}` });

        // Defensive copy of headers()
        const leaked: Record<string, string> = { ...endpoint.headers() };
        leaked["Authorization"] = "mutated";
        expect(endpoint.headers()["Authorization"]).toBe(`Bearer ${CANARY_TOKEN}`);

        // Token never appears in toString() or util.inspect()
        expect(endpoint.toString()).toContain(url);
        expect(endpoint.toString()).not.toContain(CANARY_TOKEN);
        expect(inspect(endpoint)).not.toContain(CANARY_TOKEN);

        await endpoint.close();
        await endpoint.close();
        expect(methods.filter((m) => m === "cdp_endpoint.close")).toHaveLength(1);

        // Scoped `await using` closes automatically and idempotently
        {
          await using scoped = await page.lend();
          expect(scoped.url()).toBe(url);
        }
        expect(methods.filter((m) => m === "cdp_endpoint.close")).toHaveLength(2);

        // Closing the parent page marks a still-open endpoint closed so close() sends nothing
        const parentOwned = await page.lend();
        await page.close();
        await parentOwned.close();
        expect(methods.filter((m) => m === "cdp_endpoint.close")).toHaveLength(2);
      } finally {
        await connection.close();
      }
    },
  );

  for (const runtime of ALL_EDGE_RUNTIMES) {
    test(
      `on ${runtime}: page.lend() fails with edge_handlers_unsupported before sending anything`,
      { tags: ["story:11-7", "story:11-146", "error:edge_handlers_unsupported"] },
      async () => {
        const { transport, methods } = scriptedTransport({
          "run.start": { run_id: "run-edge-lend", lifecycle: "running", started_as: "new" },
          "run.new_page": { page_id: "page-edge-1", session_id: "session-edge-1" },
          "run.stop": { run_id: "run-edge-lend", lifecycle: "stopped" },
        });
        const connection = await ClientConnection.open({
          transport,
          needs: "collie",
          errorClasses: collieErrorClasses,
          operationNames: collieOperationNames,
          edgeRuntime: runtime,
        });
        try {
          const run = await connection.start();
          const page = await run.newPage();

          const refused = await failure(page.lend());
          expect(refused).toBeInstanceOf(EdgeHandlersUnsupportedError);
          expect(refused).toMatchObject({
            code: "edge_handlers_unsupported",
            group: "program",
            retryable: false,
            operation: "page.lend",
            message: expect.stringContaining("page.lend"),
            fix: expect.stringContaining("Recipe on the Daemon"),
            details: {
              handler_kind: "lent_page",
              runtime,
              operation: "page.lend",
            },
            typedDetails: {
              handlerKind: "lent_page",
              runtime,
            },
          });
          expect(methods).not.toContain("page.lend");
        } finally {
          await connection.close();
        }
      },
    );
  }
});

// On-demand n8n and Activepieces integration streaming & subprocess benchmarks
// using `mitata` and Event Loop Utilization (Spec #4664 / #4711). Runs strictly
// outside fast PR merge gates:
//   pnpm run bench:integrations
import { execFile } from "node:child_process";
import { createHmac } from "node:crypto";
import { createServer, type IncomingMessage, type ServerResponse } from "node:http";
import { createRequire } from "node:module";
import type { AddressInfo } from "node:net";
import { performance } from "node:perf_hooks";
import { promisify } from "node:util";
import { bench, group, run } from "mitata";
import { IntegrationHttpClient } from "../../integrations/collie/core/src/index.ts";
import type {
  callCollieRpc as CallCollieRpcFn,
  CollieHttpHelper,
  verifyStandardWebhookSignature as VerifyStandardWebhookSignatureFn,
} from "../../integrations/collie/n8n/nodes/GoodfetchCollie/rpc.ts";

const execFileAsync = promisify(execFile);

interface N8nRpcModule {
  readonly callCollieRpc: typeof CallCollieRpcFn;
  readonly verifyStandardWebhookSignature: typeof VerifyStandardWebhookSignatureFn;
}

const require = createRequire(import.meta.url);

function isN8nRpcModule(value: unknown): value is N8nRpcModule {
  return (
    typeof value === "object" &&
    value !== null &&
    "callCollieRpc" in value &&
    typeof value.callCollieRpc === "function" &&
    "verifyStandardWebhookSignature" in value &&
    typeof value.verifyStandardWebhookSignature === "function"
  );
}

function loadN8nRpcModule(): N8nRpcModule {
  const loaded: unknown = require("../../integrations/collie/n8n/dist/nodes/GoodfetchCollie/rpc.js");
  if (!isN8nRpcModule(loaded)) {
    throw new Error(
      "Compiled n8n RPC module missing expected exports; run `pnpm --filter @goodfetch/n8n-nodes-collie run build` first",
    );
  }
  return loaded;
}

function normalizeHeaders(raw: unknown): Record<string, string> | undefined {
  if (typeof raw !== "object" || raw === null) {
    return undefined;
  }
  const headers: Record<string, string> = {};
  for (const [key, value] of Object.entries(raw)) {
    if (typeof value === "string") {
      headers[key] = value;
    } else if (typeof value === "number" || typeof value === "boolean") {
      headers[key] = String(value);
    } else if (Array.isArray(value)) {
      headers[key] = value.map(String).join(", ");
    }
  }
  return headers;
}

const { callCollieRpc, verifyStandardWebhookSignature } = loadN8nRpcModule();

async function startMockDaemon(): Promise<{ baseUrl: string; close(): Promise<void> }> {
  const server = createServer((req: IncomingMessage, res: ServerResponse) => {
    const chunks: Buffer[] = [];
    req.on("data", (chunk: Buffer) => chunks.push(chunk));
    req.on("end", () => {
      const bodyText = Buffer.concat(chunks).toString("utf8");
      const parsed: unknown = bodyText.length > 0 ? JSON.parse(bodyText) : {};
      const id = typeof parsed === "object" && parsed !== null && "id" in parsed ? parsed.id : 1;
      res.writeHead(200, { "content-type": "application/json" });
      res.end(
        JSON.stringify({
          jsonrpc: "2.0",
          id,
          result: { status: "ok", items: [1, 2, 3, 4] },
        }),
      );
    });
  });

  await new Promise<void>((resolveListen) => {
    server.listen(0, "127.0.0.1", () => resolveListen());
  });
  const address = server.address();
  if (address === null || typeof address === "string") {
    throw new Error("unexpected loopback server address");
  }
  const { port }: AddressInfo = address;
  return {
    baseUrl: `http://127.0.0.1:${port}`,
    close: () =>
      new Promise<void>((resolveClose, rejectClose) => {
        server.closeAllConnections();
        server.close((err) => (err ? rejectClose(err) : resolveClose()));
      }),
  };
}

const daemon = await startMockDaemon();
const n8nHelper: CollieHttpHelper = {
  async httpRequest(options) {
    const headers = normalizeHeaders(options.headers);
    const response = await fetch(options.url, {
      method: options.method ?? "POST",
      ...(headers !== undefined ? { headers } : {}),
      body: typeof options.body === "string" ? options.body : JSON.stringify(options.body),
    });
    return response.json();
  },
};

const activepiecesClient = new IntegrationHttpClient({
  baseUrl: daemon.baseUrl,
  token: "bench-token",
  protocolVersion: "0.1",
  product: "collie",
});

const webhookSecret = Buffer.from("goodfetch-bench-webhook-secret-32b").toString("base64");
const webhookId = "msg_bench_001";
const webhookTimestamp = String(Math.floor(Date.now() / 1000));
const webhookBody = JSON.stringify({ event: "run.finished", run_id: "r-1", records: 250 });
const webhookSig = `v1,${createHmac("sha256", Buffer.from(webhookSecret, "base64"))
  .update(`${webhookId}.${webhookTimestamp}.${webhookBody}`)
  .digest("base64")}`;

const eluBefore = performance.eventLoopUtilization();

try {
  group("n8n & Activepieces HTTP JSON-RPC + webhook throughput", () => {
    bench("n8n: callCollieRpc over loopback HTTP", async () => {
      await callCollieRpc({
        helpers: n8nHelper,
        credentials: {
          baseUrl: daemon.baseUrl,
          token: "bench-token",
          protocolVersion: "0.1",
        },
        method: "daemon.status",
        params: {},
      });
    });

    bench("n8n: verifyStandardWebhookSignature (HMAC-SHA256)", async () => {
      await verifyStandardWebhookSignature({
        secret: `whsec_${webhookSecret}`,
        headers: {
          "webhook-id": webhookId,
          "webhook-timestamp": webhookTimestamp,
          "webhook-signature": webhookSig,
        },
        rawBody: webhookBody,
      });
    });

    bench("Activepieces: IntegrationHttpClient.call over loopback HTTP", async () => {
      await activepiecesClient.call("daemon.status", {});
    });
  });

  await run();
  await new Promise<void>((resolveTick) => {
    setImmediate(resolveTick);
  });

  const subprocessStart = performance.now();
  await execFileAsync(process.execPath, [
    "--input-type=module",
    "-e",
    `const r = await fetch(${JSON.stringify(`${daemon.baseUrl}/v1/rpc`)}, { method: "POST", body: JSON.stringify({ jsonrpc: "2.0", id: 1, method: "daemon.status", params: {} }) }); if (!r.ok) process.exit(1);`,
  ]);
  const subprocessMs = performance.now() - subprocessStart;
  const eluDelta = performance.eventLoopUtilization(eluBefore);
  process.stdout.write(
    `\nSubprocess round-trip: ${subprocessMs.toFixed(2)}ms | ELU: ${(eluDelta.utilization * 100).toFixed(2)}% (active=${eluDelta.active.toFixed(2)}ms, idle=${eluDelta.idle.toFixed(2)}ms)\n`,
  );
} finally {
  await daemon.close();
}

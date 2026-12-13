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

const execFileAsync = promisify(execFile);
import { IntegrationHttpClient } from "../../integrations/collie/core/src/index.ts";
import type {
  callCollieRpc as CallCollieRpcFn,
  CollieHttpHelper,
  verifyStandardWebhookSignature as VerifyStandardWebhookSignatureFn,
} from "../../integrations/collie/n8n/nodes/GoodfetchCollie/rpc.ts";

interface N8nRpcModule {
  readonly callCollieRpc: typeof CallCollieRpcFn;
  readonly verifyStandardWebhookSignature: typeof VerifyStandardWebhookSignatureFn;
}

const require = createRequire(import.meta.url);

function loadN8nRpcModule(): N8nRpcModule {
  const loaded: unknown = require("../../integrations/collie/n8n/dist/nodes/GoodfetchCollie/rpc.js");
  if (
    typeof loaded !== "object" ||
    loaded === null ||
    !("callCollieRpc" in loaded) ||
    typeof loaded.callCollieRpc !== "function" ||
    !("verifyStandardWebhookSignature" in loaded) ||
    typeof loaded.verifyStandardWebhookSignature !== "function"
  ) {
    throw new Error(
      "Compiled n8n RPC module missing expected exports; run `pnpm --filter @goodfetch/n8n-nodes-collie run build` first",
    );
  }
  return {
    callCollieRpc: loaded.callCollieRpc as typeof CallCollieRpcFn,
    verifyStandardWebhookSignature:
      loaded.verifyStandardWebhookSignature as typeof VerifyStandardWebhookSignatureFn,
  };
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
    const response = await fetch(options.url, {
      method: options.method ?? "POST",
      headers: options.headers as Record<string, string>,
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

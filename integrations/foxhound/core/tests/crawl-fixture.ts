// Shared test fixture for Foxhound Integration tests (spec #611, issues 1524
// and 1525): runs a declared code-free crawl of Proving ground task `catalog/1`
// over the Daemon's protocol socket (as a person surface, so `politeness.domain.delay: 0`
// is allowed) to commit 100 real `products` Records for the HTTP Integration
// actions (`get-records`, `export-dataset`) and oracle checks.
import { createConnection, type Socket } from "node:net";
import {
  taskStartUrl,
  type DaemonDescription,
  type ProvingGroundDescription,
} from "@goodfetch/test-support";

export const CATALOG_TASK = "catalog/1" as const;

const CATALOG_DECLARATION = {
  labels: [
    {
      name: "listing",
      follow: [
        { links: "a[rel=next]", label: "listing" },
        { links: "li.product a", label: "product" },
      ],
    },
    {
      name: "product",
      extract: [
        {
          dataset: "products",
          fields: {
            id: { locator: { kind: "css", selector: ".id" } },
            name: { locator: { kind: "css", selector: "h1.name" } },
            price: { locator: { kind: "css", selector: ".price" }, attribute: "data-price" },
          },
        },
      ],
    },
  ],
  datasets: [
    {
      name: "products",
      schema: {
        type: "object",
        properties: {
          id: { type: "string" },
          name: { type: "string" },
          price: { type: "string" },
        },
        required: ["id", "name", "price"],
      },
      key: ["id"],
    },
  ],
  settings: {
    fetch: { tier: "http" },
    politeness: { domain: { delay: 0 } },
  },
};

const LOOPBACK_TCP_RE = /^(?:\[(::1)\]|(127\.\d+\.\d+\.\d+|localhost)):(\d+)$/;

function connectDaemonSocket(endpoint: string): Socket {
  const match = LOOPBACK_TCP_RE.exec(endpoint);
  if (match !== null) {
    const host = match[1] ?? match[2];
    const portText = match[3];
    if (host !== undefined && portText !== undefined) {
      return createConnection({ host, port: Number.parseInt(portText, 10) });
    }
  }
  return createConnection(endpoint);
}

export async function runCatalogCrawlOnDaemon(options: {
  readonly daemon: DaemonDescription;
  readonly provingGround: ProvingGroundDescription;
  readonly runId: string;
  readonly thinWebhook?: {
    readonly url: string;
    readonly secret: string;
  };
}): Promise<string> {
  const startUrl = await taskStartUrl(options.provingGround, CATALOG_TASK);
  const socket = connectDaemonSocket(options.daemon.socket);
  socket.setEncoding("utf8");

  let buffer = "";
  const lines: string[] = [];
  let waiter: ((line: string) => void) | undefined;
  let failure: Error | undefined;
  let rejectWaiter: ((err: Error) => void) | undefined;

  const fail = (err: Error): void => {
    if (failure === undefined) {
      failure = err;
    }
    if (rejectWaiter !== undefined) {
      const reject = rejectWaiter;
      waiter = undefined;
      rejectWaiter = undefined;
      reject(err);
    }
  };

  const callerSecrets: Record<string, string> =
    options.thinWebhook === undefined
      ? {}
      : {
          thin_url: options.thinWebhook.url,
          thin_secret: options.thinWebhook.secret,
        };

  const send = (msg: Record<string, unknown>): void => {
    socket.write(`${JSON.stringify(msg)}\n`);
  };

  const maybeAnswerCallerRequest = (parsed: object): boolean => {
    if (Reflect.get(parsed, "method") !== "secrets.resolve") {
      return false;
    }
    const reqId = Reflect.get(parsed, "id");
    const params = Reflect.get(parsed, "params");
    const name =
      typeof params === "object" && params !== null ? Reflect.get(params, "name") : undefined;
    if (typeof name === "string" && name in callerSecrets) {
      send({
        jsonrpc: "2.0",
        id: reqId,
        result: { value: callerSecrets[name] },
      });
    } else {
      send({
        jsonrpc: "2.0",
        id: reqId,
        error: { code: -32602, message: `unknown caller secret ${String(name)}` },
      });
    }
    return true;
  };

  socket.on("data", (chunk: string) => {
    buffer += chunk;
    let nl = buffer.indexOf("\n");
    while (nl !== -1) {
      const line = buffer.slice(0, nl);
      buffer = buffer.slice(nl + 1);
      try {
        const parsed: unknown = JSON.parse(line);
        if (
          typeof parsed === "object" &&
          parsed !== null &&
          !Array.isArray(parsed) &&
          maybeAnswerCallerRequest(parsed)
        ) {
          nl = buffer.indexOf("\n");
          continue;
        }
      } catch {
        // Non-JSON line falls through to response parser.
      }
      if (waiter !== undefined) {
        const resolve = waiter;
        waiter = undefined;
        rejectWaiter = undefined;
        resolve(line);
      } else {
        lines.push(line);
      }
      nl = buffer.indexOf("\n");
    }
  });
  socket.on("error", fail);
  socket.on("close", () => fail(new Error("Daemon socket closed before answering")));

  const nextResponse = async (expectedId: number): Promise<Record<string, unknown>> => {
    for (;;) {
      const queued = lines.shift();
      const raw =
        queued !== undefined
          ? queued
          : failure !== undefined
            ? await Promise.reject<string>(failure)
            : await new Promise<string>((resolve, reject) => {
                waiter = resolve;
                rejectWaiter = reject;
              });
      const parsed: unknown = JSON.parse(raw);
      if (typeof parsed === "object" && parsed !== null && !Array.isArray(parsed)) {
        if (Reflect.get(parsed, "id") === expectedId) {
          const out: Record<string, unknown> = {};
          for (const [k, v] of Object.entries(parsed)) {
            out[k] = v;
          }
          return out;
        }
      }
    }
  };

  const resolveMap: Record<string, string[]> = {};
  for (const [host, addr] of Object.entries(options.provingGround.resolve)) {
    resolveMap[host] = [addr];
  }
  const privateRanges = Object.keys(resolveMap);
  if (options.thinWebhook !== undefined && !privateRanges.includes("127.0.0.1")) {
    privateRanges.push("127.0.0.1");
  }
  const crawlSettings: Record<string, unknown> = {
    network: { resolve: resolveMap },
    egress: { private_ranges: privateRanges },
  };
  if (options.thinWebhook !== undefined) {
    crawlSettings["sinks"] = {
      thin_hook: {
        type: "webhook",
        datasets: ["products"],
        destination: "caller:thin_url",
        webhook: {
          payload: "thin",
          signing_secret: "caller:thin_secret",
        },
      },
    };
  }

  try {
    await new Promise<void>((resolve, reject) => {
      socket.once("connect", resolve);
      socket.once("error", reject);
    });

    send({
      jsonrpc: "2.0",
      id: 1,
      method: "hello",
      params: {
        protocol_version: "0.1",
        surface: "rust",
        needs: "foxhound",
        product_version: "0.0.0",
        token: options.daemon.token,
      },
    });
    const helloReply = await nextResponse(1);
    if (!("result" in helloReply)) {
      throw new Error(`Daemon socket hello failed: ${JSON.stringify(helloReply)}`);
    }

    send({
      jsonrpc: "2.0",
      id: 2,
      method: "crawl.start",
      params: {
        run_id: options.runId,
        seeds: [{ url: startUrl, label: "listing" }],
        datasets: [],
        declaration: CATALOG_DECLARATION,
        settings: crawlSettings,
      },
    });
    const startReply = await nextResponse(2);
    if (!("result" in startReply)) {
      throw new Error(`Daemon socket crawl.start failed: ${JSON.stringify(startReply)}`);
    }

    let reqId = 3;
    const deadline = Date.now() + 30_000;
    while (Date.now() < deadline) {
      const id = reqId;
      reqId += 1;
      send({
        jsonrpc: "2.0",
        id,
        method: "run.progress",
        params: { run_id: options.runId },
      });
      const progressReply = await nextResponse(id);
      const result = Reflect.get(progressReply, "result");
      const lifecycle =
        typeof result === "object" && result !== null
          ? Reflect.get(result, "lifecycle")
          : undefined;
      if (lifecycle === "finished" || lifecycle === "stopped" || lifecycle === "failed") {
        if (lifecycle !== "finished") {
          throw new Error(`Daemon catalog crawl ended with lifecycle ${String(lifecycle)}`);
        }
        return options.runId;
      }
      await new Promise((resolve) => setTimeout(resolve, 100));
    }
    throw new Error(`timed out waiting for catalog crawl ${options.runId} to finish`);
  } finally {
    socket.destroy();
  }
}

export function extractRecordValues(records: readonly unknown[]): object[] {
  return records.map((entry) => {
    if (typeof entry !== "object" || entry === null || !("value" in entry)) {
      throw new TypeError(`expected DatasetRecord with value, got ${JSON.stringify(entry)}`);
    }
    const value = Reflect.get(entry, "value");
    if (typeof value !== "object" || value === null) {
      throw new TypeError(`expected Record object value, got ${JSON.stringify(value)}`);
    }
    return value;
  });
}

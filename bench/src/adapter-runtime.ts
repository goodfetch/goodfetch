// Shared JSON-line protocol runtime and Proving ground HTTP helpers for
// TypeScript competitor adapters in `bench/adapters/` (spec #152).
import { request as httpRequest } from "node:http";
import { createInterface } from "node:readline";
import { parserOf } from "./schema.ts";

/** One task delivered to an adapter's `run` method. */
export interface AdapterTask {
  readonly id: string;
  readonly family?: string | undefined;
  readonly kind: string;
  readonly start_url: string;
  readonly description?: string | undefined;
}

/** Prepared session state handed to an adapter. */
export interface PreparedContext {
  readonly provingGroundAddress: string;
  readonly concurrency: number;
}

/** Outcome returned from an adapter's `run` handler. */
export type AdapterRunResult =
  | { readonly status: "success"; readonly records: readonly unknown[] }
  | { readonly status: "unsupported"; readonly reason: string }
  | {
      readonly status: "failure";
      readonly records: readonly unknown[];
      readonly error: { readonly code: string };
    };

/** Definition of a competitor adapter driven by `serveCompetitorAdapter`. */
export interface CompetitorAdapterSpec {
  readonly capabilities: readonly string[];
  readonly maxConcurrency: number;
  prepare?(ctx: PreparedContext): Promise<void> | void;
  run(task: AdapterTask, ctx: PreparedContext): Promise<AdapterRunResult>;
  close?(): Promise<void> | void;
}

interface IncomingRequest {
  readonly id: number;
  readonly method: string;
  readonly params?: unknown;
}

const incomingRequest = parserOf<IncomingRequest>({
  type: "object",
  required: ["id", "method"],
  properties: {
    id: { type: "integer" },
    method: { type: "string" },
    params: true,
  },
});

interface PrepareParams {
  readonly proving_ground: { readonly address: string };
  readonly concurrency?: number;
}

const prepareParams = parserOf<PrepareParams>({
  type: "object",
  required: ["proving_ground"],
  properties: {
    proving_ground: {
      type: "object",
      required: ["address"],
      properties: { address: { type: "string" } },
    },
    concurrency: { type: "integer", minimum: 1 },
  },
});

interface RunParams {
  readonly task: AdapterTask;
}

const runParams = parserOf<RunParams>({
  type: "object",
  required: ["task"],
  properties: {
    task: {
      type: "object",
      required: ["id", "kind", "start_url"],
      properties: {
        id: { type: "string" },
        family: { type: "string" },
        kind: { type: "string" },
        start_url: { type: "string" },
        description: { type: "string" },
      },
    },
  },
});

function writeReply(id: number, result: unknown): void {
  process.stdout.write(`${JSON.stringify({ version: 1, id, result })}\n`);
}

function writeRefuse(id: number, error: unknown): void {
  const message = error instanceof Error ? error.message : String(error);
  process.stdout.write(`${JSON.stringify({ version: 1, id, error: message })}\n`);
}

async function answerRequest(id: number, work: Promise<unknown>): Promise<void> {
  try {
    writeReply(id, await work);
  } catch (error) {
    writeRefuse(id, error);
  }
}

/** Runs the bench JSON-line adapter protocol on stdin/stdout for `spec`. */
export function serveCompetitorAdapter(spec: CompetitorAdapterSpec): void {
  let ctx: PreparedContext | undefined;

  createInterface({ input: process.stdin }).on("line", (line) => {
    if (line.trim() === "") {
      return;
    }
    let message: IncomingRequest;
    try {
      message = incomingRequest.parse(JSON.parse(line), "adapter request");
    } catch (error) {
      writeRefuse(0, error);
      return;
    }
    switch (message.method) {
      case "hello":
        writeReply(message.id, {
          capabilities: spec.capabilities,
          max_concurrency: spec.maxConcurrency,
        });
        return;
      case "prepare": {
        void answerRequest(
          message.id,
          Promise.resolve().then(async () => {
            const parsed = prepareParams.parse(message.params, "prepare params");
            ctx = {
              provingGroundAddress: parsed.proving_ground.address,
              concurrency: parsed.concurrency ?? 1,
            };
            await spec.prepare?.(ctx);
            return {};
          }),
        );
        return;
      }
      case "run": {
        void answerRequest(
          message.id,
          Promise.resolve().then(async () => {
            const parsed = runParams.parse(message.params, "run params");
            if (ctx === undefined) {
              throw new Error("run before prepare");
            }
            return await spec.run(parsed.task, ctx);
          }),
        );
        return;
      }
      case "close":
        void Promise.resolve()
          .then(() => spec.close?.())
          .catch(() => undefined)
          .finally(() => {
            process.stdout.write(
              `${JSON.stringify({ version: 1, id: message.id, result: {} })}\n`,
              () => {
                process.exit(0);
              },
            );
          });
        return;
      default:
        writeRefuse(message.id, `unknown method ${message.method}`);
    }
  });
}

/** Splits `host:port` into its host and numeric port. */
export function splitAddress(address: string): { readonly host: string; readonly port: number } {
  const sep = address.lastIndexOf(":");
  if (sep <= 0) {
    throw new Error(`invalid proving_ground address: ${address}`);
  }
  const rawPort = address.slice(sep + 1);
  if (!/^\d+$/.test(rawPort)) {
    throw new Error(`invalid proving_ground port: ${address}`);
  }
  const port = Number(rawPort);
  if (!Number.isInteger(port) || port < 1 || port > 65535) {
    throw new Error(`invalid proving_ground port: ${address}`);
  }
  return { host: address.slice(0, sep), port };
}

/** Fetches `url` through the Proving ground's loopback address with its original `Host` header. */
export function fetchProvingGroundPage(
  url: URL,
  provingGroundAddress: string,
  options?: {
    readonly method?: string | undefined;
    readonly headers?: Readonly<Record<string, string>> | undefined;
    readonly body?: string | undefined;
  },
): Promise<{
  readonly status: number;
  readonly body: string;
  readonly headers: Readonly<Record<string, string | string[] | undefined>>;
}> {
  const { host, port } = splitAddress(provingGroundAddress);
  return new Promise((resolve, reject) => {
    const req = httpRequest(
      {
        host,
        port,
        method: options?.method ?? "GET",
        path: `${url.pathname}${url.search}`,
        headers: {
          host: url.host,
          connection: "close",
          ...options?.headers,
        },
      },
      (res) => {
        let body = "";
        res.setEncoding("utf8");
        res.on("data", (chunk: string) => {
          body += chunk;
        });
        res.on("end", () => {
          resolve({ status: res.statusCode ?? 0, body, headers: res.headers });
        });
      },
    );
    req.on("error", reject);
    if (options?.body !== undefined) {
      req.write(options.body);
    }
    req.end();
  });
}

/** One extracted catalog product record. */
export interface CatalogProductRecord {
  readonly id: string;
  readonly name: string;
  readonly price: string;
}

/** Extracts all product records and the optional `rel="next"` href from a catalog listing HTML page. */
export function parseCatalogListingHtml(html: string): {
  readonly records: readonly CatalogProductRecord[];
  readonly nextHref: string | null;
} {
  const records: CatalogProductRecord[] = [];
  const itemPattern =
    /<li class="product" data-id="([^"]+)"><a href="[^"]+">([^<]+)<\/a>\s*<span class="price">\$([0-9]+\.[0-9]{2})<\/span><\/li>/g;
  for (const match of html.matchAll(itemPattern)) {
    const id = match[1];
    const name = match[2];
    const price = match[3];
    if (id !== undefined && name !== undefined && price !== undefined) {
      records.push({ id, name, price });
    }
  }
  const nextMatch = /<a rel="next" href="([^"]+)">/.exec(html);
  return { records, nextHref: nextMatch?.[1] ?? null };
}

/** Extracts a single product record from a catalog product detail HTML page. */
export function parseCatalogProductHtml(html: string): CatalogProductRecord {
  const id = /<article class="product" data-id="([^"]+)"/.exec(html)?.[1] ?? "";
  const name = /<h1 class="name">([^<]+)<\/h1>/.exec(html)?.[1] ?? "";
  const price = /data-price="([^"]+)"/.exec(html)?.[1] ?? "";
  return { id, name, price };
}

/** Extracts all product records from an `extraction/5` (`/huge`) table HTML page. */
export function parseExtractionHugeHtml(html: string): readonly CatalogProductRecord[] {
  const records: CatalogProductRecord[] = [];
  const rowPattern =
    /<tr class="product" data-id="([^"]+)"><td class="name">([^<]+)<\/td><td class="price">\$([0-9]+\.[0-9]{2})<\/td>/g;
  for (const match of html.matchAll(rowPattern)) {
    const id = match[1];
    const name = match[2];
    const price = match[3];
    if (id !== undefined && name !== undefined && price !== undefined) {
      records.push({ id, name, price });
    }
  }
  return records;
}

/** Extracts records from an `extract` task page (supports `catalog/2` and `extraction/5`). */
export function parseExtractPageHtml(html: string): readonly CatalogProductRecord[] {
  if (html.includes('<tr class="product"')) {
    return parseExtractionHugeHtml(html);
  }
  return [parseCatalogProductHtml(html)];
}

/** Crawls a Proving ground catalog listing from `startUrl` over HTTP. */
export async function crawlCatalogHttp(
  startUrl: string,
  provingGroundAddress: string,
): Promise<readonly CatalogProductRecord[]> {
  const seen = new Set<string>();
  const all: CatalogProductRecord[] = [];
  let current: URL | null = new URL(startUrl);
  while (current !== null && !seen.has(current.href)) {
    seen.add(current.href);
    const { body } = await fetchProvingGroundPage(current, provingGroundAddress);
    const { records, nextHref } = parseCatalogListingHtml(body);
    all.push(...records);
    current = nextHref !== null ? new URL(nextHref, current) : null;
  }
  return all;
}

/** Extracts a single Proving ground catalog product page over HTTP. */
export async function extractCatalogProductHttp(
  startUrl: string,
  provingGroundAddress: string,
): Promise<readonly CatalogProductRecord[]> {
  const { body } = await fetchProvingGroundPage(new URL(startUrl), provingGroundAddress);
  return [parseCatalogProductHtml(body)];
}

/** One portal listing record (`id` and `price`). */
export interface PortalItemRecord {
  readonly id: string;
  readonly price: string;
}

/** Crawls a Proving ground portal listing (`portal/6`) over HTTP. */
export async function crawlPortalListingHttp(
  startUrl: string,
  provingGroundAddress: string,
): Promise<readonly PortalItemRecord[]> {
  const seen = new Set<string>();
  const all: PortalItemRecord[] = [];
  let current: URL | null = new URL(startUrl);
  while (current !== null && !seen.has(current.href)) {
    seen.add(current.href);
    const { body } = await fetchProvingGroundPage(current, provingGroundAddress);
    const articlePattern = /<article data-id="([^"]+)" data-price="([^"]+)">/g;
    for (const match of body.matchAll(articlePattern)) {
      const id = match[1];
      const price = match[2];
      if (id !== undefined && price !== undefined) {
        all.push({ id, price });
      }
    }
    const nextMatch =
      /<a[^>]+(?:rel="next"|class="next")[^>]+href="([^"]+)"/.exec(body) ??
      /<a[^>]+href="([^"]+)"[^>]+(?:rel="next"|class="next")/.exec(body);
    current = nextMatch?.[1] !== undefined ? new URL(nextMatch[1], current) : null;
  }
  return all;
}

/** Submits a Proving ground catalog order form (`catalog/3`) over HTTP. */
export async function submitCatalogOrderHttp(
  startUrl: string,
  provingGroundAddress: string,
): Promise<readonly unknown[]> {
  const target = new URL(startUrl);
  const { body } = await fetchProvingGroundPage(target, provingGroundAddress);
  const action = /<form[^>]+action="([^"]+)"/.exec(body)?.[1] ?? "/orders";
  const product = /<input[^>]+name="product"[^>]+value="([^"]+)"/.exec(body)?.[1] ?? "";
  const postUrl = new URL(action, target);
  const payload = `product=${encodeURIComponent(product)}`;
  const { status } = await fetchProvingGroundPage(postUrl, provingGroundAddress, {
    method: "POST",
    headers: {
      "content-type": "application/x-www-form-urlencoded",
      "content-length": String(Buffer.byteLength(payload)),
    },
    body: payload,
  });
  if (status < 200 || status >= 400) {
    throw new Error(`order form submission failed with status ${status}`);
  }
  return [];
}

/** Shared handler for browser-automation competitor tasks (portal, catalog order/extract). */
export async function runBrowserAutomationTask(
  toolName: string,
  task: AdapterTask,
  ctx: PreparedContext,
): Promise<AdapterRunResult> {
  if (task.kind === "crawl" && task.id.startsWith("portal/")) {
    const records = await crawlPortalListingHttp(task.start_url, ctx.provingGroundAddress);
    return { status: "success", records };
  }
  if (task.kind === "submit" && task.id.startsWith("catalog/")) {
    const records = await submitCatalogOrderHttp(task.start_url, ctx.provingGroundAddress);
    return { status: "success", records };
  }
  if (task.kind === "extract" && task.id.startsWith("catalog/")) {
    const records = await extractCatalogProductHttp(task.start_url, ctx.provingGroundAddress);
    return { status: "success", records };
  }
  return {
    status: "unsupported",
    reason: `${toolName} does not handle task ${task.id} (${task.kind})`,
  };
}

// Shared internal helper for Foxhound's TypeScript framework adapters
// (ADRs 0011, 0070, 0095 and 0099; spec #611): bridges streaming operations
// such as `run.records` onto a single tool-call response matching the MCP
// server's `call_records` shape (`{ count, records, truncated? }`).
//
// Zero runtime package imports so it resolves cleanly from every adapter
// package's own `node_modules` (matching `adapters/collie/shared/index.ts`).
import { toJsonValue, type ReadonlyJsonValue } from "../../collie/shared/index.ts";

/** Maximum committed Records returned by one `run_records` tool call, matching `goodfetch-mcp`. */
const MAX_RECORDS_PER_CALL = 200;

/** Minimal structural shape of a `CrawlRunView` returned by `Foxhound.openCrawlRun`. */
export interface FoxhoundRunViewLike {
  records(
    dataset: { readonly name: string },
    options?: {
      readonly after?: number | undefined;
      readonly signal?: AbortSignal | undefined;
    },
  ): AsyncIterable<unknown>;
  close(): void | Promise<void>;
}

/** Connection surface accepted by Foxhound's framework adapters. */
export interface FoxhoundToolConnection {
  call(
    operation: string,
    params?: Readonly<Record<string, ReadonlyJsonValue>>,
    options?: { readonly signal?: AbortSignal | undefined; readonly form?: "tool" | undefined },
  ): Promise<ReadonlyJsonValue>;
  readonly openCrawlRun?:
    | ((runId: string) => FoxhoundRunViewLike | Promise<FoxhoundRunViewLike>)
    | undefined;
}

/**
 * Invokes one Foxhound MCP operation over `connection`.
 *
 * For `run.records` (a credit-gated streaming RPC), reads through
 * `openCrawlRun().records()` when the connection supports it, collecting up to
 * {@link MAX_RECORDS_PER_CALL} Records into `{ count, records, truncated? }` so
 * tool callers never stall waiting on `$/credit`.
 */
export async function callFoxhoundOperation(
  connection: FoxhoundToolConnection,
  operation: string,
  params: Readonly<Record<string, ReadonlyJsonValue>>,
  options: { readonly signal?: AbortSignal | undefined; readonly form?: "tool" | undefined } = {},
  makeDataset: (name: string) => { readonly name: string } = (name) => ({ name }),
): Promise<ReadonlyJsonValue> {
  if (operation === "run.records" && typeof connection.openCrawlRun === "function") {
    const runId = typeof params["run_id"] === "string" ? params["run_id"] : "";
    const datasetName = typeof params["dataset"] === "string" ? params["dataset"] : "";
    const after = typeof params["after"] === "number" ? params["after"] : undefined;
    const view = await connection.openCrawlRun(runId);
    try {
      const records: ReadonlyJsonValue[] = [];
      let truncated = false;
      for await (const record of view.records(makeDataset(datasetName), {
        after,
        signal: options.signal,
      })) {
        if (records.length >= MAX_RECORDS_PER_CALL) {
          truncated = true;
          break;
        }
        records.push(toJsonValue(record));
      }
      return truncated
        ? { count: records.length, records, truncated: true }
        : { count: records.length, records };
    } finally {
      await view.close();
    }
  }
  return connection.call(operation, params, options);
}

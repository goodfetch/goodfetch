// Shared internal helper for Foxhound's TypeScript framework adapters
// (ADRs 0011, 0070, 0095 and 0099; spec #611): bridges streaming operations
// such as `run.records` onto a single tool-call response matching the MCP
// server's `call_records` shape (`{ count, records, truncated? }`).
//
// Zero runtime package imports so it resolves cleanly from every adapter
// package's own `node_modules` (matching `adapters/collie/shared/index.ts`).
import { toJsonValue, type ReadonlyJsonValue } from "../../collie/shared/index.ts";

/** Maximum committed Records returned by one `run_records` tool call, matching `goodfetch-mcp` (`MAX_RECORDS_PER_CALL`). */
const MAX_RECORDS_PER_CALL = 10_000;

/** Minimal structural shape of a `CrawlRunView` returned by `Foxhound.openCrawlRun`. */
export interface FoxhoundRunViewLike {
  records(
    dataset: { readonly name: string },
    options?: {
      readonly after?: number | undefined;
      readonly through?: number | undefined;
      readonly wall?: boolean | undefined;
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

function isPlainObject(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

/**
 * Invokes one Foxhound MCP operation over `connection`.
 *
 * For `run.records` (a credit-gated streaming RPC), forwards `after`, `through`,
 * and `wall` through `openCrawlRun().records()` when the connection supports it,
 * bounding omitted `through` by `dataset.page`'s committed ceiling so live Runs
 * never stall waiting for completion, and collecting up to
 * {@link MAX_RECORDS_PER_CALL} Records into `{ count, records, truncated? }`.
 */
export async function callFoxhoundOperation(
  connection: FoxhoundToolConnection,
  operation: string,
  params: Readonly<Record<string, ReadonlyJsonValue>>,
  options: { readonly signal?: AbortSignal | undefined; readonly form?: "tool" | undefined } = {},
): Promise<ReadonlyJsonValue> {
  if (operation === "run.records" && typeof connection.openCrawlRun === "function") {
    const runId = typeof params["run_id"] === "string" ? params["run_id"] : "";
    const datasetName = typeof params["dataset"] === "string" ? params["dataset"] : "";
    const after = typeof params["after"] === "number" ? params["after"] : undefined;
    const explicitThrough = typeof params["through"] === "number" ? params["through"] : undefined;
    const wall = typeof params["wall"] === "boolean" ? params["wall"] : undefined;

    let effectiveThrough = explicitThrough;
    if (effectiveThrough === undefined) {
      const page = await connection.call(
        "dataset.page",
        { run_id: runId, dataset: datasetName, columns: [], limit: 1 },
        options,
      );
      if (isPlainObject(page) && typeof page["through"] === "number") {
        effectiveThrough = page["through"];
      }
    }
    if (
      effectiveThrough !== undefined &&
      (effectiveThrough === 0 || (after !== undefined && after >= effectiveThrough))
    ) {
      return { count: 0, records: [] };
    }

    const view = await connection.openCrawlRun(runId);
    try {
      const records: ReadonlyJsonValue[] = [];
      let truncated = false;
      for await (const record of view.records(
        { name: datasetName },
        {
          after,
          through: effectiveThrough,
          wall,
          signal: options.signal,
        },
      )) {
        const recordNumber =
          isPlainObject(record) && typeof record["number"] === "number"
            ? record["number"]
            : undefined;
        if (
          effectiveThrough !== undefined &&
          recordNumber !== undefined &&
          recordNumber > effectiveThrough
        ) {
          break;
        }
        if (records.length >= MAX_RECORDS_PER_CALL) {
          truncated = true;
          break;
        }
        records.push(toJsonValue(record));
        if (
          effectiveThrough !== undefined &&
          recordNumber !== undefined &&
          recordNumber >= effectiveThrough
        ) {
          break;
        }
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

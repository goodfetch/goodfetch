// Shared internal helper for Foxhound's TypeScript framework adapters
// (ADRs 0011, 0070, 0095 and 0099; spec #611): bridges streaming operations
// such as `run.records` onto a single tool-call response matching the MCP
// server's `call_records` shape (`{ count, records, truncated? }`).
//
// Zero runtime package imports so it resolves cleanly from every adapter
// package's own `node_modules`.
import { toJsonValue, type ReadonlyJsonValue } from "../../shared/index.ts";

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

/** Read the last committed Record number once for a finite Dataset read. */
export async function readCommittedCeiling(
  connection: Partial<Pick<FoxhoundToolConnection, "call">>,
  runId: string,
  dataset: string,
  options: Parameters<FoxhoundToolConnection["call"]>[2],
): Promise<number | undefined> {
  if (typeof connection.call !== "function") {
    return undefined;
  }
  const page = await connection.call(
    "dataset.page",
    { run_id: runId, dataset, columns: [], limit: 1 },
    options,
  );
  return isPlainObject(page) && typeof page["through"] === "number" ? page["through"] : undefined;
}

/** An empty Dataset or a caught-up cursor needs no stream. */
export function recordsExhausted(after: number | undefined, through: number | undefined): boolean {
  return through !== undefined && (through === 0 || (after !== undefined && after >= through));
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

    const effectiveThrough =
      explicitThrough ?? (await readCommittedCeiling(connection, runId, datasetName, options));
    if (recordsExhausted(after, effectiveThrough)) {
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

/** Inclusive Record numbers, starting at 1. */
export interface RecordRange {
  readonly from: number;
  readonly to: number;
}

/** The engine caps each `dataset.page` response at 1,000 Records. */
export const MAX_RECORDS_PER_ANSWER = 1000;

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function isPositiveSafeInteger(value: unknown): value is number {
  return typeof value === "number" && Number.isSafeInteger(value) && value >= 1;
}

/** Each Integration reports the first invalid bound in its own error type. */
export function datasetPageParams(
  runId: string,
  dataset: string,
  { from, to }: RecordRange,
): Record<string, string | number> | "from" | "to" {
  if (!isPositiveSafeInteger(from)) {
    return "from";
  }
  if (!isPositiveSafeInteger(to) || to < from) {
    return "to";
  }
  return {
    run_id: runId,
    dataset,
    through: to,
    limit: Math.min(to - from + 1, MAX_RECORDS_PER_ANSWER),
    ...(from > 1 ? { after: from - 1 } : {}),
  };
}

export interface RecordsAnswer {
  readonly dataset: string;
  readonly from: number;
  readonly to: number;
  readonly records: readonly unknown[];
  /** The first Record number still to read, or `null` at the end of the range. */
  readonly next: number | null;
}

export function recordsAnswer(
  dataset: string,
  range: RecordRange,
  page: Readonly<Record<string, unknown>>,
): RecordsAnswer {
  const records: readonly unknown[] = Array.isArray(page["records"]) ? page["records"] : [];
  const last = records.length > 0 ? records[records.length - 1] : undefined;
  const lastNumber =
    isRecord(last) && typeof last["number"] === "number" ? last["number"] : undefined;
  const pageNext = page["next"];
  const next =
    typeof pageNext === "number" && pageNext < range.to && records.length > 0 ? pageNext + 1 : null;
  return { dataset, from: range.from, to: lastNumber ?? range.to, records, next };
}

/** A thin webhook Sink's `records.available` payload (ADRs 0026, 0027). */
export interface RecordsAvailablePayload extends RecordRange {
  readonly type: "records.available";
  readonly run_id: string;
  readonly dataset: string;
  readonly count: number;
  readonly fetch_url: string;
  readonly run_epoch?: number | undefined;
}

/** A resumed Run can deliver a new epoch and a different end for the same range. */
export function recordsAvailableDedupKey(
  payload: Pick<RecordsAvailablePayload, "run_id" | "dataset" | "from">,
): string {
  return `${payload.run_id}\0${payload.dataset}\0${String(payload.from)}`;
}

/** Accept a direct payload or the Sink envelope, whose epoch belongs to the outer object. */
export function parseRecordsAvailablePayload(body: unknown): RecordsAvailablePayload | undefined {
  if (!isRecord(body)) {
    return undefined;
  }
  const runEpoch =
    typeof body["run_epoch"] === "number" && Number.isSafeInteger(body["run_epoch"])
      ? body["run_epoch"]
      : undefined;
  const candidate = isRecord(body["data"]) ? body["data"] : body;
  if (candidate["type"] !== "records.available") {
    return undefined;
  }
  const runId = candidate["run_id"];
  const dataset = candidate["dataset"];
  const from = candidate["from"];
  const to = candidate["to"];
  const count = candidate["count"];
  const fetchUrl = candidate["fetch_url"];
  if (
    typeof runId !== "string" ||
    runId.length === 0 ||
    typeof dataset !== "string" ||
    dataset.length === 0 ||
    !isPositiveSafeInteger(from) ||
    !isPositiveSafeInteger(to) ||
    to < from ||
    !isPositiveSafeInteger(count) ||
    typeof fetchUrl !== "string" ||
    fetchUrl.length === 0
  ) {
    return undefined;
  }
  return {
    type: "records.available",
    run_id: runId,
    dataset,
    from,
    to,
    count,
    fetch_url: fetchUrl,
    ...(runEpoch === undefined ? {} : { run_epoch: runEpoch }),
  };
}

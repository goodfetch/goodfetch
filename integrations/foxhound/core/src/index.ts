// A Collie engine must refuse a Foxhound Integration before its first action (ADR 0095).
import {
  verifyWebhook,
  type NotificationPayload,
  type VerifyWebhookOptions,
  type WebhookHeaders,
} from "@goodfetch/collie-client";
import { PROTOCOL_VERSION } from "@goodfetch/collie-client/generated";
import {
  checkStandardWebhookSignature,
  type StandardWebhookFailureReason,
} from "@goodfetch/collie-client/runtime";
import { CatalogClient, type IntegrationClientOptions } from "../../../shared/client.ts";
import { integrationFor, isRecord, ToolError, type Integration } from "../../../shared/errors.ts";
import { NotificationSubscription } from "../../../shared/notification.ts";
import * as errors from "./generated/error-groups.ts";

export { deliveryBody, firstDelivery } from "../../../shared/notification.ts";

export { KEPT_OFF_OPERATIONS as KEPT_OFF_INTEGRATION_OPERATIONS } from "@goodfetch/collie-client/mcp-tools";
export { PROTOCOL_VERSION as INTEGRATION_PROTOCOL_VERSION };
export {
  INTEGRATION_FORM,
  RPC_PATH,
  type IntegrationClientOptions,
  type SubscribeNotificationResult,
  type UnsubscribeNotificationResult,
} from "../../../shared/client.ts";
export type { IntegrationErrorEntry } from "../../../shared/errors.ts";

export const INTEGRATION_PRODUCT = "foxhound" as const;

/** The most Records one `get-records` answer carries (`dataset.page`'s cap). */
export const MAX_RECORDS_PER_ANSWER = 1000;

export interface IntegrationActionSpec {
  readonly id:
    | "start-recipe"
    | "start-catalog-run"
    | "get-run-report"
    | "get-run-progress"
    | "start-crawl"
    | "get-records"
    | "export-dataset";
  readonly operation:
    | "recipe.start"
    | "catalog_run.start"
    | "run.report"
    | "run.progress"
    | "dataset.page"
    | "run.export";
  readonly detached: boolean;
  readonly description: string;
}

export interface IntegrationTriggerSpec {
  readonly id: "notification" | "new-records";
  readonly subscribeOperation: "notification.subscribe" | null;
  readonly unsubscribeOperation: "notification.unsubscribe" | null;
  readonly description: string;
}

export const INTEGRATION_ACTIONS: readonly IntegrationActionSpec[] = [
  {
    id: "start-recipe",
    operation: "recipe.start",
    detached: true,
    description: "Start a detached Recipe run on the Foxhound Daemon.",
  },
  {
    id: "start-catalog-run",
    operation: "catalog_run.start",
    detached: true,
    description:
      "Start a detached code-free run on the Foxhound Daemon, a crawl included (`kind: crawl`).",
  },
  {
    id: "get-run-report",
    operation: "run.report",
    detached: false,
    description: "Read the Run report for a Foxhound Run.",
  },
  {
    id: "get-run-progress",
    operation: "run.progress",
    detached: false,
    description: "Read the current progress for a Foxhound Run.",
  },
  {
    id: "start-crawl",
    operation: "recipe.start",
    detached: true,
    description: "Start a detached crawl from a Recipe whose manifest names Foxhound.",
  },
  {
    id: "get-records",
    operation: "dataset.page",
    detached: false,
    description: "Read a range of committed Records of one Dataset of a crawl's Run.",
  },
  {
    id: "export-dataset",
    operation: "run.export",
    detached: false,
    description: "Export one Dataset of a crawl's Run whole, in a format.",
  },
] as const;

export const INTEGRATION_TRIGGERS: readonly IntegrationTriggerSpec[] = [
  {
    id: "notification",
    subscribeOperation: "notification.subscribe",
    unsubscribeOperation: "notification.unsubscribe",
    description: "Fire when a Foxhound Run emits a selected Notification event.",
  },
  {
    id: "new-records",
    subscribeOperation: null,
    unsubscribeOperation: null,
    description:
      "Fire when a Foxhound crawl commits a range of Records through a thin webhook Sink (`records.available`); changes no engine configuration.",
  },
] as const;

export class IntegrationToolError extends ToolError {}

const integration = integrationFor(
  INTEGRATION_PRODUCT,
  PROTOCOL_VERSION,
  IntegrationToolError,
  errors,
);
export const fixForErrorCode: Integration["fixForErrorCode"] = integration.fixForErrorCode;
export const mapCatalogError: Integration["mapCatalogError"] = integration.mapCatalogError;
export const parseRpcError: Integration["parseRpcError"] = integration.parseRpcError;

/** An inclusive range of Record numbers, from 1. */
export interface RecordRange {
  readonly from: number;
  readonly to: number;
}

/** What `get-records` answers: at most 1,000 Records of the range, and the
 * first number not returned, or `null` once the range is read. */
export interface RecordsAnswer {
  readonly dataset: string;
  readonly from: number;
  readonly to: number;
  readonly records: readonly unknown[];
  readonly next: number | null;
}

export type ExportFormat =
  | "json"
  | "jsonl"
  | "csv"
  | "xlsx"
  | "html_table"
  | "markdown"
  | "xml"
  | "parquet"
  | "avro"
  | "arrow_ipc"
  | "rss"
  | "atom";
export type ExportCompression = "none" | "gzip" | "zstd";

function invalidRange(message: string): IntegrationToolError {
  return new IntegrationToolError({
    code: "invalid_params",
    group: "program",
    fix: "Give `from` and `to` as whole Record numbers from 1, with `from` at most `to`.",
    message,
  });
}

/** Checks a range and returns the `dataset.page` params that read it, at most
 * `MAX_RECORDS_PER_ANSWER` Records. */
export function rangePageParams(
  runId: string,
  dataset: string,
  range: RecordRange,
): Record<string, unknown> {
  const { from, to } = range;
  if (!Number.isSafeInteger(from) || from < 1) {
    throw invalidRange(`\`from\` must be a whole number from 1, got ${String(from)}.`);
  }
  if (!Number.isSafeInteger(to) || to < from) {
    throw invalidRange(`\`to\` must be a whole number at least \`from\`, got ${String(to)}.`);
  }
  const params: Record<string, unknown> = {
    run_id: runId,
    dataset,
    through: to,
    limit: Math.min(to - from + 1, MAX_RECORDS_PER_ANSWER),
  };
  if (from > 1) {
    params["after"] = from - 1;
  }
  return params;
}

/** Reads a `dataset.page` answer as a `get-records` answer over `range`. */
export function recordsAnswer(
  dataset: string,
  range: RecordRange,
  page: Readonly<Record<string, unknown>>,
): RecordsAnswer {
  const records = Array.isArray(page["records"]) ? page["records"] : [];
  const lastRecord = records.length > 0 ? records[records.length - 1] : undefined;
  const lastNumber =
    isRecord(lastRecord) && typeof lastRecord["number"] === "number"
      ? lastRecord["number"]
      : undefined;
  const pageNext = page["next"];
  const next =
    typeof pageNext === "number" && pageNext < range.to && records.length > 0 ? pageNext + 1 : null;
  return { dataset, from: range.from, to: lastNumber ?? range.to, records, next };
}

export class IntegrationHttpClient extends CatalogClient {
  constructor(options: IntegrationClientOptions) {
    super(options, integration);
  }

  /** `start-crawl`: a Recipe whose manifest names Foxhound, started detached. */
  async startCrawl(params: {
    readonly recipe: string;
    readonly runId?: string | undefined;
    readonly tags?: readonly string[] | undefined;
    readonly settings?: Readonly<Record<string, unknown>> | undefined;
  }): Promise<Record<string, unknown>> {
    return this.startRecipe(params);
  }

  /** `get-records`: at most 1,000 committed Records of `range`, with `next`. */
  async getRecords(params: {
    readonly runId: string;
    readonly dataset: string;
    readonly range: RecordRange;
  }): Promise<RecordsAnswer> {
    const page = await this.call(
      "dataset.page",
      rangePageParams(params.runId, params.dataset, params.range),
    );
    return recordsAnswer(params.dataset, params.range, page);
  }

  /** `export-dataset`: the Export of one Dataset, whole, as `run.export` answers it. */
  async exportDataset(params: {
    readonly runId: string;
    readonly dataset: string;
    readonly format: ExportFormat;
    readonly compression?: ExportCompression | undefined;
  }): Promise<Record<string, unknown>> {
    const payload: Record<string, unknown> = {
      run_id: params.runId,
      dataset: params.dataset,
      format: params.format,
    };
    if (params.compression !== undefined) {
      payload["compression"] = params.compression;
    }
    return this.call("run.export", payload);
  }
}

export async function verifyNotificationDelivery(
  body: string | Uint8Array,
  headers: WebhookHeaders,
  secret: string | readonly string[],
  options?: VerifyWebhookOptions,
): Promise<NotificationPayload> {
  return verifyWebhook(body, headers, secret, options);
}

export const notificationSubscription: NotificationSubscription = new NotificationSubscription(
  INTEGRATION_PRODUCT,
  verifyNotificationDelivery,
);

/** A thin webhook Sink's `records.available` payload (ADRs 0026, 0027; spec #611, issue 1525). */
export interface RecordsAvailablePayload {
  readonly type: "records.available";
  readonly run_id: string;
  readonly dataset: string;
  readonly from: number;
  readonly to: number;
  readonly count: number;
  readonly fetch_url: string;
  readonly run_epoch?: number | undefined;
}

/** Deduplication key `(run_id, dataset, from)` for `new-records` triggers so a
 * resumed Run or retry never fires the same range twice. */
export function recordsAvailableDedupKey(
  payload: Pick<RecordsAvailablePayload, "run_id" | "dataset" | "from">,
): string {
  return `${payload.run_id}\0${payload.dataset}\0${String(payload.from)}`;
}

/** Parses and validates a `records.available` payload (accepting either the
 * Standard Webhooks Sink envelope `{ run_epoch, data }` or the direct payload
 * object); returns `undefined` when invalid. */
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
    typeof from !== "number" ||
    !Number.isSafeInteger(from) ||
    from < 1 ||
    typeof to !== "number" ||
    !Number.isSafeInteger(to) ||
    to < from ||
    typeof count !== "number" ||
    !Number.isSafeInteger(count) ||
    count < 1 ||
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

function webhookFailureError(reason: StandardWebhookFailureReason): IntegrationToolError {
  switch (reason) {
    case "missing_secret":
      return new IntegrationToolError({
        code: "webhook_invalid",
        group: "program",
        fix: "Configure the thin webhook Sink's `whsec_` signing secret or `whpk_` public key on the trigger.",
        message: "no webhook signing secret was provided",
      });
    case "invalid_endpoint":
      return new IntegrationToolError({
        code: "webhook_invalid",
        group: "program",
        fix: "Pass a non-empty endpoint ID without `.` when verifying `whpk_` `v2a` signatures.",
        message: "invalid webhook endpoint ID",
      });
    case "missing_header":
      return new IntegrationToolError({
        code: "webhook_invalid",
        group: "program",
        fix: "Ensure the thin webhook delivery carries `webhook-id`, `webhook-timestamp`, and `webhook-signature` headers.",
        message: "missing Standard Webhooks signature headers",
      });
    case "invalid_timestamp":
      return new IntegrationToolError({
        code: "webhook_invalid",
        group: "program",
        fix: "Check that `webhook-timestamp` is a Unix timestamp in whole seconds.",
        message: "invalid `webhook-timestamp` header",
      });
    case "timestamp_out_of_range":
      return new IntegrationToolError({
        code: "webhook_invalid",
        group: "program",
        fix: "Verify clock skew between the Foxhound Daemon and the workflow host.",
        message: "webhook timestamp is outside the allowed tolerance",
      });
    case "invalid_secret":
      return new IntegrationToolError({
        code: "webhook_invalid",
        group: "program",
        fix: "Configure a non-empty `whsec_` signing secret or 32-byte `whpk_` public key in canonical Base64.",
        message: "no valid webhook signing key was provided",
      });
    case "signature_mismatch":
      return new IntegrationToolError({
        code: "webhook_invalid",
        group: "program",
        fix: "Verify that the trigger's signing secret matches the thin webhook Sink's `webhook.signing_secret`.",
        message: "webhook signature did not match any trusted secret",
      });
    default: {
      const exhaustive: never = reason;
      return exhaustive;
    }
  }
}

/** Verifies a Standard Webhooks signed `records.available` thin-webhook Sink
 * delivery (fail-closed, supporting `v1` `whsec_` and `v2a` `whpk_`) and
 * returns its validated [`RecordsAvailablePayload`]. */
export async function verifyRecordsAvailableDelivery(
  body: string | Uint8Array,
  headers: WebhookHeaders,
  secret: string | readonly string[],
  options: VerifyWebhookOptions = {},
): Promise<RecordsAvailablePayload> {
  const check = await checkStandardWebhookSignature({
    rawBody: body,
    headers,
    secret,
    endpoint: options.endpoint,
    nowSeconds: options.at === undefined ? undefined : Math.floor(options.at.getTime() / 1000),
    toleranceSeconds:
      options.tolerance === undefined ? undefined : Math.floor(options.tolerance / 1000),
  });
  if (!check.ok) {
    throw webhookFailureError(check.reason);
  }

  let rawBody: string;
  if (typeof body === "string") {
    rawBody = body;
  } else {
    try {
      rawBody = new TextDecoder("utf-8", { fatal: true }).decode(body);
    } catch {
      throw new IntegrationToolError({
        code: "webhook_invalid",
        group: "program",
        fix: "Deliver a UTF-8 JSON `records.available` payload from a Foxhound thin webhook Sink.",
        message: "webhook delivery body is not valid UTF-8",
      });
    }
  }

  let parsedBody: unknown;
  try {
    parsedBody = JSON.parse(rawBody);
  } catch {
    throw new IntegrationToolError({
      code: "webhook_invalid",
      group: "program",
      fix: "Deliver a JSON `records.available` payload from a Foxhound thin webhook Sink.",
      message: "webhook body is not valid JSON",
    });
  }
  const payload = parseRecordsAvailablePayload(parsedBody);
  if (payload === undefined) {
    throw new IntegrationToolError({
      code: "webhook_invalid",
      group: "program",
      fix: "Deliver a `records.available` thin webhook payload carrying `run_id`, `dataset`, `from`, `to`, `count`, and `fetch_url`.",
      message: "webhook body is not a valid `records.available` payload",
    });
  }
  return payload;
}

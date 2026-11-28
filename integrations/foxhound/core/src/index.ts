// Shared generated Integration layer for Foxhound (ADRs 0027, 0056, 0070, 0095;
// spec #611, issue 1524).
//
// Announces form `catalog` and Product `foxhound` over the Daemon's HTTP
// listener (`POST /v1/rpc`), so a Foxhound Integration pointed at a Collie
// engine is refused with `not_in_product` before any action. Exposes Collie's
// four Integration actions (`start-catalog-run` widened to a code-free crawl),
// Foxhound's `start-crawl`, `get-records` (a range) and `export-dataset`, and
// the `notification` trigger, maps every catalog Error code to an
// `IntegrationToolError` with `code`, `group`, and `fix`, and verifies
// incoming Standard Webhooks deliveries through `@goodfetch/collie-client`'s
// `verifyWebhook`.
import {
  errorGroupOfProtocolFailure,
  errorGroupOfWireClass,
  verifyWebhook,
  type ErrorGroup,
  type NotificationPayload,
  type VerifyWebhookOptions,
  type WebhookHeaders,
} from "@goodfetch/collie-client";
import { KEPT_OFF_OPERATIONS } from "@goodfetch/collie-client/mcp-tools";

export const INTEGRATION_PRODUCT = "foxhound" as const;
export const INTEGRATION_FORM = "catalog" as const;
export const INTEGRATION_PROTOCOL_VERSION = "0.1" as const;
export const RPC_PATH = "/v1/rpc" as const;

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

export const KEPT_OFF_INTEGRATION_OPERATIONS: readonly string[] = KEPT_OFF_OPERATIONS;

const GROUP_FIX_GUIDANCE: Readonly<Record<ErrorGroup, string>> = {
  program: "Check the Integration's action inputs, settings, or parameters and try again.",
  refused: "Check the Daemon policy, limits, token, or approval rules before retrying.",
  page: "Inspect the Run trace and adjust the Recipe, selector, wait, or access mode.",
  model: "Check the Model provider configuration or switch to another model.",
  deadline_exceeded: "Increase the timeout or wait budget and try again.",
  unavailable: "Check that the Foxhound Daemon and network dependencies are reachable and retry.",
  internal: "Inspect the Foxhound Daemon logs and report the internal error if it persists.",
};

const VALID_GROUPS: ReadonlySet<string> = new Set<ErrorGroup>([
  "program",
  "refused",
  "page",
  "model",
  "deadline_exceeded",
  "unavailable",
  "internal",
]);

function normalizeGroup(raw: unknown): ErrorGroup {
  if (typeof raw === "string" && VALID_GROUPS.has(raw)) {
    switch (raw) {
      case "program":
      case "refused":
      case "page":
      case "model":
      case "deadline_exceeded":
      case "unavailable":
      case "internal":
        return raw;
    }
  }
  return "internal";
}

export interface IntegrationErrorEntry {
  readonly code: string;
  readonly group: ErrorGroup;
  readonly fix: string;
}

export class IntegrationToolError extends Error {
  readonly code: string;
  readonly group: ErrorGroup;
  readonly fix: string;
  readonly details: Readonly<Record<string, unknown>> | undefined;
  readonly httpStatus: number | undefined;

  constructor(init: {
    readonly code: string;
    readonly group: ErrorGroup;
    readonly fix: string;
    readonly message: string;
    readonly details?: Readonly<Record<string, unknown>> | undefined;
    readonly httpStatus?: number | undefined;
  }) {
    super(`[${init.code}] (${init.group}) ${init.message} Fix: ${init.fix}`);
    this.name = "IntegrationToolError";
    this.code = init.code;
    this.group = init.group;
    this.fix = init.fix;
    this.details = init.details;
    this.httpStatus = init.httpStatus;
  }
}

export function fixForErrorCode(code: string, group: ErrorGroup, message?: string): string {
  if (code === "unauthorized" || code === "token_invalid") {
    return "Verify the Daemon HTTP listener Bearer token in the Integration credentials.";
  }
  if (code === "protocol_version_unsupported") {
    return "Upgrade the Foxhound Integration or Daemon so their protocol versions match.";
  }
  if (code === "cdp_url_not_allowed") {
    return "Remove the loopback cdp_url; Integrations act for a model and cannot attach to local browsers.";
  }
  if (code === "setting_locked") {
    return "Remove locked settings (model keys, Secret bindings, prices) from Integration run parameters.";
  }
  if (code === "egress_refused") {
    return "Use a publicly reachable webhook or target URL allowed by the Daemon's egress policy.";
  }
  if (message !== undefined && message.trim().length > 0) {
    return `${GROUP_FIX_GUIDANCE[group]} (${code}: ${message.trim()})`;
  }
  return GROUP_FIX_GUIDANCE[group];
}

export function mapCatalogError(entry: {
  readonly code: string;
  readonly group: string;
  readonly description?: string | undefined;
}): IntegrationErrorEntry {
  const group = normalizeGroup(entry.group);
  return {
    code: entry.code,
    group,
    fix: fixForErrorCode(entry.code, group, entry.description),
  };
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

export function parseRpcError(body: unknown, httpStatus: number): IntegrationToolError {
  if (isRecord(body) && isRecord(body["error"])) {
    const rpcErr = body["error"];
    const data = isRecord(rpcErr["data"]) ? rpcErr["data"] : undefined;
    const rawCode =
      typeof data?.["code"] === "string"
        ? data["code"]
        : httpStatus === 401 || httpStatus === 403
          ? "unauthorized"
          : typeof rpcErr["code"] === "number"
            ? `jsonrpc_${rpcErr["code"]}`
            : "internal_error";
    const wireCode = typeof rpcErr["code"] === "number" ? rpcErr["code"] : undefined;
    const wireGroup =
      wireCode !== undefined
        ? (errorGroupOfWireClass[wireCode] ?? errorGroupOfProtocolFailure[wireCode])
        : undefined;
    const group =
      data?.["group"] !== undefined
        ? normalizeGroup(data["group"])
        : httpStatus === 401 || httpStatus === 403
          ? "refused"
          : wireGroup !== undefined
            ? wireGroup
            : "program";
    const message =
      typeof rpcErr["message"] === "string" ? rpcErr["message"] : `HTTP ${httpStatus} RPC error`;
    const explicitFix =
      typeof data?.["fix"] === "string" && data["fix"].trim().length > 0
        ? data["fix"]
        : fixForErrorCode(rawCode, group, message);
    const details = isRecord(data?.["details"]) ? data["details"] : data;
    return new IntegrationToolError({
      code: rawCode,
      group,
      fix: explicitFix,
      message,
      details,
      httpStatus,
    });
  }

  const code = httpStatus === 401 || httpStatus === 403 ? "unauthorized" : "unavailable";
  const group: ErrorGroup = httpStatus === 401 || httpStatus === 403 ? "refused" : "unavailable";
  const message = `Daemon HTTP listener returned status ${httpStatus}`;
  return new IntegrationToolError({
    code,
    group,
    fix: fixForErrorCode(code, group, message),
    message,
    httpStatus,
  });
}

export interface IntegrationClientOptions {
  readonly baseUrl: string;
  readonly token: string;
  readonly protocolVersion?: string | undefined;
  readonly fetchImpl?: typeof fetch | undefined;
}

export interface SubscribeNotificationResult {
  readonly channel: string;
  readonly created: boolean;
  readonly secret?: string | undefined;
}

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

export interface UnsubscribeNotificationResult {
  readonly channel: string;
  readonly removed: boolean;
}

export class IntegrationHttpClient {
  private readonly rpcUrl: string;
  private readonly token: string;
  private readonly protocolVersion: string;
  private readonly fetchImpl: typeof fetch;
  private nextId = 1;

  constructor(options: IntegrationClientOptions) {
    const trimmed = options.baseUrl.replace(/\/+$/, "");
    this.rpcUrl = trimmed.endsWith(RPC_PATH) ? trimmed : `${trimmed}${RPC_PATH}`;
    this.token = options.token;
    this.protocolVersion = options.protocolVersion ?? INTEGRATION_PROTOCOL_VERSION;
    this.fetchImpl = options.fetchImpl ?? globalThis.fetch;
  }

  async call(
    method: string,
    params: Record<string, unknown> = {},
  ): Promise<Record<string, unknown>> {
    const id = this.nextId;
    this.nextId += 1;

    let response: Response;
    try {
      response = await this.fetchImpl(this.rpcUrl, {
        method: "POST",
        headers: {
          Authorization: `Bearer ${this.token}`,
          "Content-Type": "application/json",
          "Goodfetch-Protocol": this.protocolVersion,
          "Goodfetch-Product": INTEGRATION_PRODUCT,
          "Goodfetch-Form": INTEGRATION_FORM,
        },
        body: JSON.stringify({
          jsonrpc: "2.0",
          id,
          method,
          params,
        }),
      });
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      throw new IntegrationToolError({
        code: "daemon_unreachable",
        group: "unavailable",
        fix: fixForErrorCode("daemon_unreachable", "unavailable", message),
        message,
      });
    }

    const text = await response.text();
    let body: unknown = null;
    if (text.trim().length > 0) {
      try {
        body = JSON.parse(text);
      } catch {
        body = null;
      }
    }

    if (!response.ok || (isRecord(body) && body["error"] !== undefined)) {
      throw parseRpcError(body, response.status);
    }

    if (!isRecord(body) || !isRecord(body["result"])) {
      throw new IntegrationToolError({
        code: "engine_output_invalid",
        group: "internal",
        fix: fixForErrorCode("engine_output_invalid", "internal"),
        message: "Daemon HTTP listener returned a non-object JSON-RPC result",
        httpStatus: response.status,
      });
    }

    return body["result"];
  }

  async startRecipe(params: {
    readonly recipe: string;
    readonly runId?: string | undefined;
    readonly tags?: readonly string[] | undefined;
    readonly settings?: Readonly<Record<string, unknown>> | undefined;
    readonly timeout?: number | null | undefined;
  }): Promise<Record<string, unknown>> {
    const payload: Record<string, unknown> = {
      recipe: params.recipe,
      detached: true,
    };
    if (params.runId !== undefined) {
      payload["run_id"] = params.runId;
    }
    if (params.tags !== undefined) {
      payload["tags"] = params.tags;
    }
    if (params.settings !== undefined) {
      payload["settings"] = params.settings;
    }
    if (params.timeout !== undefined) {
      payload["timeout"] = params.timeout;
    }
    return this.call("recipe.start", payload);
  }

  async startCatalogRun(params: {
    readonly target: Readonly<Record<string, unknown>>;
    readonly runId?: string | undefined;
    readonly tags?: readonly string[] | undefined;
    readonly settings?: Readonly<Record<string, unknown>> | undefined;
    readonly timeout?: number | null | undefined;
  }): Promise<Record<string, unknown>> {
    const payload: Record<string, unknown> = {
      target: params.target,
      detached: true,
    };
    if (params.runId !== undefined) {
      payload["run_id"] = params.runId;
    }
    if (params.tags !== undefined) {
      payload["tags"] = params.tags;
    }
    if (params.settings !== undefined) {
      payload["settings"] = params.settings;
    }
    if (params.timeout !== undefined) {
      payload["timeout"] = params.timeout;
    }
    return this.call("catalog_run.start", payload);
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

  async getRunReport(runId: string): Promise<Record<string, unknown>> {
    return this.call("run.report", { run_id: runId });
  }

  async getRunProgress(runId: string): Promise<Record<string, unknown>> {
    return this.call("run.progress", { run_id: runId });
  }

  async subscribeNotification(params: {
    readonly channel: string;
    readonly url: string;
    readonly events?: readonly string[] | undefined;
  }): Promise<SubscribeNotificationResult> {
    const payload: Record<string, unknown> = {
      channel: params.channel,
      url: params.url,
    };
    if (params.events !== undefined) {
      payload["events"] = [...params.events];
    }
    const result = await this.call("notification.subscribe", payload);
    const channel = typeof result["channel"] === "string" ? result["channel"] : params.channel;
    const created = result["created"] === true;
    const secret = typeof result["secret"] === "string" ? result["secret"] : undefined;
    return secret === undefined ? { channel, created } : { channel, created, secret };
  }

  async unsubscribeNotification(channel: string): Promise<UnsubscribeNotificationResult> {
    const result = await this.call("notification.unsubscribe", { channel });
    return {
      channel: typeof result["channel"] === "string" ? result["channel"] : channel,
      removed: result["removed"] === true,
    };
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

function readWebhookHeader(headers: WebhookHeaders, name: string): string | undefined {
  if (headers instanceof Headers) {
    return headers.get(name) ?? undefined;
  }
  const lower = name.toLowerCase();
  for (const [key, value] of Object.entries(headers)) {
    if (key.toLowerCase() !== lower || value === undefined) {
      continue;
    }
    const first = typeof value === "string" ? value : value[0];
    if (first !== undefined) {
      return first;
    }
  }
  return undefined;
}

const BASE64_CANONICAL = /^[A-Za-z0-9+/]*={0,2}$/;
const UNSIGNED_INTEGER = /^[0-9]+$/;

function decodeCanonicalBase64(input: string): Uint8Array<ArrayBuffer> | undefined {
  if (input.length % 4 !== 0 || !BASE64_CANONICAL.test(input)) {
    return undefined;
  }
  let binary: string;
  try {
    binary = atob(input);
  } catch {
    return undefined;
  }
  if (btoa(binary) !== input) {
    return undefined;
  }
  const buffer = new ArrayBuffer(binary.length);
  const bytes = new Uint8Array(buffer);
  for (let i = 0; i < binary.length; i += 1) {
    bytes[i] = binary.charCodeAt(i);
  }
  return bytes;
}

function concatBytes(head: Uint8Array, tail: Uint8Array): Uint8Array<ArrayBuffer> {
  const joined = new Uint8Array(new ArrayBuffer(head.length + tail.length));
  joined.set(head);
  joined.set(tail, head.length);
  return joined;
}

type ParsedWebhookKey =
  | { readonly version: "v1"; readonly key: CryptoKey }
  | { readonly version: "v2a"; readonly key: CryptoKey };

async function importWebhookKey(secret: string): Promise<ParsedWebhookKey | undefined> {
  if (secret.startsWith("whsec_")) {
    const bytes = decodeCanonicalBase64(secret.slice("whsec_".length));
    if (bytes === undefined || bytes.length === 0) {
      return undefined;
    }
    try {
      const key = await crypto.subtle.importKey(
        "raw",
        bytes,
        { name: "HMAC", hash: "SHA-256" },
        false,
        ["verify"],
      );
      return { version: "v1", key };
    } catch {
      return undefined;
    }
  }
  if (secret.startsWith("whpk_")) {
    const bytes = decodeCanonicalBase64(secret.slice("whpk_".length));
    if (bytes === undefined || bytes.length !== 32) {
      return undefined;
    }
    try {
      const key = await crypto.subtle.importKey("raw", bytes, { name: "Ed25519" }, false, [
        "verify",
      ]);
      return { version: "v2a", key };
    } catch {
      return undefined;
    }
  }
  return undefined;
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
  const secrets = (typeof secret === "string" ? [secret] : secret).filter(
    (s) => typeof s === "string" && s.trim().length > 0,
  );
  if (secrets.length === 0) {
    throw new IntegrationToolError({
      code: "webhook_invalid",
      group: "program",
      fix: "Configure the thin webhook Sink's `whsec_` signing secret or `whpk_` public key on the trigger.",
      message: "no webhook signing secret was provided",
    });
  }
  const endpoint = options.endpoint;
  if (endpoint !== undefined && (endpoint.length === 0 || endpoint.includes("."))) {
    throw new IntegrationToolError({
      code: "webhook_invalid",
      group: "program",
      fix: "Pass a non-empty endpoint ID without `.` when verifying `whpk_` `v2a` signatures.",
      message: "invalid webhook endpoint ID",
    });
  }
  const id = readWebhookHeader(headers, "webhook-id");
  const timestamp = readWebhookHeader(headers, "webhook-timestamp");
  const signature = readWebhookHeader(headers, "webhook-signature");
  if (
    id === undefined ||
    id.length === 0 ||
    id.includes(".") ||
    timestamp === undefined ||
    signature === undefined
  ) {
    throw new IntegrationToolError({
      code: "webhook_invalid",
      group: "program",
      fix: "Ensure the thin webhook delivery carries `webhook-id`, `webhook-timestamp`, and `webhook-signature` headers.",
      message: "missing Standard Webhooks signature headers",
    });
  }
  if (!UNSIGNED_INTEGER.test(timestamp)) {
    throw new IntegrationToolError({
      code: "webhook_invalid",
      group: "program",
      fix: "Check that `webhook-timestamp` is a Unix timestamp in whole seconds.",
      message: "invalid `webhook-timestamp` header",
    });
  }
  const parsedTs = Number(timestamp);
  if (!Number.isSafeInteger(parsedTs)) {
    throw new IntegrationToolError({
      code: "webhook_invalid",
      group: "program",
      fix: "Check that `webhook-timestamp` is a Unix timestamp in whole seconds.",
      message: "invalid `webhook-timestamp` header",
    });
  }
  const nowSeconds = Math.floor((options.at ?? new Date()).getTime() / 1000);
  const toleranceSeconds = Math.floor((options.tolerance ?? 5 * 60 * 1000) / 1000);
  if (Math.abs(nowSeconds - parsedTs) > toleranceSeconds) {
    throw new IntegrationToolError({
      code: "webhook_invalid",
      group: "program",
      fix: "Verify clock skew between the Foxhound Daemon and the workflow host.",
      message: "webhook timestamp is outside the allowed tolerance",
    });
  }
  let rawBody: string;
  let bodyBytes: Uint8Array;
  if (typeof body === "string") {
    rawBody = body;
    bodyBytes = new TextEncoder().encode(body);
  } else {
    bodyBytes = body;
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

  const encoder = new TextEncoder();
  const signedBytes = concatBytes(encoder.encode(`${id}.${timestamp}.`), bodyBytes);
  const v2aDigest =
    endpoint === undefined
      ? undefined
      : new Uint8Array(
          await crypto.subtle.digest(
            "SHA-256",
            concatBytes(encoder.encode(`${endpoint}.`), signedBytes),
          ),
        );

  const keys: ParsedWebhookKey[] = [];
  for (const current of secrets) {
    const imported = await importWebhookKey(current);
    if (imported !== undefined) {
      keys.push(imported);
    }
  }
  if (keys.length === 0) {
    throw new IntegrationToolError({
      code: "webhook_invalid",
      group: "program",
      fix: "Configure a non-empty `whsec_` signing secret or 32-byte `whpk_` public key in canonical Base64.",
      message: "no valid webhook signing key was provided",
    });
  }

  const candidates = signature.trim().split(/\s+/);
  let verified = false;
  for (const candidate of candidates) {
    const comma = candidate.indexOf(",");
    if (comma === -1) {
      continue;
    }
    const version = candidate.slice(0, comma);
    const sigBytes = decodeCanonicalBase64(candidate.slice(comma + 1));
    if (sigBytes === undefined) {
      continue;
    }
    for (const key of keys) {
      if (key.version !== version) {
        continue;
      }
      try {
        const matched =
          key.version === "v1"
            ? await crypto.subtle.verify("HMAC", key.key, sigBytes, signedBytes)
            : v2aDigest !== undefined &&
              sigBytes.length === 64 &&
              (await crypto.subtle.verify("Ed25519", key.key, sigBytes, v2aDigest));
        if (matched) {
          verified = true;
          break;
        }
      } catch {
        continue;
      }
    }
    if (verified) {
      break;
    }
  }
  if (!verified) {
    throw new IntegrationToolError({
      code: "webhook_invalid",
      group: "program",
      fix: "Verify that the trigger's signing secret matches the thin webhook Sink's `webhook.signing_secret`.",
      message: "webhook signature did not match any trusted secret",
    });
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

// Zero-dependency Foxhound HTTP JSON-RPC client, error mapper, and Standard
// Webhooks verifier for `@goodfetch/n8n-nodes-foxhound` (ADRs 0027, 0056, 0070,
// 0090, 0095; spec #611, issue 1524).
//
// Obeys n8n verified-node rules: zero runtime dependencies (uses only peer
// `n8n-workflow`), zero `process.env` or filesystem access, and Web Crypto
// (`crypto.subtle`) for HMAC-SHA256 webhook verification.
import {
  NodeOperationError,
  type IDataObject,
  type IHttpRequestOptions,
  type INode,
} from "n8n-workflow";

export const FOXHOUND_PRODUCT = "foxhound" as const;
export const FOXHOUND_FORM = "catalog" as const;
export const DEFAULT_PROTOCOL_VERSION = "0.1" as const;
export const RPC_PATH = "/v1/rpc" as const;

export type FoxhoundErrorGroup =
  | "program"
  | "refused"
  | "page"
  | "model"
  | "deadline_exceeded"
  | "unavailable"
  | "internal";

const GROUP_FIX_GUIDANCE: Readonly<Record<FoxhoundErrorGroup, string>> = {
  program: "Check the n8n node parameters, JSON inputs, or settings and try again.",
  refused: "Check the Foxhound Daemon policy, limits, token, or approval rules before retrying.",
  page: "Inspect the Run trace and adjust the Recipe, selector, wait, or access mode.",
  model: "Check the Model provider configuration or switch to another model.",
  deadline_exceeded: "Increase the timeout or wait budget and try again.",
  unavailable: "Check that the Foxhound Daemon and network dependencies are reachable and retry.",
  internal: "Inspect the Foxhound Daemon logs and report the internal error if it persists.",
};

const WIRE_CODE_TO_GROUP: Readonly<Record<number, FoxhoundErrorGroup>> = {
  [-32700]: "program",
  [-32600]: "program",
  [-32601]: "program",
  [-32602]: "program",
  [-32603]: "internal",
  [-32001]: "program",
  [-32002]: "refused",
  [-32003]: "page",
  [-32004]: "model",
  [-32005]: "deadline_exceeded",
  [-32006]: "unavailable",
  [-32007]: "internal",
};

export interface FoxhoundCredentials {
  readonly baseUrl: string;
  readonly token: string;
  readonly protocolVersion: string;
}

export interface N8nFoxhoundErrorInfo {
  readonly code: string;
  readonly group: FoxhoundErrorGroup;
  readonly fix: string;
  readonly message: string;
  readonly httpStatus?: number | undefined;
  readonly details?: IDataObject | undefined;
}

export interface N8nFoxhoundErrorMetadata {
  readonly code: string;
  readonly group: FoxhoundErrorGroup;
  readonly fix: string;
  readonly httpCode: string | undefined;
  readonly details: IDataObject | undefined;
}

export interface FoxhoundHttpHelper {
  httpRequest(options: IHttpRequestOptions): Promise<unknown>;
}

const FALLBACK_NODE: INode = {
  id: "goodfetch-foxhound",
  name: "Goodfetch Foxhound",
  type: "goodfetchFoxhound",
  typeVersion: 1,
  position: [0, 0],
  parameters: {},
};

const ERROR_METADATA = new WeakMap<Error, N8nFoxhoundErrorMetadata>();

export function readFoxhoundErrorMetadata(error: unknown): N8nFoxhoundErrorMetadata | undefined {
  return error instanceof Error ? ERROR_METADATA.get(error) : undefined;
}

export function createFoxhoundNodeError(
  info: N8nFoxhoundErrorInfo,
  node?: INode,
): NodeOperationError {
  const err = new NodeOperationError(
    node ?? FALLBACK_NODE,
    `[${info.code}] (${info.group}) ${info.message} Fix: ${info.fix}`,
    {
      description: `code=${info.code} group=${info.group} fix=${info.fix}`,
    },
  );
  ERROR_METADATA.set(err, {
    code: info.code,
    group: info.group,
    fix: info.fix,
    httpCode: info.httpStatus === undefined ? undefined : String(info.httpStatus),
    details: info.details,
  });
  return err;
}

export function isRecord(value: unknown): value is IDataObject {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

export function readStringParam(raw: unknown, fallback = ""): string {
  return typeof raw === "string" ? raw : fallback;
}

export function normalizeGroup(raw: unknown): FoxhoundErrorGroup {
  switch (raw) {
    case "program":
    case "refused":
    case "page":
    case "model":
    case "deadline_exceeded":
    case "unavailable":
    case "internal":
      return raw;
    default:
      return "internal";
  }
}

export function fixForFoxhoundError(
  code: string,
  group: FoxhoundErrorGroup,
  message?: string,
): string {
  if (code === "unauthorized" || code === "token_invalid") {
    return "Verify the Foxhound Daemon HTTP listener Bearer token in your n8n credentials.";
  }
  if (code === "protocol_version_unsupported") {
    return "Upgrade `@goodfetch/n8n-nodes-foxhound` or the Foxhound Daemon so their protocol versions match.";
  }
  if (code === "cdp_url_not_allowed") {
    return "Remove the loopback cdp_url; n8n nodes act for a model and cannot attach to local browsers.";
  }
  if (code === "setting_locked") {
    return "Remove locked settings (model keys, Secret bindings, prices) from the n8n node parameters.";
  }
  if (code === "egress_refused") {
    return "Use a publicly reachable webhook or target URL allowed by the Daemon's egress policy.";
  }
  if (message !== undefined && message.trim().length > 0) {
    return `${GROUP_FIX_GUIDANCE[group]} (${code}: ${message.trim()})`;
  }
  return GROUP_FIX_GUIDANCE[group];
}

export function mapCatalogErrorToN8n(
  entry: {
    readonly code: string;
    readonly group: string;
    readonly description?: string | undefined;
  },
  node?: INode,
): NodeOperationError {
  const group = normalizeGroup(entry.group);
  const message =
    entry.description !== undefined && entry.description.trim().length > 0
      ? entry.description.trim()
      : entry.code;
  return createFoxhoundNodeError(
    {
      code: entry.code,
      group,
      fix: fixForFoxhoundError(entry.code, group, entry.description),
      message,
    },
    node,
  );
}

export function parseCredentials(raw: IDataObject, node?: INode): FoxhoundCredentials {
  const rawBaseUrl = typeof raw["baseUrl"] === "string" ? raw["baseUrl"].trim() : "";
  const rawToken = typeof raw["token"] === "string" ? raw["token"] : "";
  const rawProtocol =
    typeof raw["protocolVersion"] === "string" && raw["protocolVersion"].trim().length > 0
      ? raw["protocolVersion"].trim()
      : DEFAULT_PROTOCOL_VERSION;

  if (rawBaseUrl.length === 0) {
    throw createFoxhoundNodeError(
      {
        code: "invalid_credentials",
        group: "program",
        fix: "Set Base URL in your Goodfetch Foxhound API credentials (for example http://127.0.0.1:7801).",
        message: "Goodfetch Foxhound API credentials require a non-empty Base URL.",
      },
      node,
    );
  }
  return {
    baseUrl: rawBaseUrl.replace(/\/+$/, ""),
    token: rawToken,
    protocolVersion: rawProtocol,
  };
}

export function parseJsonObjectParam(
  raw: unknown,
  fieldName: string,
  node?: INode,
): IDataObject | undefined {
  if (raw === undefined || raw === null || raw === "") {
    return undefined;
  }
  let parsed: unknown = raw;
  if (typeof raw === "string") {
    const trimmed = raw.trim();
    if (trimmed.length === 0) {
      return undefined;
    }
    try {
      parsed = JSON.parse(trimmed);
    } catch (error) {
      const detail = error instanceof Error ? error.message : String(error);
      throw createFoxhoundNodeError(
        {
          code: "invalid_json_parameter",
          group: "program",
          fix: `Provide a valid JSON object for ${fieldName}.`,
          message: `Invalid JSON in ${fieldName}: ${detail}`,
        },
        node,
      );
    }
  }
  if (!isRecord(parsed)) {
    throw createFoxhoundNodeError(
      {
        code: "invalid_json_parameter",
        group: "program",
        fix: `Provide a JSON object (not an array or primitive) for ${fieldName}.`,
        message: `${fieldName} must be a JSON object.`,
      },
      node,
    );
  }
  return parsed;
}

export function parseJsonStringArrayParam(
  raw: unknown,
  fieldName: string,
  node?: INode,
): string[] | undefined {
  if (raw === undefined || raw === null) {
    return undefined;
  }
  let parsed: unknown = raw;
  if (typeof raw === "string") {
    const trimmed = raw.trim();
    if (trimmed.length === 0) {
      return undefined;
    }
    try {
      parsed = JSON.parse(trimmed);
    } catch (error) {
      const detail = error instanceof Error ? error.message : String(error);
      throw createFoxhoundNodeError(
        {
          code: "invalid_json_parameter",
          group: "program",
          fix: `Provide a valid JSON array of strings for ${fieldName}.`,
          message: `Invalid JSON in ${fieldName}: ${detail}`,
        },
        node,
      );
    }
  }
  if (!Array.isArray(parsed) || !parsed.every((item): item is string => typeof item === "string")) {
    throw createFoxhoundNodeError(
      {
        code: "invalid_json_parameter",
        group: "program",
        fix: `Provide a JSON array of strings for ${fieldName}.`,
        message: `${fieldName} must be a JSON array of strings.`,
      },
      node,
    );
  }
  return [...parsed];
}

/** The most Records one `getRecords` answer carries (`dataset.page`'s cap). */
export const MAX_RECORDS_PER_ANSWER = 1000;

/** An inclusive range of Record numbers, from 1. */
export interface RecordRange {
  readonly from: number;
  readonly to: number;
}

/** Checks `range` and returns the `dataset.page` params that read it, at most
 * `MAX_RECORDS_PER_ANSWER` Records. */
export function rangePageParams(
  runId: string,
  dataset: string,
  range: RecordRange,
  node?: INode,
): IDataObject {
  const { from, to } = range;
  if (!Number.isSafeInteger(from) || from < 1 || !Number.isSafeInteger(to) || to < from) {
    throw createFoxhoundNodeError(
      {
        code: "invalid_params",
        group: "program",
        fix: "Give From and To as whole Record numbers from 1, with From at most To.",
        message: `The range ${String(from)} to ${String(to)} is no range of Record numbers.`,
      },
      node,
    );
  }
  const params: IDataObject = {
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

/** Reads a `dataset.page` answer as a `getRecords` answer over `range`: its
 * Records and `next`, the first number not returned, or `null` once the range
 * is read. */
export function recordsAnswer(dataset: string, range: RecordRange, page: IDataObject): IDataObject {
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

export function parseRpcErrorResponse(
  body: unknown,
  httpStatus: number,
  node?: INode,
): NodeOperationError {
  let parsedBody: unknown = body;
  if (typeof body === "string" && body.trim().length > 0) {
    try {
      parsedBody = JSON.parse(body);
    } catch {
      parsedBody = null;
    }
  }

  if (isRecord(parsedBody) && isRecord(parsedBody["error"])) {
    const rpcErr = parsedBody["error"];
    const data = isRecord(rpcErr["data"]) ? rpcErr["data"] : undefined;
    const wireCode = typeof rpcErr["code"] === "number" ? rpcErr["code"] : undefined;
    const rawCode =
      typeof data?.["code"] === "string"
        ? data["code"]
        : httpStatus === 401 || httpStatus === 403
          ? "unauthorized"
          : wireCode !== undefined
            ? `jsonrpc_${wireCode}`
            : "internal_error";
    const wireGroup = wireCode !== undefined ? WIRE_CODE_TO_GROUP[wireCode] : undefined;
    const group: FoxhoundErrorGroup =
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
        : fixForFoxhoundError(rawCode, group, message);
    const details = isRecord(data?.["details"]) ? data["details"] : data;
    return createFoxhoundNodeError(
      {
        code: rawCode,
        group,
        fix: explicitFix,
        message,
        httpStatus,
        details,
      },
      node,
    );
  }

  const code = httpStatus === 401 || httpStatus === 403 ? "unauthorized" : "unavailable";
  const group: FoxhoundErrorGroup =
    httpStatus === 401 || httpStatus === 403 ? "refused" : "unavailable";
  const message = `Foxhound Daemon HTTP listener returned status ${httpStatus}`;
  return createFoxhoundNodeError(
    {
      code,
      group,
      fix: fixForFoxhoundError(code, group, message),
      message,
      httpStatus,
    },
    node,
  );
}

export async function callFoxhoundRpc(options: {
  readonly helpers: FoxhoundHttpHelper;
  readonly credentials: FoxhoundCredentials;
  readonly method: string;
  readonly params: IDataObject;
  readonly node?: INode | undefined;
}): Promise<IDataObject> {
  const rpcUrl = options.credentials.baseUrl.endsWith(RPC_PATH)
    ? options.credentials.baseUrl
    : `${options.credentials.baseUrl}${RPC_PATH}`;

  let rawResponse: unknown;
  try {
    rawResponse = await options.helpers.httpRequest({
      method: "POST",
      url: rpcUrl,
      headers: {
        Authorization: `Bearer ${options.credentials.token}`,
        "Content-Type": "application/json",
        "Goodfetch-Protocol": options.credentials.protocolVersion,
        "Goodfetch-Product": FOXHOUND_PRODUCT,
        "Goodfetch-Form": FOXHOUND_FORM,
      },
      body: {
        jsonrpc: "2.0",
        id: 1,
        method: options.method,
        params: options.params,
      },
      json: true,
      returnFullResponse: true,
      ignoreHttpStatusErrors: true,
    });
  } catch (error) {
    const message = error instanceof Error ? error.message : String(error);
    throw createFoxhoundNodeError(
      {
        code: "daemon_unreachable",
        group: "unavailable",
        fix: fixForFoxhoundError("daemon_unreachable", "unavailable", message),
        message,
      },
      options.node,
    );
  }

  let statusCode = 200;
  let body: unknown = rawResponse;
  if (isRecord(rawResponse) && typeof rawResponse["statusCode"] === "number") {
    statusCode = rawResponse["statusCode"];
    body = rawResponse["body"];
  }
  if (typeof body === "string" && body.trim().length > 0) {
    try {
      body = JSON.parse(body);
    } catch {
      // Leave raw string so parseRpcErrorResponse reports status/error.
    }
  }

  if (statusCode < 200 || statusCode >= 300 || (isRecord(body) && body["error"] !== undefined)) {
    throw parseRpcErrorResponse(body, statusCode, options.node);
  }

  if (!isRecord(body) || !isRecord(body["result"])) {
    throw createFoxhoundNodeError(
      {
        code: "engine_output_invalid",
        group: "internal",
        fix: fixForFoxhoundError("engine_output_invalid", "internal"),
        message: "Foxhound Daemon HTTP listener returned a non-object JSON-RPC result",
        httpStatus: statusCode,
      },
      options.node,
    );
  }

  return body["result"];
}

const BASE64_CANONICAL = /^[A-Za-z0-9+/]*={0,2}$/;
const UNSIGNED_INTEGER = /^[0-9]+$/;

function decodeCanonicalBase64Bytes(input: string): Uint8Array<ArrayBuffer> | undefined {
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

function readHeader(
  headers: Record<string, string | string[] | undefined>,
  name: string,
): string | undefined {
  const target = name.toLowerCase();
  for (const [key, value] of Object.entries(headers)) {
    if (key.toLowerCase() !== target) {
      continue;
    }
    if (typeof value === "string") {
      return value;
    }
    if (Array.isArray(value) && value.length > 0) {
      return value[0];
    }
  }
  return undefined;
}

export async function verifyStandardWebhookSignature(options: {
  readonly rawBody: string;
  readonly headers: Record<string, string | string[] | undefined>;
  readonly secret: string;
  readonly endpoint?: string | undefined;
  readonly nowSeconds?: number | undefined;
  readonly toleranceSeconds?: number | undefined;
}): Promise<boolean> {
  const webhookId = readHeader(options.headers, "webhook-id");
  const webhookTimestamp = readHeader(options.headers, "webhook-timestamp");
  const webhookSignature = readHeader(options.headers, "webhook-signature");
  if (
    webhookId === undefined ||
    webhookId.length === 0 ||
    webhookId.includes(".") ||
    webhookTimestamp === undefined ||
    webhookSignature === undefined
  ) {
    return false;
  }

  if (!UNSIGNED_INTEGER.test(webhookTimestamp)) {
    return false;
  }
  const parsedTimestamp = Number(webhookTimestamp);
  if (!Number.isSafeInteger(parsedTimestamp)) {
    return false;
  }
  const nowSeconds = options.nowSeconds ?? Math.floor(Date.now() / 1000);
  const tolerance = options.toleranceSeconds ?? 300;
  if (Math.abs(nowSeconds - parsedTimestamp) > tolerance) {
    return false;
  }

  const encoder = new TextEncoder();
  const signedPayload = encoder.encode(`${webhookId}.${webhookTimestamp}.${options.rawBody}`);

  let version: "v1" | "v2a";
  let cryptoKey: CryptoKey;
  let v2aDigest: Uint8Array<ArrayBuffer> | undefined;

  if (options.secret.startsWith("whsec_")) {
    const keyBytes = decodeCanonicalBase64Bytes(options.secret.slice("whsec_".length));
    if (keyBytes === undefined || keyBytes.length === 0) {
      return false;
    }
    try {
      cryptoKey = await crypto.subtle.importKey(
        "raw",
        keyBytes,
        { name: "HMAC", hash: "SHA-256" },
        false,
        ["verify"],
      );
    } catch {
      return false;
    }
    version = "v1";
  } else if (options.secret.startsWith("whpk_")) {
    const endpoint = options.endpoint;
    if (endpoint === undefined || endpoint.length === 0 || endpoint.includes(".")) {
      return false;
    }
    const keyBytes = decodeCanonicalBase64Bytes(options.secret.slice("whpk_".length));
    if (keyBytes === undefined || keyBytes.length !== 32) {
      return false;
    }
    try {
      cryptoKey = await crypto.subtle.importKey("raw", keyBytes, { name: "Ed25519" }, false, [
        "verify",
      ]);
      v2aDigest = new Uint8Array(
        await crypto.subtle.digest(
          "SHA-256",
          concatBytes(encoder.encode(`${endpoint}.`), signedPayload),
        ),
      );
    } catch {
      return false;
    }
    version = "v2a";
  } else {
    return false;
  }

  const candidates = webhookSignature.trim().split(/\s+/);
  for (const candidate of candidates) {
    const comma = candidate.indexOf(",");
    if (comma === -1 || candidate.slice(0, comma) !== version) {
      continue;
    }
    const sigBytes = decodeCanonicalBase64Bytes(candidate.slice(comma + 1));
    if (sigBytes === undefined) {
      continue;
    }
    try {
      const matched =
        version === "v1"
          ? await crypto.subtle.verify("HMAC", cryptoKey, sigBytes, signedPayload)
          : v2aDigest !== undefined &&
            sigBytes.length === 64 &&
            (await crypto.subtle.verify("Ed25519", cryptoKey, sigBytes, v2aDigest));
      if (matched) {
        return true;
      }
    } catch {
      continue;
    }
  }
  return false;
}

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

export function recordsAvailableDedupKey(
  payload: Pick<RecordsAvailablePayload, "run_id" | "dataset" | "from">,
): string {
  return `${payload.run_id}\0${payload.dataset}\0${String(payload.from)}`;
}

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

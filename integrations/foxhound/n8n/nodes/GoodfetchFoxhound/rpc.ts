// Zero-dependency Foxhound HTTP JSON-RPC client, error mapper, and Standard
// Webhooks verifier for `@goodfetch/n8n-nodes-foxhound` (ADRs 0027, 0056, 0070,
// 0090, 0095; spec #611, issue 1524).
//
// The verified node can use peer `n8n-workflow` and Web Crypto. It cannot
// depend on the SDK or read the environment or filesystem.
import {
  NodeOperationError,
  type IDataObject,
  type IHttpRequestOptions,
  type INode,
} from "n8n-workflow";
import {
  normalizeGroup,
  rpcErrorIdentity,
  type ErrorGroup as FoxhoundErrorGroup,
} from "./generated/error-groups.ts";
import {
  datasetPageParams,
  recordsAnswer as readRecordsAnswer,
  type RecordRange,
} from "./generated/records.ts";
import {
  createN8nRpc,
  isRecord as isN8nRecord,
  DEFAULT_PROTOCOL_VERSION,
  RPC_PATH,
  readStringParam,
} from "./generated/rpc.ts";

export {
  MAX_RECORDS_PER_ANSWER,
  parseRecordsAvailablePayload,
  recordsAvailableDedupKey,
  type RecordRange,
  type RecordsAvailablePayload,
} from "./generated/records.ts";

export const FOXHOUND_PRODUCT = "foxhound" as const;
export const FOXHOUND_FORM = "catalog" as const;
export { DEFAULT_PROTOCOL_VERSION, RPC_PATH, readStringParam };

export { normalizeGroup, type FoxhoundErrorGroup };
export { verifyStandardWebhookSignature } from "./generated/standard-webhook.ts";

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

const foxhoundRpc = createN8nRpc({
  product: FOXHOUND_PRODUCT,
  form: FOXHOUND_FORM,
  productName: "Foxhound",
  packageName: "@goodfetch/n8n-nodes-foxhound",
  fallbackNode: FALLBACK_NODE,
  NodeOperationError,
  normalizeGroup,
  rpcErrorIdentity,
});

export function readFoxhoundErrorMetadata(error: unknown): N8nFoxhoundErrorMetadata | undefined {
  return foxhoundRpc.readErrorMetadata(error);
}

export function createFoxhoundNodeError(
  info: N8nFoxhoundErrorInfo,
  node?: INode,
): NodeOperationError {
  return foxhoundRpc.createNodeError(info, node);
}

export function isRecord(value: unknown): value is IDataObject {
  return isN8nRecord(value);
}

export function fixForFoxhoundError(
  code: string,
  group: FoxhoundErrorGroup,
  message?: string,
): string {
  return foxhoundRpc.fixForError(code, group, message);
}

export function mapCatalogErrorToN8n(
  entry: {
    readonly code: string;
    readonly group: string;
    readonly description?: string | undefined;
  },
  node?: INode,
): NodeOperationError {
  return foxhoundRpc.mapCatalogErrorToN8n(entry, node);
}

export function parseCredentials(raw: IDataObject, node?: INode): FoxhoundCredentials {
  return foxhoundRpc.parseCredentials(raw, node);
}

export function parseJsonObjectParam(
  raw: unknown,
  fieldName: string,
  node?: INode,
): IDataObject | undefined {
  return foxhoundRpc.parseJsonObjectParam(raw, fieldName, node);
}

export function parseJsonStringArrayParam(
  raw: unknown,
  fieldName: string,
  node?: INode,
): string[] | undefined {
  return foxhoundRpc.parseJsonStringArrayParam(raw, fieldName, node);
}

export function rangePageParams(
  runId: string,
  dataset: string,
  range: RecordRange,
  node?: INode,
): IDataObject {
  const { from, to } = range;
  const params = datasetPageParams(runId, dataset, { from, to });
  if (typeof params === "string") {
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
  return params;
}

export function recordsAnswer(dataset: string, range: RecordRange, page: IDataObject): IDataObject {
  return { ...readRecordsAnswer(dataset, range, page) };
}

export function parseRpcErrorResponse(
  body: unknown,
  httpStatus: number,
  node?: INode,
): NodeOperationError {
  return foxhoundRpc.parseRpcErrorResponse(body, httpStatus, node);
}

export function callFoxhoundRpc(options: {
  readonly helpers: FoxhoundHttpHelper;
  readonly credentials: FoxhoundCredentials;
  readonly method: string;
  readonly params: IDataObject;
  readonly node?: INode | undefined;
}): Promise<IDataObject> {
  return foxhoundRpc.callRpc(options);
}

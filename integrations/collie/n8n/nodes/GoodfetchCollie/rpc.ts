// Zero-dependency Collie HTTP JSON-RPC client, error mapper, and Standard
// Webhooks verifier for `@goodfetch/n8n-nodes-collie` (ADRs 0027, 0056, 0070,
// 0090, 0095; spec #608, issue 1405).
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
  type ErrorGroup as CollieErrorGroup,
} from "./generated/error-groups.ts";
import {
  createN8nRpc,
  isRecord as isN8nRecord,
  DEFAULT_PROTOCOL_VERSION,
  RPC_PATH,
  readStringParam,
} from "./generated/rpc.ts";

export const COLLIE_PRODUCT = "collie" as const;
export const COLLIE_FORM = "catalog" as const;
export { DEFAULT_PROTOCOL_VERSION, RPC_PATH, readStringParam };

export { normalizeGroup, type CollieErrorGroup };
export { verifyStandardWebhookSignature } from "./generated/standard-webhook.ts";

export interface CollieCredentials {
  readonly baseUrl: string;
  readonly token: string;
  readonly protocolVersion: string;
}

export interface N8nCollieErrorInfo {
  readonly code: string;
  readonly group: CollieErrorGroup;
  readonly fix: string;
  readonly message: string;
  readonly httpStatus?: number | undefined;
  readonly details?: IDataObject | undefined;
}

export interface N8nCollieErrorMetadata {
  readonly code: string;
  readonly group: CollieErrorGroup;
  readonly fix: string;
  readonly httpCode: string | undefined;
  readonly details: IDataObject | undefined;
}

export interface CollieHttpHelper {
  httpRequest(options: IHttpRequestOptions): Promise<unknown>;
}

const FALLBACK_NODE: INode = {
  id: "goodfetch-collie",
  name: "Goodfetch Collie",
  type: "goodfetchCollie",
  typeVersion: 1,
  position: [0, 0],
  parameters: {},
};

const collieRpc = createN8nRpc({
  product: COLLIE_PRODUCT,
  form: COLLIE_FORM,
  productName: "Collie",
  packageName: "@goodfetch/n8n-nodes-collie",
  fallbackNode: FALLBACK_NODE,
  NodeOperationError,
  normalizeGroup,
  rpcErrorIdentity,
});

export function readCollieErrorMetadata(error: unknown): N8nCollieErrorMetadata | undefined {
  return collieRpc.readErrorMetadata(error);
}

export function createCollieNodeError(info: N8nCollieErrorInfo, node?: INode): NodeOperationError {
  return collieRpc.createNodeError(info, node);
}

export function isRecord(value: unknown): value is IDataObject {
  return isN8nRecord(value);
}

export function fixForCollieError(code: string, group: CollieErrorGroup, message?: string): string {
  return collieRpc.fixForError(code, group, message);
}

export function mapCatalogErrorToN8n(
  entry: {
    readonly code: string;
    readonly group: string;
    readonly description?: string | undefined;
  },
  node?: INode,
): NodeOperationError {
  return collieRpc.mapCatalogErrorToN8n(entry, node);
}

export function parseCredentials(raw: IDataObject, node?: INode): CollieCredentials {
  return collieRpc.parseCredentials(raw, node);
}

export function parseJsonObjectParam(
  raw: unknown,
  fieldName: string,
  node?: INode,
): IDataObject | undefined {
  return collieRpc.parseJsonObjectParam(raw, fieldName, node);
}

export function parseJsonStringArrayParam(
  raw: unknown,
  fieldName: string,
  node?: INode,
): string[] | undefined {
  return collieRpc.parseJsonStringArrayParam(raw, fieldName, node);
}

export function parseRpcErrorResponse(
  body: unknown,
  httpStatus: number,
  node?: INode,
): NodeOperationError {
  return collieRpc.parseRpcErrorResponse(body, httpStatus, node);
}

export function callCollieRpc(options: {
  readonly helpers: CollieHttpHelper;
  readonly credentials: CollieCredentials;
  readonly method: string;
  readonly params: IDataObject;
  readonly node?: INode | undefined;
}): Promise<IDataObject> {
  return collieRpc.callRpc(options);
}

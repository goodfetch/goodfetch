// Public entry point for `@goodfetch/n8n-nodes-foxhound` (ADRs 0027, 0070, 0090,
// 0095; spec #611, issue 1524).
export { GoodfetchFoxhoundApi } from "./credentials/GoodfetchFoxhoundApi.credentials.ts";
export { GoodfetchFoxhound } from "./nodes/GoodfetchFoxhound/GoodfetchFoxhound.node.ts";
export { GoodfetchFoxhoundTrigger } from "./nodes/GoodfetchFoxhound/GoodfetchFoxhoundTrigger.node.ts";
export {
  callFoxhoundRpc,
  FOXHOUND_FORM,
  FOXHOUND_PRODUCT,
  createFoxhoundNodeError,
  DEFAULT_PROTOCOL_VERSION,
  fixForFoxhoundError,
  mapCatalogErrorToN8n,
  MAX_RECORDS_PER_ANSWER,
  parseCredentials,
  parseJsonObjectParam,
  parseRpcErrorResponse,
  rangePageParams,
  readFoxhoundErrorMetadata,
  recordsAnswer,
  RPC_PATH,
  verifyStandardWebhookSignature,
  type FoxhoundCredentials,
  type FoxhoundErrorGroup,
  type FoxhoundHttpHelper,
  type N8nFoxhoundErrorInfo,
  type N8nFoxhoundErrorMetadata,
  type RecordRange,
} from "./nodes/GoodfetchFoxhound/rpc.ts";

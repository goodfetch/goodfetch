// Goodfetch Foxhound n8n `new-records` trigger node (`@goodfetch/n8n-nodes-foxhound`;
// ADRs 0026, 0027, 0070, 0090, 0095; spec #611, issue 1525).
//
// Receives signed Standard Webhooks `records.available` thin-webhook Sink
// deliveries (`webhook.payload: thin`), verifies HMAC-SHA256 signatures
// fail-closed, and deduplicates on `(run_id, dataset, from)` so a resumed Run
// never fires twice. Subscribing changes no engine configuration: n8n shows
// this node's webhook URL and the user's Sink entry names it.
import {
  NodeConnectionTypes,
  type IDataObject,
  type INodeType,
  type INodeTypeDescription,
  type IWebhookFunctions,
  type IWebhookResponseData,
} from "n8n-workflow";
import {
  parseRecordsAvailablePayload,
  readStringParam,
  recordsAvailableDedupKey,
  verifyStandardWebhookSignature,
} from "./rpc.ts";

const SEEN_RANGES_CAP = 4096;

function readStringArray(value: unknown): string[] {
  if (!Array.isArray(value)) {
    return [];
  }
  const result: string[] = [];
  for (const item of value) {
    if (typeof item === "string" && item.length > 0) {
      result.push(item);
    }
  }
  return result;
}

export class GoodfetchFoxhoundNewRecordsTrigger implements INodeType {
  readonly description: INodeTypeDescription = {
    displayName: "Goodfetch Foxhound New Records Trigger",
    name: "goodfetchFoxhoundNewRecordsTrigger",
    icon: {
      light: "file:goodfetchFoxhound.svg",
      dark: "file:goodfetchFoxhound.dark.svg",
    },
    group: ["trigger"],
    version: 1,
    subtitle: '={{$parameter["dataset"] || "all datasets"}}',
    description:
      "Trigger an n8n workflow when a Foxhound crawl commits a range of Records through a thin webhook Sink",
    defaults: {
      name: "Goodfetch Foxhound New Records Trigger",
    },
    inputs: [],
    outputs: [NodeConnectionTypes.Main],
    usableAsTool: true,
    webhooks: [
      {
        name: "default",
        httpMethod: "POST",
        responseMode: "onReceived",
        path: "new-records",
      },
    ],
    properties: [
      {
        displayName:
          "Copy the Webhook URL above into your Foxhound thin webhook Sink entry (`webhook.payload: thin`). Enabling this trigger changes no engine configuration.",
        name: "setupNotice",
        type: "notice",
        default: "",
      },
      {
        displayName: "Signing Secret",
        name: "signingSecret",
        type: "string",
        typeOptions: { password: true },
        default: "",
        required: true,
        description:
          "Standard Webhooks `whsec_` signing secret or `whpk_` public key configured on the Foxhound thin webhook Sink",
      },
      {
        displayName: "Endpoint ID",
        name: "endpointId",
        type: "string",
        default: "",
        description:
          "Endpoint ID for verifying `whpk_` Ed25519 (`v2a`) signatures; leave empty for `whsec_` (`v1`) secrets",
      },
      {
        displayName: "Dataset Filter",
        name: "dataset",
        type: "string",
        default: "",
        description:
          "Optional Dataset name; leave empty to fire for every Dataset delivered to this hook URL",
      },
    ],
  };

  async webhook(this: IWebhookFunctions): Promise<IWebhookResponseData> {
    const req = this.getRequestObject() as { readonly rawBody?: Uint8Array | string | undefined };
    const body = this.getBodyData();
    const headers = this.getHeaderData() as Record<string, string | string[] | undefined>;
    const secret = readStringParam(this.getNodeParameter("signingSecret", ""), "").trim();
    const endpointId = readStringParam(this.getNodeParameter("endpointId", ""), "").trim();

    // Fail closed whenever no signing secret is configured.
    if (secret.length === 0) {
      return {};
    }

    let rawBody: string;
    if (typeof req.rawBody === "string") {
      rawBody = req.rawBody;
    } else if (req.rawBody instanceof Uint8Array) {
      try {
        rawBody = new TextDecoder("utf-8", { fatal: true }).decode(req.rawBody);
      } catch {
        return {};
      }
    } else {
      rawBody = JSON.stringify(body);
    }
    const valid = await verifyStandardWebhookSignature({
      rawBody,
      headers,
      secret,
      ...(endpointId.length > 0 ? { endpoint: endpointId } : {}),
    });
    if (!valid) {
      return {};
    }

    let verifiedBody: unknown;
    try {
      verifiedBody = JSON.parse(rawBody);
    } catch {
      return {};
    }

    const payload = parseRecordsAvailablePayload(verifiedBody);
    if (payload === undefined) {
      return {};
    }

    const datasetFilter = readStringParam(this.getNodeParameter("dataset", ""), "").trim();
    if (datasetFilter.length > 0 && payload.dataset !== datasetFilter) {
      return {};
    }

    const staticData = this.getWorkflowStaticData("node");
    const dedupKey = recordsAvailableDedupKey(payload);
    const seen = readStringArray(staticData["seenRecordRanges"]);
    if (seen.includes(dedupKey)) {
      return {};
    }
    seen.push(dedupKey);
    if (seen.length > SEEN_RANGES_CAP) {
      seen.splice(0, seen.length - SEEN_RANGES_CAP);
    }
    staticData["seenRecordRanges"] = seen;

    const item: IDataObject = {
      type: payload.type,
      run_id: payload.run_id,
      dataset: payload.dataset,
      from: payload.from,
      to: payload.to,
      count: payload.count,
      fetch_url: payload.fetch_url,
      ...(payload.run_epoch === undefined ? {} : { run_epoch: payload.run_epoch }),
    };
    return {
      workflowData: [this.helpers.returnJsonArray([item])],
    };
  }
}

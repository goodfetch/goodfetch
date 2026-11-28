// Goodfetch Foxhound n8n Notification trigger node (`@goodfetch/n8n-nodes-foxhound`;
// ADRs 0027, 0070, 0090, 0095; spec #611, issue 1524).
//
// Subscribes via `notification.subscribe`, unsubscribes via
// `notification.unsubscribe`, verifies Standard Webhooks HMAC-SHA256 signatures
// using Web Crypto (`crypto.subtle`, fail-closed when secret is absent), and
// deduplicates deliveries by `event_id` so each Notification fires at most once.
import {
  NodeConnectionTypes,
  type IDataObject,
  type IHookFunctions,
  type INodeType,
  type INodeTypeDescription,
  type IWebhookFunctions,
  type IWebhookResponseData,
} from "n8n-workflow";
import {
  callFoxhoundRpc,
  createFoxhoundNodeError,
  isRecord,
  parseCredentials,
  readStringParam,
  verifyStandardWebhookSignature,
} from "./rpc.ts";

const SEEN_EVENT_IDS_CAP = 1024;

function readStringArray(value: unknown): string[] {
  if (!Array.isArray(value)) {
    return [];
  }
  const result: string[] = [];
  for (const item of value) {
    if (typeof item === "string" && item.trim().length > 0) {
      result.push(item.trim());
    }
  }
  return result;
}

export class GoodfetchFoxhoundTrigger implements INodeType {
  readonly description: INodeTypeDescription = {
    displayName: "Goodfetch Foxhound Trigger",
    name: "goodfetchFoxhoundTrigger",
    icon: {
      light: "file:goodfetchFoxhound.svg",
      dark: "file:goodfetchFoxhound.dark.svg",
    },
    group: ["trigger"],
    version: 1,
    subtitle: '={{$parameter["channel"]}}',
    description: "Trigger an n8n workflow when a Foxhound Run emits a selected Notification event",
    defaults: {
      name: "Goodfetch Foxhound Trigger",
    },
    inputs: [],
    outputs: [NodeConnectionTypes.Main],
    usableAsTool: true,
    credentials: [
      {
        name: "goodfetchFoxhoundApi",
        required: true,
      },
    ],
    webhooks: [
      {
        name: "default",
        httpMethod: "POST",
        responseMode: "onReceived",
        path: "webhook",
      },
    ],
    properties: [
      {
        displayName: "Channel Name",
        name: "channel",
        type: "string",
        default: "n8n-foxhound-trigger",
        required: true,
        description: "Stable Notification subscription channel identifier on the Foxhound Daemon",
      },
      {
        displayName: "Events",
        name: "events",
        type: "multiOptions",
        default: ["run_finished", "run_failed"],
        options: [
          { name: "Approval Requested", value: "approval_requested" },
          { name: "Dataset Schema Changed", value: "dataset_schema_changed" },
          { name: "Human Pause Waiting", value: "human_pause_waiting" },
          { name: "Records Changed", value: "records_changed" },
          { name: "Run Failed", value: "run_failed" },
          { name: "Run Finished", value: "run_finished" },
          { name: "Run Started", value: "run_started" },
          { name: "Run Stopped by Limit", value: "run_stopped_by_limit" },
          { name: "Sink Auth Expired", value: "sink_auth_expired" },
          { name: "Sink Behind", value: "sink_behind" },
          { name: "Sink Failed", value: "sink_failed" },
          { name: "Sink Paused", value: "sink_paused" },
          { name: "Sink Recovered", value: "sink_recovered" },
        ],
        description: "Notification events that fire this trigger",
      },
    ],
  };

  readonly webhookMethods = {
    default: {
      async checkExists(this: IHookFunctions): Promise<boolean> {
        const staticData = this.getWorkflowStaticData("node");
        return (
          typeof staticData["channel"] === "string" &&
          staticData["channel"].length > 0 &&
          typeof staticData["webhookSecret"] === "string" &&
          staticData["webhookSecret"].length > 0
        );
      },

      async create(this: IHookFunctions): Promise<boolean> {
        const node = this.getNode();
        const webhookUrl = this.getNodeWebhookUrl("default");
        if (webhookUrl === undefined || webhookUrl.length === 0) {
          throw createFoxhoundNodeError(
            {
              code: "webhook_url_missing",
              group: "program",
              fix: "Ensure n8n has a reachable webhook URL configured before activating the trigger.",
              message: "n8n did not provide a webhook URL for Goodfetch Foxhound Trigger.",
            },
            node,
          );
        }
        const channel = readStringParam(
          this.getNodeParameter("channel", "n8n-foxhound-trigger"),
          "n8n-foxhound-trigger",
        ).trim();
        const events = readStringArray(this.getNodeParameter("events", []));
        const rawCredentials = await this.getCredentials("goodfetchFoxhoundApi");
        const credentials = parseCredentials(rawCredentials, node);

        const payload: IDataObject = { channel, url: webhookUrl };
        if (events.length > 0) {
          payload["events"] = events;
        }
        const result = await callFoxhoundRpc({
          helpers: this.helpers,
          credentials,
          method: "notification.subscribe",
          params: payload,
          node,
        });

        const staticData = this.getWorkflowStaticData("node");
        staticData["channel"] = typeof result["channel"] === "string" ? result["channel"] : channel;
        if (typeof result["secret"] === "string" && result["secret"].length > 0) {
          staticData["webhookSecret"] = result["secret"];
        } else if (
          typeof staticData["webhookSecret"] !== "string" ||
          staticData["webhookSecret"].length === 0
        ) {
          throw createFoxhoundNodeError(
            {
              code: "webhook_secret_missing",
              group: "program",
              fix: "Unsubscribe and re-create the Notification channel so the Foxhound Daemon issues a fresh signing secret.",
              message:
                "Foxhound Daemon reported an existing subscription without a signing secret, and no secret is stored locally.",
            },
            node,
          );
        }
        return true;
      },

      async delete(this: IHookFunctions): Promise<boolean> {
        const node = this.getNode();
        const staticData = this.getWorkflowStaticData("node");
        const channel =
          typeof staticData["channel"] === "string" && staticData["channel"].length > 0
            ? staticData["channel"]
            : readStringParam(
                this.getNodeParameter("channel", "n8n-foxhound-trigger"),
                "n8n-foxhound-trigger",
              ).trim();
        const rawCredentials = await this.getCredentials("goodfetchFoxhoundApi");
        const credentials = parseCredentials(rawCredentials, node);

        await callFoxhoundRpc({
          helpers: this.helpers,
          credentials,
          method: "notification.unsubscribe",
          params: { channel },
          node,
        });

        delete staticData["channel"];
        delete staticData["webhookSecret"];
        return true;
      },
    },
  };

  async webhook(this: IWebhookFunctions): Promise<IWebhookResponseData> {
    const req = this.getRequestObject() as { readonly rawBody?: Uint8Array | string | undefined };
    const body = this.getBodyData();
    const headers = this.getHeaderData() as Record<string, string | string[] | undefined>;
    const staticData = this.getWorkflowStaticData("node");
    const secret =
      typeof staticData["webhookSecret"] === "string" ? staticData["webhookSecret"] : undefined;

    // Fail closed whenever no signing secret is stored (S2).
    if (secret === undefined || secret.length === 0) {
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
    });
    if (!valid) {
      return {};
    }

    let parsedBody: unknown;
    try {
      parsedBody = JSON.parse(rawBody);
    } catch {
      return {};
    }
    const verifiedBody = isRecord(parsedBody) ? parsedBody : {};

    const data = isRecord(verifiedBody["data"]) ? verifiedBody["data"] : undefined;
    const eventName = typeof data?.["event"] === "string" ? data["event"] : undefined;
    const selectedEvents = readStringArray(this.getNodeParameter("events", []));
    if (
      selectedEvents.length > 0 &&
      eventName !== undefined &&
      !selectedEvents.includes(eventName)
    ) {
      return {};
    }

    const eventId = typeof data?.["event_id"] === "string" ? data["event_id"] : undefined;
    if (eventId !== undefined) {
      const seen = readStringArray(staticData["seenEventIds"]);
      if (seen.includes(eventId)) {
        return {};
      }
      seen.push(eventId);
      if (seen.length > SEEN_EVENT_IDS_CAP) {
        seen.splice(0, seen.length - SEEN_EVENT_IDS_CAP);
      }
      staticData["seenEventIds"] = seen;
    }

    const items = this.helpers.returnJsonArray([verifiedBody]);
    return {
      workflowData: [items],
    };
  }
}

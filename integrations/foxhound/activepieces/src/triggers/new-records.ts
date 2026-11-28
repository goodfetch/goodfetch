// Activepieces trigger: `new-records` (ADRs 0026, 0027, 0070, 0090, 0095;
// spec #611, issue 1525).
//
// Receives signed Standard Webhooks `records.available` thin-webhook Sink
// deliveries (`webhook.payload: thin`), verifies HMAC-SHA256 signatures
// fail-closed, and deduplicates on `(run_id, dataset, from)` so a resumed Run
// never fires twice. Enabling this trigger changes no engine configuration:
// the trigger shows the platform's hook URL and the user's Sink entry names it.
import {
  createTrigger,
  Property,
  TriggerStrategy,
  type ShortTextProperty,
  type Trigger,
} from "@activepieces/pieces-framework";
import {
  recordsAvailableDedupKey,
  verifyRecordsAvailableDelivery,
} from "@goodfetch/foxhound-integrations-core";
import { goodfetchFoxhoundAuth } from "../common/client.ts";

const STORE_KEY_SEEN_RANGES = "goodfetch_foxhound_seen_record_ranges";
const SEEN_CAP = 4096;

export interface NewRecordsTriggerProps extends Record<string, unknown> {
  readonly signingSecret: string;
  readonly dataset?: string | undefined;
}

function normalizeHeaders(
  headers: Record<string, string | string[] | undefined>,
): Record<string, string | undefined> {
  const out: Record<string, string | undefined> = {};
  for (const [key, value] of Object.entries(headers)) {
    if (typeof value === "string") {
      out[key] = value;
    } else if (Array.isArray(value) && value.length > 0) {
      out[key] = value[0];
    }
  }
  return out;
}

export const newRecordsTrigger: Trigger<
  typeof goodfetchFoxhoundAuth,
  {
    instructions: ReturnType<typeof Property.MarkDown>;
    signingSecret: ShortTextProperty<true>;
    dataset: ShortTextProperty<false>;
  },
  TriggerStrategy
> = createTrigger({
  auth: goodfetchFoxhoundAuth,
  name: "new-records",
  displayName: "New Records",
  description:
    "Fire when a Foxhound crawl commits a range of Records through a thin webhook Sink (`records.available`).",
  type: TriggerStrategy.WEBHOOK,
  props: {
    instructions: Property.MarkDown({
      value:
        "Configure your Foxhound thin webhook Sink (`type: webhook`, `webhook.payload: thin`) to POST to this trigger's webhook URL (`{{webhookUrl}}`) with the signing secret below. Enabling this trigger changes no engine configuration.",
    }),
    signingSecret: Property.ShortText({
      displayName: "Signing Secret",
      description:
        "Standard Webhooks `whsec_` signing secret configured on the Foxhound thin webhook Sink.",
      required: true,
    }),
    dataset: Property.ShortText({
      displayName: "Dataset Filter",
      description:
        "Optional Dataset name; leave empty to fire for every Dataset delivered to this hook URL.",
      required: false,
    }),
  },
  sampleData: {
    type: "records.available",
    run_id: "r_01JACTIVEPIECESSAMPLE00001",
    dataset: "products",
    from: 1,
    to: 25,
    count: 25,
    fetch_url:
      "http://127.0.0.1:7801/v1/runs/r_01JACTIVEPIECESSAMPLE00001/datasets/products/records?from=1&to=25",
  },
  async onEnable() {
    // Intentionally changes no engine configuration (ADR 0027; issue 1525):
    // the user's Foxhound Sink entry names Activepieces's webhook URL directly.
  },
  async onDisable() {
    // Intentionally changes no engine configuration.
  },
  async run(context) {
    const secret = context.propsValue.signingSecret.trim();
    // Fail closed whenever no signing secret is configured.
    if (secret.length === 0) {
      return [];
    }

    const rawBody =
      typeof context.payload.rawBody === "string"
        ? context.payload.rawBody
        : context.payload.rawBody instanceof Uint8Array
          ? new TextDecoder().decode(context.payload.rawBody)
          : JSON.stringify(context.payload.body);
    let payload;
    try {
      payload = await verifyRecordsAvailableDelivery(
        rawBody,
        normalizeHeaders(context.payload.headers),
        secret,
      );
    } catch {
      return [];
    }

    const datasetFilter =
      typeof context.propsValue.dataset === "string" ? context.propsValue.dataset.trim() : "";
    if (datasetFilter.length > 0 && payload.dataset !== datasetFilter) {
      return [];
    }

    const dedupKey = recordsAvailableDedupKey(payload);
    const rawSeen = await context.store.get<string[]>(STORE_KEY_SEEN_RANGES);
    const existing = Array.isArray(rawSeen)
      ? rawSeen.filter((item): item is string => typeof item === "string")
      : [];
    if (existing.includes(dedupKey)) {
      return [];
    }
    const next = [...existing, dedupKey];
    if (next.length > SEEN_CAP) {
      next.splice(0, next.length - SEEN_CAP);
    }
    await context.store.put(STORE_KEY_SEEN_RANGES, next);

    return [payload];
  },
});

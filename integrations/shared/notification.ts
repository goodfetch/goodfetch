import type { CatalogClient } from "./client.ts";
import { isRecord, type Integration } from "./errors.ts";

interface DeliveryStore {
  get(key: string): Promise<unknown>;
  put(key: string, value: string | string[]): Promise<unknown>;
  delete(key: string): Promise<void>;
}

interface Delivery {
  readonly body: unknown;
  readonly rawBody?: unknown;
  readonly headers: Readonly<Record<string, string | readonly string[] | undefined>>;
}

type VerifyDelivery = (
  body: string,
  headers: Delivery["headers"],
  secret: string,
) => Promise<unknown>;

export function deliveryBody({ rawBody, body }: Delivery): string {
  if (typeof rawBody === "string") {
    return rawBody;
  }
  return rawBody instanceof Uint8Array ? new TextDecoder().decode(rawBody) : JSON.stringify(body);
}

export async function firstDelivery(
  store: DeliveryStore,
  key: string,
  id: string,
  capacity: number,
): Promise<boolean> {
  const saved = await store.get(key);
  const seen = Array.isArray(saved)
    ? saved.filter((value): value is string => typeof value === "string")
    : [];
  if (seen.includes(id)) {
    return false;
  }
  seen.push(id);
  if (seen.length > capacity) {
    seen.splice(0, seen.length - capacity);
  }
  await store.put(key, seen);
  return true;
}

function selectedEvents(raw: unknown): string[] | undefined {
  if (!Array.isArray(raw)) {
    return undefined;
  }
  const events = raw.filter(
    (event): event is string => typeof event === "string" && event.length > 0,
  );
  return events.length > 0 ? events : undefined;
}

const SEEN_CAP = 1024;

// Only the key names are shared. Each workflow keeps its own subscription
// and delivery history in its store.
export class NotificationSubscription {
  readonly #channel: string;
  readonly #secret: string;
  readonly #seen: string;
  readonly #verify: VerifyDelivery;

  constructor(product: Integration["product"], verify: VerifyDelivery) {
    this.#channel = `goodfetch_${product}_channel`;
    this.#secret = `goodfetch_${product}_secret`;
    this.#seen = `goodfetch_${product}_seen_event_ids`;
    this.#verify = verify;
  }

  /** Whether the subscription has a usable secret, including one issued on a previous enable. */
  async subscribe(
    client: CatalogClient,
    store: DeliveryStore,
    request: { readonly channel: string; readonly url: string; readonly events?: unknown },
  ): Promise<boolean> {
    const result = await client.subscribeNotification({
      channel: request.channel.trim(),
      url: request.url,
      events: selectedEvents(request.events),
    });
    await store.put(this.#channel, result.channel);
    if (result.secret !== undefined && result.secret.length > 0) {
      await store.put(this.#secret, result.secret);
      return true;
    }
    const secret = await store.get(this.#secret);
    return typeof secret === "string" && secret.length > 0;
  }

  async unsubscribe(client: CatalogClient, store: DeliveryStore, channel: string): Promise<void> {
    const stored = await store.get(this.#channel);
    await client.unsubscribeNotification(
      typeof stored === "string" && stored.length > 0 ? stored : channel.trim(),
    );
    await store.delete(this.#channel);
    await store.delete(this.#secret);
  }

  async receive(
    store: DeliveryStore,
    delivery: Delivery,
    events: unknown,
  ): Promise<Record<string, unknown> | undefined> {
    const secret = await store.get(this.#secret);
    if (typeof secret !== "string" || secret.length === 0) {
      return undefined;
    }
    const { body } = delivery;
    if (!isRecord(body)) {
      return undefined;
    }
    const raw = deliveryBody(delivery);
    try {
      await this.#verify(raw, delivery.headers, secret);
    } catch {
      return undefined;
    }

    const data = isRecord(body["data"]) ? body["data"] : undefined;
    const event = data?.["event"];
    const selected = selectedEvents(events);
    if (selected !== undefined && typeof event === "string" && !selected.includes(event)) {
      return undefined;
    }
    const id = data?.["event_id"];
    if (typeof id === "string" && !(await firstDelivery(store, this.#seen, id, SEEN_CAP))) {
      return undefined;
    }
    return body;
  }
}

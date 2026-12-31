// One subscription to the engine's event stream over one Connection (ADR
// 0031; spec #216): `events.subscribe` stays in flight, resuming after the
// position its `after` names when it is the same engine instance's, and the
// engine sends its events in `$/events` batches as the credits the Client
// grants with `$/credit` allow. Across Connections, the Client keeps the
// last position it read and subscribes again after it.
import { isRecord, type MessageId } from "./framing.ts";
import {
  ClosedError,
  ConnectionLostError,
  GoodfetchError,
  RunMovedError,
} from "./generated/errors.ts";
import type { Channel, OpenCall } from "./rpc.ts";

/** A call the engine streams to, as many notifications as its Client grants credits for. */
export interface Stream {
  /** The call's JSON-RPC request ID, when opened directly on a `ClientConnection`. */
  readonly id?: MessageId;
  /** Its answer, once the engine has sent what it streams. */
  readonly result: Promise<unknown>;
  /** Lets the engine send `credits` more notifications. */
  grant(credits: number): void;
  /** Sends a client-to-engine notification (such as `$/seeds`), when opened directly on a `ClientConnection`. */
  notify?(method: string, params: unknown): void;
}

/** The last event a Client read: its engine instance, from `hello`, and its position. */
export interface LastRead {
  readonly engine_instance: string;
  readonly position: number;
}

/** One event of a `$/events` batch, as the wire carries it. */
export interface StreamedEvent {
  readonly position: number;
  readonly event: string;
  readonly data: unknown;
  /** How many telemetry events of its scope it replaced since the last one sent. */
  readonly dropped?: number | undefined;
}

/** A temporary redirected channel opened to follow a single-hop `StreamRedirect` (ADR 0055). */
export interface RedirectedEventsChannel {
  readonly channel: Channel;
  /** The target Group member's `engine_instance` from its `hello` reply, if known. */
  readonly engineInstance?: string | undefined;
  /** Returns `true` when the temporary channel ended because its transport dropped. */
  readonly transportEnded?: (() => boolean) | undefined;
  /** Closes the temporary channel and its underlying transport. */
  close(): Promise<void> | void;
}

/** How to subscribe. */
export interface EventsSubscriptionOptions {
  /** Resumes after this event; from now when absent. */
  readonly after?: LastRead | undefined;
  /** Scopes the subscription to events of one Run (ADR 0055). */
  readonly runId?: string | undefined;
  /**
   * Opens and greets a temporary redirected channel when the engine answers
   * `StreamRedirect` (or `run_moved`) for a Run-scoped subscription (ADR 0055).
   * When omitted, any `StreamRedirect` fails the subscription with `RunMovedError`.
   */
  readonly redirect?:
    | ((
        url: string,
        originalError: unknown,
        signal: AbortSignal | undefined,
      ) => Promise<RedirectedEventsChannel>)
    | undefined;
  /** Reads the primary channel's current `engine_instance` for `after: LastRead` tracking. */
  readonly engineInstance?: (() => string | undefined) | undefined;
  /** Ends the subscription with `$/cancel`. */
  readonly signal?: AbortSignal | undefined;
  /** Hears each batch, in position order. */
  received(events: readonly StreamedEvent[]): void;
}

/** Options for opening an `events.subscribe` stream with redirect, relink, and re-issue support. */
export interface EventsStreamOptions {
  /** Original `events.subscribe` wire params (preserving `run_id`, `system_info`, `after`, etc.). */
  readonly params: Readonly<Record<string, unknown>>;
  /** Ends the subscription with `$/cancel` and cancels any in-flight redirect. */
  readonly signal?: AbortSignal | undefined;
  /** Hears each notification naming the active subscription call. */
  readonly notified?: ((method: string, params: unknown) => void) | undefined;
  /** Reads the primary channel's latest `engine_instance` (may change across relinks). */
  readonly engineInstance?: (() => string | undefined) | undefined;
  /** Returns `true` once the primary connection is closed/ended and cannot accept a re-issue. */
  readonly isPrimaryClosed?: (() => boolean) | undefined;
  /** Opens a temporary redirected channel for a single-hop `StreamRedirect` or `run_moved`. */
  readonly redirect?:
    | ((
        url: string,
        originalError: unknown,
        signal: AbortSignal | undefined,
      ) => Promise<RedirectedEventsChannel>)
    | undefined;
}

/** An `events.subscribe` stream handle with transparent redirect and re-issue credit routing. */
export interface OpenedEventsStream {
  readonly id: MessageId;
  readonly result: Promise<unknown>;
  grant(credits: number): void;
}

/** A subscription in flight on one Connection. */
export interface EventsSubscription {
  /** Its call's id, which its batches and credits name. */
  readonly id: MessageId;
  /** Settles once the subscription ends: cancelled, or its Connection gone. */
  readonly ended: Promise<unknown>;
  /** Lets the engine send `credits` more events. */
  grant(credits: number): void;
}

function isStreamedEvent(value: unknown): value is StreamedEvent {
  return (
    isRecord(value) &&
    typeof value["position"] === "number" &&
    typeof value["event"] === "string" &&
    "data" in value
  );
}

/** The events of a `$/events` batch's params; none when they are no batch. */
export function batchOf(params: unknown): readonly StreamedEvent[] {
  const events = isRecord(params) ? params["events"] : undefined;
  return Array.isArray(events) ? events.filter(isStreamedEvent) : [];
}

/** Extracts a `StreamRedirect` from an `events.subscribe` `SubscriptionEnded` result, if present. */
export function streamRedirectOf(
  result: unknown,
): { readonly url: string; readonly owner: string } | undefined {
  if (!isRecord(result)) {
    return undefined;
  }
  const redirect = result["redirect"];
  if (!isRecord(redirect)) {
    return undefined;
  }
  const url = redirect["url"];
  const owner = redirect["owner"];
  if (typeof url !== "string" || typeof owner !== "string") {
    return undefined;
  }
  return { url, owner };
}

/**
 * Builds the canonical `RunMovedError` surfaced when a `StreamRedirect` cannot
 * be followed (global subscription, missing redirector, invalid URL, or a
 * second consecutive `StreamRedirect`; ADR 0055).
 */
export function streamRedirectError(
  runId: string | undefined,
  owner: string,
  url: string,
): RunMovedError {
  const details: Record<string, unknown> = {};
  if (runId !== undefined) {
    details["run_id"] = runId;
  }
  if (owner.length > 0) {
    details["owner"] = owner;
  }
  if (url.length > 0) {
    details["advertise_url"] = url;
  }
  return new RunMovedError(`the event Subscription redirected to Group member \`${owner}\``, {
    fix: "Reconnect to the owning Group member or check its `daemon.advertise_url`.",
    details,
  });
}

function lastReadOf(value: unknown): LastRead | undefined {
  if (!isRecord(value)) {
    return undefined;
  }
  const engineInstance = value["engine_instance"];
  const position = value["position"];
  if (typeof engineInstance !== "string" || typeof position !== "number") {
    return undefined;
  }
  return { engine_instance: engineInstance, position };
}

/**
 * Extracts `advertise_url` from a `run_moved` error's details, when present
 * and non-empty (ADR 0055).
 */
export function runMovedAdvertiseUrl(error: unknown): string | undefined {
  if (!(error instanceof GoodfetchError) || error.code !== "run_moved") {
    return undefined;
  }
  const details = error.details;
  if (typeof details !== "object" || details === null) {
    return undefined;
  }
  const url =
    "advertise_url" in details
      ? details.advertise_url
      : "advertiseUrl" in details
        ? details.advertiseUrl
        : undefined;
  return typeof url === "string" && url.length > 0 ? url : undefined;
}

function paramsWithAfter(
  baseParams: Readonly<Record<string, unknown>>,
  after: LastRead | undefined,
): Record<string, unknown> {
  return after === undefined ? { ...baseParams } : { ...baseParams, after };
}

function isAborted(signal: AbortSignal | undefined): boolean {
  return signal?.aborted === true;
}

function isRedirectTransportDrop(
  error: unknown,
  redirect: RedirectedEventsChannel | undefined,
): boolean {
  if (redirect?.transportEnded !== undefined) {
    return redirect.transportEnded();
  }
  return error instanceof ClosedError || error instanceof ConnectionLostError;
}

/**
 * Opens `events.subscribe` on `channel` with relink param preservation
 * (`run_id` + `after`), single-hop `StreamRedirect` / `run_moved` following,
 * fail-closed single-hop guardrails, and mid-stream primary re-issue when a
 * redirected subscription drops (ADR 0055).
 */
export function openEventsStream(
  channel: Channel,
  options: EventsStreamOptions,
): OpenedEventsStream {
  const baseParams: Record<string, unknown> = { ...options.params };
  let lastRead: LastRead | undefined = lastReadOf(baseParams["after"]);
  delete baseParams["after"];
  const rawRunId = baseParams["run_id"];
  const runId = typeof rawRunId === "string" && rawRunId.length > 0 ? rawRunId : undefined;

  let granted = 0;
  let received = 0;
  let onRedirectedLink = false;
  let receivedOnRedirect = false;
  let reissuedWithoutEvent = false;
  let activeChannel: Channel = channel;
  let activeRedirect: RedirectedEventsChannel | undefined;
  let redirecting = false;
  let activeInstance = options.engineInstance?.();

  const handleNotification = (
    method: string,
    notification: unknown,
    fromRedirected: boolean,
  ): void => {
    if (method === "$/events") {
      if (!fromRedirected) {
        activeInstance = options.engineInstance?.();
      }
      const events = batchOf(notification);
      if (events.length > 0) {
        received += events.length;
        if (fromRedirected) {
          receivedOnRedirect = true;
          reissuedWithoutEvent = false;
        }
        const newest = events.at(-1);
        if (newest !== undefined && activeInstance !== undefined) {
          lastRead = { engine_instance: activeInstance, position: newest.position };
        }
      }
    }
    options.notified?.(method, notification);
  };

  const openOnPrimary = (): OpenCall =>
    channel.open("events.subscribe", paramsWithAfter(baseParams, lastRead), {
      signal: options.signal,
      notified: (method, notification) => handleNotification(method, notification, false),
      resume: () => ({
        params: paramsWithAfter(baseParams, lastRead),
        credits: Math.max(0, granted - received),
      }),
    });

  const initial = openOnPrimary();
  let activeId: MessageId = initial.id;

  const followRedirect = async (url: string, originalError: unknown): Promise<OpenCall> => {
    const opener = options.redirect;
    if (opener === undefined) {
      throw originalError;
    }
    redirecting = true;
    let target: RedirectedEventsChannel;
    try {
      target = await opener(url, originalError, options.signal);
    } catch (redirectError) {
      redirecting = false;
      throw redirectError;
    }
    if (isAborted(options.signal)) {
      redirecting = false;
      await target.close();
      throw options.signal?.reason;
    }
    activeRedirect = target;
    onRedirectedLink = true;
    receivedOnRedirect = false;
    activeInstance = target.engineInstance;
    const next = target.channel.open("events.subscribe", paramsWithAfter(baseParams, lastRead), {
      signal: options.signal,
      notified: (method, notification) => handleNotification(method, notification, true),
    });
    activeChannel = target.channel;
    activeId = next.id;
    redirecting = false;
    const outstanding = Math.max(0, granted - received);
    if (outstanding > 0) {
      target.channel.notify("$/credit", { id: next.id, credits: outstanding });
    }
    return next;
  };

  const result = (async (): Promise<unknown> => {
    let currentCall = initial;
    try {
      for (;;) {
        try {
          const value = await currentCall.result;
          const redirect = streamRedirectOf(value);
          if (redirect === undefined) {
            return value;
          }
          const redirectErr = streamRedirectError(runId, redirect.owner, redirect.url);
          if (onRedirectedLink || runId === undefined || options.redirect === undefined) {
            throw redirectErr;
          }
          currentCall = await followRedirect(redirect.url, redirectErr);
        } catch (error) {
          if (
            onRedirectedLink &&
            runId !== undefined &&
            !isAborted(options.signal) &&
            options.isPrimaryClosed?.() !== true &&
            isRedirectTransportDrop(error, activeRedirect) &&
            (receivedOnRedirect || !reissuedWithoutEvent)
          ) {
            const dropped = activeRedirect;
            activeRedirect = undefined;
            redirecting = true;
            await dropped?.close();
            if (isAborted(options.signal)) {
              redirecting = false;
              throw options.signal?.reason;
            }
            reissuedWithoutEvent = !receivedOnRedirect;
            onRedirectedLink = false;
            receivedOnRedirect = false;
            activeInstance = options.engineInstance?.();
            const next = openOnPrimary();
            activeChannel = channel;
            activeId = next.id;
            redirecting = false;
            const outstanding = Math.max(0, granted - received);
            if (outstanding > 0) {
              channel.notify("$/credit", { id: next.id, credits: outstanding });
            }
            currentCall = next;
            continue;
          }
          const advertiseUrl =
            !onRedirectedLink && runId !== undefined ? runMovedAdvertiseUrl(error) : undefined;
          if (advertiseUrl !== undefined && options.redirect !== undefined) {
            currentCall = await followRedirect(advertiseUrl, error);
            continue;
          }
          throw error;
        }
      }
    } finally {
      const open = activeRedirect;
      activeRedirect = undefined;
      await open?.close();
    }
  })();

  return {
    id: initial.id,
    result,
    grant: (credits) => {
      granted += credits;
      if (!redirecting) {
        activeChannel.notify("$/credit", { id: activeId, credits });
      }
    },
  };
}

/** Subscribes to the event stream on `channel`; no event comes before a grant. */
export function subscribeEvents(
  channel: Channel,
  options: EventsSubscriptionOptions,
): EventsSubscription {
  const params: Record<string, unknown> = {};
  if (options.after !== undefined) {
    params["after"] = options.after;
  }
  if (options.runId !== undefined) {
    params["run_id"] = options.runId;
  }
  const opened = openEventsStream(channel, {
    params,
    signal: options.signal,
    engineInstance: options.engineInstance,
    redirect: options.redirect,
    notified: (method, notification) => {
      if (method === "$/events") {
        const events = batchOf(notification);
        if (events.length > 0) {
          options.received(events);
        }
      }
    },
  });
  return {
    id: opened.id,
    ended: opened.result.then(
      (value) => value,
      (error: unknown) => error,
    ),
    grant: (credits) => opened.grant(credits),
  };
}

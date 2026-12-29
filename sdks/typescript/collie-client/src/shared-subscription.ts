// The Connection's own Subscription (ADRs 0031 and 0081): one
// `events.subscribe`, sent when the first listener whose events the engine
// publishes on its event stream joins, such as a Session's, and cancelled
// once the last leaves. Each event's credit goes back as it goes to the
// readers that take it, since each listener's own queue holds it or loses it
// (`listeners.ts`), so a slow listener slows no other; should the stream still fall behind, the
// engine sends `events.resync` rather than wait, and the events in between
// are gone, which is logged.
import type { Stream } from "./client-connection.ts";
import { CREDITS, regranting } from "./listeners.ts";
import type { Logger } from "./logger.ts";
import type { ChannelOpenOptions } from "./rpc.ts";
import { batchOf, type StreamedEvent } from "./stream.ts";

/** The event that says the engine no longer held the Subscription's position: the events since are gone. */
const RESYNC = "events.resync";

/** What reads the Connection's Subscription for one listener. */
export interface Reader {
  /** Whether it takes `event`, such as a page of its Session. */
  takes(event: StreamedEvent): boolean;
  /** Takes `event`, into its listener's queue or lost: its credit is already back. */
  take(event: StreamedEvent): void;
  /** Hears that the Subscription ended, which it no longer reads: with the error that ended it, if one did. */
  ended(failure: { readonly error: unknown } | undefined): void;
}

/** The Subscription in flight, and what cancels it. */
interface Open {
  readonly key: string | undefined;
  readonly stream: Stream;
  readonly cancel: AbortController;
  /** Counts one event settled, granting more credits as they add up. */
  readonly settle: () => void;
  readers: Set<Reader>;
}

/**
 * One Connection's shared Subscriptions, keyed by optional `Run ID`
 * (`undefined` = local global with no peer fan-out; `string` = per-Run
 * `events.subscribe { run_id }`; ADR 0055).
 */
export class SharedSubscription {
  /** How many events each listener's own queue holds, the one it has included: `connection.maxListenerQueue`. */
  readonly listenerQueue: number;
  readonly #open: (options: ChannelOpenOptions, runId?: string) => Stream;
  readonly #logger: Logger | undefined;
  readonly #current = new Map<string | undefined, Open>();

  /**
   * `open` sends `events.subscribe` (optionally scoped to `runId`); `logger`
   * hears that the stream fell behind; `listenerQueue` bounds each listener's
   * own queue.
   */
  constructor(
    open: (options: ChannelOpenOptions, runId?: string) => Stream,
    logger: Logger | undefined,
    listenerQueue: number,
  ) {
    this.#open = open;
    this.listenerQueue = listenerQueue;
    this.#logger = logger;
  }

  /**
   * Adds `reader` under `runId` (`undefined` for the local global Subscription,
   * or a Run ID for a per-Run `events.subscribe { run_id }`), sending the
   * Subscription with its credits when none is in flight for that key; the
   * function returned removes it, and cancels that Subscription once no reader
   * is left. Removing it again changes nothing.
   */
  join(reader: Reader, runId?: string): () => void {
    let entry = this.#current.get(runId);
    if (entry === undefined) {
      entry = this.#subscribe(runId);
      this.#current.set(runId, entry);
    }
    const current = entry;
    current.readers.add(reader);
    return () => {
      if (current.readers.delete(reader) && current.readers.size === 0) {
        if (this.#current.get(runId) === current) {
          this.#current.delete(runId);
        }
        current.cancel.abort();
      }
    };
  }

  #subscribe(runId: string | undefined): Open {
    const cancel = new AbortController();
    const stream = this.#open(
      {
        signal: cancel.signal,
        notified: (method, params) => {
          if (method === "$/events" && !cancel.signal.aborted) {
            this.#received(current, batchOf(params));
          }
        },
      },
      runId,
    );
    const current: Open = {
      key: runId,
      stream,
      cancel,
      settle: regranting(stream, cancel.signal),
      readers: new Set(),
    };
    stream.result.then(
      () => this.#ended(current, undefined),
      (error: unknown) => this.#ended(current, { error }),
    );
    stream.grant(CREDITS);
    return current;
  }

  /** Gives each of `events`' credit back, then hands it to the readers that take it. */
  #received(current: Open, events: readonly StreamedEvent[]): void {
    for (const event of events) {
      if (event.event === RESYNC) {
        this.#fellBehind();
      }
      // First, as a reader that takes it may be the last to leave.
      current.settle();
      for (const reader of current.readers) {
        if (reader.takes(event)) {
          reader.take(event);
        }
      }
    }
  }

  /** Logs that the engine no longer held the Subscription's position; a logger that throws loses it, since nothing else would say so. */
  #fellBehind(): void {
    try {
      this.#logger?.warn(
        "The Connection's Subscription fell behind: the events published since its last read are gone, so a Session's listener may have missed pages its `pages()` lists",
        { event: RESYNC },
      );
    } catch {
      // Nowhere else to say it.
    }
  }

  /** The Subscription ended without its cancel: each reader hears it, and the next to join sends another. */
  #ended(current: Open, failure: { readonly error: unknown } | undefined): void {
    if (current.cancel.signal.aborted) {
      return;
    }
    current.cancel.abort();
    if (this.#current.get(current.key) === current) {
      this.#current.delete(current.key);
    }
    const readers = current.readers;
    current.readers = new Set();
    for (const reader of readers) {
      reader.ended(failure);
    }
  }
}

// A followed read (ADR 0102), such as `run.progress`, as a sequence's
// stream: its first read is sent when the sequence is made and answers at
// once; each next one is sent once the program reads the value before it,
// with that value's `position` as `after`, and the engine answers it with
// the latest value once a newer one comes, so values the program did not
// read in time coalesce. The value whose `last` is true ends it. A
// sequence's credit is one read: the program's own pace sets when the next
// is sent.
//
// A paged read, such as `run.rejected_records`, is read the same way, one
// page a read, each page handing its items in order; its credits count
// items, so a next page is asked for only while the program has credit left,
// though one page may hand more items than the credit left.
import type { Stream } from "./client-connection.ts";
import type { ChannelOpenOptions } from "./rpc.ts";

/** How a followed read is read. */
export interface FollowedReads<Value> {
  /** Sends one read: after the value at `after`, or at once without it. */
  readonly read: (after: number | undefined, signal: AbortSignal | undefined) => Promise<Value>;
  /** The value's position, the next read's `after`. */
  readonly position: (value: Value) => number;
  /** Whether the value is the last, which ends the reads. */
  readonly last: (value: Value) => boolean;
}

/** How a paged read is read: a followed read whose values are pages of items. */
export interface PagedReads<Page, Item> extends FollowedReads<Page> {
  /** The page's items, handed in order. */
  readonly items: (page: Page) => readonly Item[];
}

/** The method a followed or paged read hands each item under, to a sequence's `itemOf`. */
export const FOLLOWED_VALUE = "$/followed";

/** A followed or paged read opened as a sequence's stream. */
export interface Followed<Item> {
  readonly stream: Stream;
  /** Hands the next item read, in order. */
  readonly take: () => Item | undefined;
}

/**
 * Opens `reads` as a sequence's stream: each value it reads reaches
 * `options.notified` as `FOLLOWED_VALUE`, and `take()` hands it, in order.
 */
export function followed<Value>(
  reads: FollowedReads<Value>,
  options: ChannelOpenOptions,
): Followed<Value> {
  return paged({ ...reads, items: (value) => [value] }, options);
}

/**
 * Opens `reads` as a sequence's stream: each item of each page it reads
 * reaches `options.notified` as `FOLLOWED_VALUE`, and `take()` hands it, in
 * order. A page is read only while the sequence has credit left.
 */
export function paged<Page, Item>(
  reads: PagedReads<Page, Item>,
  options: ChannelOpenOptions,
): Followed<Item> {
  const items: Item[] = [];
  let credits = 0;
  let after: number | undefined;
  let inFlight = false;
  let settled = false;
  const signal = options.signal;

  let resolveResult!: (value: unknown) => void;
  let rejectResult!: (error: unknown) => void;
  const result = new Promise<unknown>((resolve, reject) => {
    resolveResult = resolve;
    rejectResult = reject;
  });

  const finish = (
    outcome:
      | { readonly ok: true; readonly value: unknown }
      | { readonly ok: false; readonly error: unknown },
  ): void => {
    if (settled) return;
    settled = true;
    signal?.removeEventListener("abort", onAbort);
    if (outcome.ok) {
      resolveResult(outcome.value);
    } else {
      rejectResult(outcome.error);
    }
  };

  const consume = async (reading: Promise<Page>): Promise<void> => {
    let page: Page;
    try {
      page = await reading;
    } catch (error) {
      inFlight = false;
      finish({ ok: false, error });
      return;
    }
    if (settled) {
      inFlight = false;
      return;
    }
    let isLast: boolean;
    let nextAfter: number | undefined;
    try {
      const read = reads.items(page);
      credits -= read.length;
      for (const item of read) {
        items.push(item);
        options.notified?.(FOLLOWED_VALUE, undefined);
      }
      isLast = reads.last(page);
      if (!isLast) {
        nextAfter = reads.position(page);
      }
    } catch (error) {
      inFlight = false;
      finish({ ok: false, error });
      return;
    }
    if (isLast) {
      inFlight = false;
      finish({ ok: true, value: {} });
      return;
    }
    after = nextAfter;
    inFlight = false;
    pump();
  };

  // Dispatches the next read synchronously when credits are available so
  // `Sequence`'s initial `grant()` starts the first read before returning
  // (preventing a following RPC call from racing ahead of `after: "now"`).
  const pump = (): void => {
    if (settled || inFlight) return;
    if (signal?.aborted === true) {
      finish({ ok: false, error: signal.reason });
      return;
    }
    if (credits <= 0) return;
    inFlight = true;
    let reading: Promise<Page>;
    try {
      reading = reads.read(after, signal);
    } catch (error) {
      inFlight = false;
      finish({ ok: false, error });
      return;
    }
    void consume(reading);
  };

  const onAbort = (): void => {
    if (!inFlight) {
      finish({ ok: false, error: signal?.reason });
    }
  };

  if (signal !== undefined) {
    if (signal.aborted) {
      finish({ ok: false, error: signal.reason });
    } else {
      signal.addEventListener("abort", onAbort, { once: true });
    }
  }

  return {
    stream: {
      result,
      grant: (more) => {
        credits += more;
        pump();
      },
    },
    take: () => items.shift(),
  };
}

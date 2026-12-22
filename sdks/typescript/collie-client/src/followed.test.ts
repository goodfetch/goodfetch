// Unit tests for `paged()` and `followed()` with `Sequence` (ADR 0102):
// verifies that `Sequence` starts the first read synchronously when created
// (so a following RPC call cannot race ahead of an `after: "now"` read),
// honors credit pacing, re-entrant grants, and AbortSignal cancellation.
import { describe, expect, test } from "vitest";
import { FOLLOWED_VALUE, followed, paged } from "./followed.ts";
import { Sequence } from "./sequence.ts";

interface Page {
  readonly items: readonly number[];
  readonly next: number;
  readonly ended: boolean;
}

describe("paged and followed streams", () => {
  test("starts the first read synchronously during Sequence construction before any microtask", async () => {
    const events: string[] = [];
    let resolvePage!: (page: Page) => void;
    let take: (() => number | undefined) | undefined;

    const sequence = new Sequence<number>({
      open: (opened) => {
        const reading = paged<Page, number>(
          {
            read: (after) => {
              events.push(`read:${String(after)}`);
              return new Promise<Page>((resolve) => {
                resolvePage = resolve;
              });
            },
            position: (page) => page.next,
            last: (page) => page.ended,
            items: (page) => page.items,
          },
          opened,
        );
        take = reading.take;
        return reading.stream;
      },
      itemOf: (method) => (method === FOLLOWED_VALUE ? take?.() : undefined),
      credits: 4,
      regrant: 2,
    });

    // A subsequent synchronous call (like `run.failedRequests()` after `run.outcomes({ after: "now" })`)
    // MUST observe that the first paged read has already been dispatched.
    events.push("after-construct");
    expect(events).toEqual(["read:undefined", "after-construct"]);

    resolvePage({ items: [10, 20], next: 2, ended: true });
    const collected: number[] = [];
    for await (const item of sequence) {
      collected.push(item);
    }
    expect(collected).toEqual([10, 20]);
  });

  test("paces subsequent pages by credits and advances position across pages", async () => {
    const requestedAfter: (number | undefined)[] = [];
    const resolvers: ((page: Page) => void)[] = [];
    let take: (() => number | undefined) | undefined;

    const sequence = new Sequence<number>({
      open: (opened) => {
        const reading = paged<Page, number>(
          {
            read: (after) => {
              requestedAfter.push(after);
              return new Promise<Page>((resolve) => {
                resolvers.push(resolve);
              });
            },
            position: (page) => page.next,
            last: (page) => page.ended,
            items: (page) => page.items,
          },
          opened,
        );
        take = reading.take;
        return reading.stream;
      },
      itemOf: (method) => (method === FOLLOWED_VALUE ? take?.() : undefined),
      credits: 2,
      regrant: 2,
    });

    expect(requestedAfter).toEqual([undefined]);

    // Returning 2 items exhausts the 2 credits: the second page must NOT start until items are read.
    resolvers[0]?.({ items: [1, 2], next: 2, ended: false });
    await Promise.resolve();
    expect(requestedAfter).toEqual([undefined]);

    expect(await sequence.next()).toEqual({ done: false, value: 1 });
    expect(await sequence.next()).toEqual({ done: false, value: 2 });
    expect(requestedAfter).toEqual([undefined]);

    // Reading the 3rd item accounts for the 2nd handed-out item, regranting 2 credits synchronously.
    const third = sequence.next();
    expect(requestedAfter).toEqual([undefined, 2]);

    resolvers[1]?.({ items: [3], next: 3, ended: true });
    expect(await third).toEqual({ done: false, value: 3 });
    expect(await sequence.next()).toEqual({ done: true, value: undefined });
  });

  test("rejects with signal.reason when aborted while waiting for credits or after an in-flight read resolves", async () => {
    const stopWaiting = new AbortController();
    let resolveFirst!: (page: Page) => void;
    let takeWaiting: (() => number | undefined) | undefined;

    const waitingSeq = new Sequence<number>({
      open: (opened) => {
        const reading = paged<Page, number>(
          {
            read: () =>
              new Promise<Page>((resolve) => {
                resolveFirst = resolve;
              }),
            position: (page) => page.next,
            last: (page) => page.ended,
            items: (page) => page.items,
          },
          opened,
        );
        takeWaiting = reading.take;
        return reading.stream;
      },
      itemOf: (method) => (method === FOLLOWED_VALUE ? takeWaiting?.() : undefined),
      credits: 1,
      regrant: 1,
      signal: stopWaiting.signal,
    });

    // Exhaust credits with a non-final page, then abort while idle with 0 credits.
    resolveFirst({ items: [1], next: 1, ended: false });
    await Promise.resolve();
    const reason = new Error("stopped waiting");
    stopWaiting.abort(reason);
    await expect(waitingSeq.next()).rejects.toBe(reason);

    // Abort while an in-flight read ignores the signal and resolves with a non-final page exhausting credits.
    const stopInFlight = new AbortController();
    let resolveInFlight!: (page: Page) => void;
    const raw = followed<{ readonly v: number; readonly pos: number; readonly last: boolean }>(
      {
        read: () =>
          new Promise((resolve) => {
            resolveInFlight = (page) =>
              resolve({ v: page.items[0] ?? 0, pos: page.next, last: page.ended });
          }),
        position: (value) => value.pos,
        last: (value) => value.last,
      },
      { signal: stopInFlight.signal },
    );
    raw.stream.grant(1);
    const inFlightReason = new Error("aborted in flight");
    stopInFlight.abort(inFlightReason);
    resolveInFlight({ items: [42], next: 1, ended: false });
    await expect(raw.stream.result).rejects.toBe(inFlightReason);
  });

  test("serializes re-entrant grant() from notified() until after position updates", async () => {
    const requestedAfter: (number | undefined)[] = [];
    const resolvers: ((page: Page) => void)[] = [];
    let streamRef: ReturnType<typeof paged<Page, number>>["stream"] | undefined;

    const reading = paged<Page, number>(
      {
        read: (after) => {
          requestedAfter.push(after);
          return new Promise<Page>((resolve) => {
            resolvers.push(resolve);
          });
        },
        position: (page) => page.next,
        last: (page) => page.ended,
        items: (page) => page.items,
      },
      {
        notified: () => {
          // Simulate a consumer synchronously granting more credit inside notified().
          if (requestedAfter.length === 1) {
            streamRef?.grant(1);
          }
        },
      },
    );
    streamRef = reading.stream;
    streamRef.grant(1);

    expect(requestedAfter).toEqual([undefined]);
    resolvers[0]?.({ items: [1], next: 10, ended: false });
    await Promise.resolve();
    // Second read must have started with `after = 10`, never re-reading `undefined`.
    expect(requestedAfter).toEqual([undefined, 10]);

    resolvers[1]?.({ items: [2], next: 20, ended: true });
    await expect(reading.stream.result).resolves.toEqual({});
    expect([reading.take(), reading.take()]).toEqual([1, 2]);
  });
});
